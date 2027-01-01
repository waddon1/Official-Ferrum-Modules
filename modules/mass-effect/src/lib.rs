//! Linux-first discovery and management for Mass Effect Legendary Edition.
pub mod installer;
pub mod lec_bridge;
pub mod proton;
pub mod jpatch;
pub mod lmp_delta_update;
pub mod source;
pub mod slash;
pub mod update;
pub mod tlk;
pub mod transaction;
pub mod target_database;
pub mod final_validation;
pub mod install_plan;
pub mod install_pipeline;
pub mod licensee;
pub mod linker_patches;
pub mod delta_executor;
pub mod copy_manifest;
pub mod upstream_manifest;
pub mod mod_installer;
pub mod archive;
pub mod install_preflight;
pub mod install_executor;
pub mod native_mods;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeSet, VecDeque},
    env,
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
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
pub struct LmpInspection {
    pub status: String,
    pub root: String,
    pub version: Option<String>,
    pub version_source: Option<String>,
    pub lmp_mod_found: bool,
    pub executable: Option<String>,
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
    // Manifest paths are a portable wire format, not native OS paths. Validate
    // Windows drive/UNC/ADS and reserved-name rules even when running on Linux.
    if value.is_empty()
        || value.starts_with('/')
        || value.contains('\\')
        || value.contains('\0')
        || value.contains(':')
    {
        return Err("path must be a portable relative path using forward slashes".into());
    }
    let components = value.split('/').collect::<Vec<_>>();
    if components.iter().any(|part| {
        part.is_empty()
            || *part == "."
            || *part == ".."
            || part.ends_with('.')
            || part.ends_with(' ')
            || part.chars().any(|c| c.is_control() || matches!(c, '<' | '>' | '"' | '|' | '?' | '*'))
            || is_windows_reserved_component(part)
    }) {
        return Err("path contains an unsafe or non-portable component".into());
    }
    Ok(components.iter().collect())
}

fn is_windows_reserved_component(component: &str) -> bool {
    let stem = component.split('.').next().unwrap_or(component).trim_end_matches([' ', '.']);
    let upper = stem.to_ascii_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || (upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && matches!(upper.as_bytes()[3], b'1'..=b'9'))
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

    // Legendary Edition uses the 64-bit ME3 executable. The second layout is
    // the Steam LE root; the first is a directly selected Game/ME3 directory.
    let candidates = [
        ("Binaries/Win64/MassEffect3.exe", "BioGame/CookedPCConsole"),
        ("Game/ME3/Binaries/Win64/MassEffect3.exe", "Game/ME3/BioGame/CookedPCConsole"),
    ];
    for (exe_relative, cooked_relative) in candidates {
        let exe = canonical.join(exe_relative);
        let prefix = exe_relative.strip_suffix("Binaries/Win64/MassEffect3.exe").unwrap_or("");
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

            // Match the upstream M3 bootstrap: inspect every configured Steam
            // library for compatdata/<AppID>/pfx rather than assuming the
            // Proton prefix lives beside the game files.
            let canonical_prefix = steam_library_paths(&steam_root).into_iter()
                .find_map(|prefix_library| {
                    prefix_library.join("steamapps/compatdata")
                        .join(STEAM_APP_ID).join("pfx")
                        .canonicalize().ok().filter(|path| real_directory(path))
                });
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



/// An automatically discovered LMP installation associated with a Steam game install.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LmpInstallCandidate {
    pub source: String,
    pub steam_library: String,
    pub game_root: String,
    pub lmp_root: String,
    pub inspection: LmpInspection,
}

/// Find likely LMP roots below a selected directory. The scan is bounded,
/// skips hidden and known-heavy directories, and never follows symlinks.
fn find_lmp_candidate_dirs(root: &Path) -> Result<Vec<PathBuf>, String> {
    reject_symlink_components(root)?;
    let canonical = root.canonicalize().map_err(|error| format!("cannot resolve scan directory: {error}"))?;
    if !real_directory(&canonical) { return Err("scan location must be a real directory".into()); }
    const MAX_DEPTH: usize = 5;
    const MAX_DIRECTORIES: usize = 10_000;
    let mut pending = VecDeque::from([(canonical, 0usize)]);
    let mut visited = BTreeSet::new();
    let mut matches = BTreeSet::new();
    while let Some((directory, depth)) = pending.pop_front() {
        if !visited.insert(directory.clone()) { continue; }
        if visited.len() > MAX_DIRECTORIES { break; }
        if real_directory(&directory.join("Binaries/Win64"))
            || real_directory(&directory.join("Game/ME3/Binaries/Win64")) {
            matches.insert(directory);
            continue;
        }
        if depth >= MAX_DEPTH { continue; }
        let Ok(entries) = fs::read_dir(&directory) else { continue; };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if name.starts_with('.') || matches!(name.as_str(), "compatdata" | "shadercache" | "workshop" | "node_modules" | ".git") { continue; }
            let Ok(metadata) = fs::symlink_metadata(&path) else { continue; };
            if metadata.file_type().is_symlink() || !metadata.is_dir() { continue; }
            pending.push_back((path, depth + 1));
        }
    }
    Ok(matches.into_iter().collect())
}

/// Search a user-selected parent directory for standalone LMP installations.
pub fn scan_lmp_installs(root: &Path) -> Result<Vec<LmpInspection>, String> {
    let mut results = Vec::new();
    let mut seen_executables = BTreeSet::new();
    for candidate in find_lmp_candidate_dirs(root)? {
        if let Ok(inspection) = inspect_lmp_install(&candidate) {
            if inspection.status == "not_lmp" { continue; }
            if let Some(identity) = lmp_executable_identity(&inspection) {
                if seen_executables.insert(identity) { results.push(inspection); }
            }
        }
    }
    Ok(results)
}

/// Detect LMP in Steam libraries, including non-standard sibling folders.
/// Each common directory is scanned to a fixed depth and directory-count limit.
pub fn discover_lmp_installs() -> Vec<LmpInstallCandidate> {
    let mut seen_roots = BTreeSet::new();
    let mut seen_executables = BTreeSet::new();
    let mut results = Vec::new();
    for game in discover_steam_installs() {
        let game_root = PathBuf::from(&game.game_root);
        let mut candidates = vec![
            game_root.clone(),
            game_root.join("Game/LMP"),
            game_root.join("Game/ME3/LMP"),
            game_root.join("Game/ME3"),
            game_root.join("LMP"),
            game_root.join("LMP/ME3"),
            game_root.join("Mass Effect Legendary Edition Multiplayer"),
        ];
        let common = PathBuf::from(&game.steam_library).join("steamapps/common");
        if let Ok(found) = find_lmp_candidate_dirs(&common) { candidates.extend(found); }
        for candidate in candidates {
            let Ok(canonical) = candidate.canonicalize() else { continue; };
            if !canonical.is_dir() || !seen_roots.insert(canonical.clone()) { continue; }
            let Ok(inspection) = inspect_lmp_install(&canonical) else { continue; };
            if inspection.status == "not_lmp" { continue; }
            // The Steam game root and its nested Game/ME3 directory can both
            // describe the same executable. Count the physical executable once.
            let Some(executable_identity) = lmp_executable_identity(&inspection) else { continue; };
            if !seen_executables.insert(executable_identity) { continue; }
            results.push(LmpInstallCandidate {
                source: game.source.clone(),
                steam_library: game.steam_library.clone(),
                game_root: game.game_root.clone(),
                lmp_root: inspection.root.clone(),
                inspection,
            });
        }
    }
    results
}

/// Resolve an installation identity from the actual executable, rather than
/// the directory selected by a scanner. Enclosing game roots and nested
/// Game/ME3 roots can otherwise report the same physical installation twice.
fn lmp_executable_identity(inspection: &LmpInspection) -> Option<PathBuf> {
    let relative = inspection.executable.as_deref()?;
    Path::new(&inspection.root).join(relative).canonicalize().ok()
}

fn is_proton_prefix_or_user_data(path: &Path) -> bool {
    path.components().filter_map(|component| match component {
        std::path::Component::Normal(value) => Some(value.to_string_lossy().to_ascii_lowercase()),
        _ => None,
    }).any(|component| matches!(component.as_str(),
        "compatdata" | "pfx" | "drive_c" | "documents" | "save" | "saves"))
}

/// Inspects a standalone Legendary Edition Multiplayer (LMP) directory.
/// Recognition requires the 64-bit ME3 executable and a custom DLC whose
/// ModDesc identifies it as Legendary Edition Multiplayer / Project Milan.
pub fn inspect_lmp_install(root: &Path) -> Result<LmpInspection, String> {
    reject_symlink_components(root)?;
    let canonical = root.canonicalize().map_err(|e| format!("cannot resolve selected directory: {e}"))?;
    let metadata = fs::symlink_metadata(&canonical).map_err(|e| format!("cannot inspect selected directory: {e}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("selected LMP installation must be a real directory".into());
    }
    // A Proton prefix's Documents/BioWare/.../Save/LMP tree is profile data,
    // never a game installation. Reject these roots even if a broad parent
    // scan or manual folder selection points into the prefix.
    if is_proton_prefix_or_user_data(&canonical) {
        return Ok(LmpInspection {
            status: "not_lmp".into(),
            root: canonical.display().to_string(),
            version: None,
            version_source: None,
            lmp_mod_found: false,
            executable: None,
            explanation: "This path is inside Proton compatibility data or a save/profile directory, not an LMP game installation.".into(),
        });
    }

    // Project Milan creates a standalone target and renames the executable
    // to MassEffectMultiplayer.exe. Also accept MassEffect3.exe for older
    // deployments and callers selecting the enclosing Legendary Edition root.
    let layouts = [
        ("Binaries/Win64", "BioGame/DLC"),
        ("Game/ME3/Binaries/Win64", "Game/ME3/BioGame/DLC"),
    ];
    for (binaries_relative, dlc_relative) in layouts {
        let executable = ["MassEffectMultiplayer.exe", "MassEffect3.exe"]
            .into_iter()
            .find(|name| regular_file(&canonical.join(binaries_relative).join(name)));
        let Some(executable) = executable else { continue; };
        let exe_relative = format!("{binaries_relative}/{executable}");
        let dlc = canonical.join(dlc_relative);
        // These are the multiplayer DLC identifiers. LE3 itself does not ship
        // multiplayer; require at least one of them to avoid mistaking vanilla LE3.
        // Project Milan is installed as a custom DLC mod. Do not guess its
        // DLC folder name or confuse ordinary LE3 DLC with an LMP install:
        // identify the installed mod by its own ModDesc metadata.
        let Some((descriptor_path, descriptor_version)) = find_lmp_dlc_descriptor(&dlc) else {
            continue;
        };
        let lmp_mod_found = true;
        let (version, version_source) = match descriptor_version {
            Some(version) => (Some(version), Some(descriptor_path)),
            None => read_lmp_version(&canonical),
        };
        let version_detected = version.is_some();
        let explanation = if version_detected {
            "Standalone Mass Effect Legendary Edition Multiplayer content was detected. Version was read from explicit LMP metadata; files were not modified.".into()
        } else {
            "Standalone LMP multiplayer content was detected, but no supported explicit version metadata was found. The game executable version is not treated as the LMP release version.".into()
        };
        return Ok(LmpInspection {
            status: if version.is_some() { "recognized".into() } else { "recognized_version_unknown".into() },
            root: canonical.display().to_string(),
            version,
            version_source,
            lmp_mod_found,
            executable: Some(exe_relative.into()),
            explanation,
        });
    }

    Ok(LmpInspection {
        status: "not_lmp".into(),
        root: canonical.display().to_string(),
        version: None,
        version_source: None,
        lmp_mod_found: false,
        executable: None,
        explanation: "No supported standalone LMP layout was detected. An ordinary Legendary Edition installation is not considered an LMP installation.".into(),
    })
}

fn find_lmp_dlc_descriptor(dlc_root: &Path) -> Option<(String, Option<String>)> {
    let entries = fs::read_dir(dlc_root).ok()?;
    for entry in entries.flatten() {
        let directory = entry.path();
        if !real_directory(&directory) { continue; }

        // A deployed ME3Tweaks mod may not retain its source ModDesc.ini.
        // _metacmm.txt is written into the deployed DLC directory and carries
        // the mod name/version plus its update metadata.
        let metacmm = directory.join("_metacmm.txt");
        if regular_file(&metacmm) {
            if let Ok(contents) = fs::read_to_string(&metacmm) {
                let mut lines = contents.lines();
                let name = lines.next().unwrap_or_default().trim().to_owned();
                let version = lines.next().unwrap_or_default().trim().to_owned();
                let lower = name.to_ascii_lowercase();
                let is_lmp = lower.contains("legendary edition multiplayer")
                    || lower.contains("project milan")
                    || lower == "lmp"
                    || lower.starts_with("lmp ");
                if is_lmp && !version.is_empty() {
                    let relative = directory.strip_prefix(dlc_root.parent()?.parent()?).ok()?;
                    return Some((relative.to_string_lossy().replace('\\', "/"), Some(version)));
                }
            }
        }

        let mut descriptor = None;
        if let Ok(files) = fs::read_dir(&directory) {
            for file in files.flatten() {
                if file.file_name().to_string_lossy().eq_ignore_ascii_case("ModDesc.ini")
                    && regular_file(&file.path()) {
                    descriptor = Some(file.path());
                    break;
                }
            }
        }
        let Some(descriptor) = descriptor else { continue; };
        let Ok(metadata) = fs::metadata(&descriptor) else { continue; };
        if metadata.len() > 2 * 1024 * 1024 { continue; }
        let Ok(contents) = fs::read_to_string(&descriptor) else { continue; };
        let (name, version) = parse_modinfo(&contents);
        let Some(name) = name else { continue; };
        let lower = name.to_ascii_lowercase();
        let is_lmp = lower.contains("legendary edition multiplayer")
            || lower.contains("project milan")
            || lower == "lmp"
            || lower.starts_with("lmp ");
        if !is_lmp { continue; }
        let relative = descriptor.strip_prefix(dlc_root.parent()?.parent()?).ok()?;
        return Some((relative.to_string_lossy().replace('\\', "/"), version));
    }
    None
}

fn parse_modinfo(contents: &str) -> (Option<String>, Option<String>) {
    let mut section = String::new();
    let mut name = None;
    let mut version = None;
    for raw in contents.trim_start_matches('\u{feff}').lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') { continue; }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_ascii_lowercase();
            continue;
        }
        if section != "modinfo" { continue; }
        let Some((key, value)) = line.split_once('=') else { continue; };
        let value = value.trim().trim_matches('"').to_owned();
        match key.trim().to_ascii_lowercase().as_str() {
            "modname" => name = Some(value),
            "modver" | "modversion" => version = Some(value),
            _ => {}
        }
    }
    (name.filter(|v| !v.is_empty()), version.filter(|v| !v.is_empty()))
}

fn read_lmp_version(root: &Path) -> (Option<String>, Option<String>) {
    let candidates = [
        ".ferrum-lmp-version",
        "LMPVersion.txt",
        "LMP.version",
        "lmp.version",
        "LMP/version.txt",
        "version.txt",
    ];
    for relative in candidates {
        let path = root.join(relative);
        if !regular_file(&path) { continue; }
        let Ok(contents) = fs::read_to_string(&path) else { continue; };
        let trimmed = contents.trim();
        if trimmed.is_empty() { continue; }
        let lower = trimmed.to_ascii_lowercase();
        let explicit_lmp = relative.to_ascii_lowercase().contains("lmp")
            || lower.contains("lmp")
            || lower.contains("legendary edition multiplayer");
        if !explicit_lmp { continue; }

        // Accept a plain version only from an explicitly LMP-named file.
        if relative.to_ascii_lowercase().contains("lmp") {
            if let Some(version) = first_version_token(trimmed) {
                return (Some(version), Some(relative.into()));
            }
        }
        for line in trimmed.lines() {
            let line = line.trim();
            let lower_line = line.to_ascii_lowercase();
            if lower_line.starts_with("version=") || lower_line.starts_with("version:") || lower_line.starts_with("lmp_version=") {
                if let Some(version) = line.find(['=', ':']).map(|index| line[index + 1..].trim()) {
                    if let Some(version) = first_version_token(version) {
                        return (Some(version), Some(relative.into()));
                    }
                }
            }
        }
    }
    (None, None)
}

fn first_version_token(value: &str) -> Option<String> {
    let token = value.split_whitespace()
        .find(|part| part.chars().next().is_some_and(|c| c.is_ascii_digit()))?;
    let token = token.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '.' && c != '-');
    if token.is_empty() || !token.chars().any(|c| c.is_ascii_digit()) { None } else { Some(token.to_string()) }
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
    fn recognizes_the_legendary_edition_win64_layout() {
        let root = env::temp_dir().join(format!("ferrum-me-le3-win64-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Game/ME3/Binaries/Win64")).unwrap();
        fs::create_dir_all(root.join("Game/ME3/BioGame/CookedPCConsole")).unwrap();
        fs::write(root.join("Game/ME3/Binaries/Win64/MassEffect3.exe"), b"test executable").unwrap();
        let result = inspect_existing_install(&root).unwrap();
        assert_eq!(result.status, "recognized");
        assert_eq!(result.executable.as_deref(), Some("Game/ME3/Binaries/Win64/MassEffect3.exe"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn identifies_lmp_only_when_its_moddesc_is_present() {
        let root = env::temp_dir().join(format!("ferrum-me-lmp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Binaries/Win64")).unwrap();
        fs::create_dir_all(root.join("BioGame/DLC/DLC_MOD_LMP")).unwrap();
        fs::write(root.join("Binaries/Win64/MassEffect3.exe"), b"test executable").unwrap();
        fs::write(root.join("BioGame/DLC/DLC_MOD_LMP/ModDesc.ini"), "[ModInfo]\nModName=Legendary Edition Multiplayer\nModVer=1.1").unwrap();
        let result = inspect_lmp_install(&root).unwrap();
        assert_eq!(result.status, "recognized");
        assert_eq!(result.version.as_deref(), Some("1.1"));
        assert_eq!(result.version_source.as_deref(), Some("BioGame/DLC/DLC_MOD_LMP/ModDesc.ini"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recognizes_deployed_lmp_from_me3tweaks_metacmm_without_moddesc() {
        let root = env::temp_dir().join(format!("ferrum-me-lmp-metacmm-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dlc = root.join("BioGame/DLC/DLC_MOD_ProjectMilan");
        fs::create_dir_all(root.join("Binaries/Win64")).unwrap();
        fs::create_dir_all(&dlc).unwrap();
        fs::write(root.join("Binaries/Win64/MassEffect3.exe"), b"test executable").unwrap();
        fs::write(dlc.join("_metacmm.txt"),
            "Legendary Edition Multiplayer\n1.0.36\n143\n\n[MDFEATURELEVEL]10\n[SOURCEMODDESC]LMP\\Legendary Edition Multiplayer\\moddesc.ini\n[NEXUSUPDATECODE]2009\n").unwrap();
        let result = inspect_lmp_install(&root).unwrap();
        assert_eq!(result.status, "recognized");
        assert_eq!(result.version.as_deref(), Some("1.0.36"));
        assert_eq!(result.version_source.as_deref(), Some("BioGame/DLC/DLC_MOD_ProjectMilan"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn recognizes_standalone_lmp_executable_from_me3tweaks_metacmm() {
        let root = env::temp_dir().join(format!("ferrum-me-lmp-multiplayer-exe-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dlc = root.join("BioGame/DLC/DLC_MOD_ProjectMilan");
        fs::create_dir_all(root.join("Binaries/Win64")).unwrap();
        fs::create_dir_all(&dlc).unwrap();
        fs::write(root.join("Binaries/Win64/MassEffectMultiplayer.exe"), b"test executable").unwrap();
        fs::write(dlc.join("_metacmm.txt"),
            "Legendary Edition Multiplayer\n1.0.36\n143\n\n[MDFEATURELEVEL]10\n[SOURCEMODDESC]LMP\\\\Legendary Edition Multiplayer\\\\moddesc.ini\n[NEXUSUPDATECODE]2009\n").unwrap();

        let result = inspect_lmp_install(&root).unwrap();
        assert_eq!(result.status, "recognized");
        assert_eq!(result.version.as_deref(), Some("1.0.36"));
        assert_eq!(result.executable.as_deref(), Some("Binaries/Win64/MassEffectMultiplayer.exe"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn proton_prefix_save_lmp_directory_is_not_an_installation() {
        let root = env::temp_dir().join(format!("ferrum-me-proton-save-{}", std::process::id()))
            .join("steamapps/compatdata/1328670/pfx/drive_c/users/steamuser/Documents/BioWare/Mass Effect Legendary Edition/Save/LMP");
        let _ = fs::remove_dir_all(root.ancestors().nth(8).unwrap_or(&root));
        fs::create_dir_all(root.join("Binaries/Win64")).unwrap();
        fs::create_dir_all(root.join("BioGame/DLC/DLC_MOD_ProjectMilan")).unwrap();
        fs::write(root.join("Binaries/Win64/MassEffectMultiplayer.exe"), b"not a real game").unwrap();
        fs::write(root.join("BioGame/DLC/DLC_MOD_ProjectMilan/_metacmm.txt"),
            "Legendary Edition Multiplayer\\n1.0.36\\n143\\n").unwrap();
        let result = inspect_lmp_install(&root).unwrap();
        assert_eq!(result.status, "not_lmp");
        assert!(result.explanation.contains("Proton"));
        let _ = fs::remove_dir_all(root.ancestors().nth(8).unwrap_or(&root));
    }

    #[test]
    fn enclosing_and_nested_game_roots_share_one_executable_identity() {
        let root = env::temp_dir().join(format!("ferrum-me-lmp-identity-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let nested = root.join("Game/ME3");
        fs::create_dir_all(nested.join("Binaries/Win64")).unwrap();
        fs::create_dir_all(nested.join("BioGame/DLC/DLC_MOD_ProjectMilan")).unwrap();
        fs::write(nested.join("Binaries/Win64/MassEffect3.exe"), b"same executable").unwrap();
        fs::write(nested.join("BioGame/DLC/DLC_MOD_ProjectMilan/_metacmm.txt"),
            "Legendary Edition Multiplayer\\n1.0.36\\n143\\n").unwrap();
        let outer = inspect_lmp_install(&root).unwrap();
        let inner = inspect_lmp_install(&nested).unwrap();
        assert_eq!(lmp_executable_identity(&outer), lmp_executable_identity(&inner));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn ordinary_le3_is_not_misidentified_as_lmp() {
        let root = env::temp_dir().join(format!("ferrum-me-not-lmp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Binaries/Win64")).unwrap();
        fs::create_dir_all(root.join("BioGame/DLC/DLC_MOD_SOME_SINGLEPLAYER_MOD")).unwrap();
        fs::write(root.join("Binaries/Win64/MassEffect3.exe"), b"test executable").unwrap();
        fs::write(root.join("BioGame/DLC/DLC_MOD_SOME_SINGLEPLAYER_MOD/ModDesc.ini"), "[ModInfo]\nModName=Unrelated Single Player Mod\nModVer=1.0").unwrap();
        let result = inspect_lmp_install(&root).unwrap();
        assert_eq!(result.status, "not_lmp");
        assert_eq!(result.version, None);
        fs::remove_dir_all(root).unwrap();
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