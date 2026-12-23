//! Read-only discovery of the Proton tool Steam selected for Legendary Edition.
//! The resolver never edits Steam configuration or the game's compatdata prefix.
use std::{collections::BTreeMap, env, fs, path::{Path, PathBuf}};

pub const LMP_GAME_APP_ID: &str = "1328670";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteamProtonSelection {
    pub steam_root: PathBuf,
    pub steam_library: PathBuf,
    pub proton_executable: PathBuf,
    pub compat_data_path: PathBuf,
    pub tool_name: String,
    pub selection_source: String,}

/// Resolve Steam's Proton choice for App ID 1328670.
/// Explicit per-game mapping wins, then the global mapping. If neither exists,
/// use Steam's current built-in Default (Proton Experimental), not a stale
/// version recorded in the game's compatdata prefix.
pub fn discover_steam_proton() -> Result<SteamProtonSelection, String> {
    let roots = steam_roots();
    if roots.is_empty() {
        return Err("Steam installation was not found. Install Steam or select a Proton executable manually.".into());
    }
    // Multiple clients can coexist (for example native and Flatpak Steam).
    // Select the client that owns the actual LE3 installation, not simply the
    // first Steam directory found under HOME.
    for (steam_root, libraries, steam_library) in steam_installations_with_game(roots) {
        let config = read_compat_mapping(&steam_root.join("config/config.vdf"));
        let (tool, source) = if let Some((tool, source)) = selected_compat_tool(&config) {
            (tool.to_owned(), source)
        } else {
            // Current Steam's built-in Default is Proton Experimental unless
            // the user has explicitly configured a global mapping (handled above).
            ("proton_experimental".to_owned(), "Steam built-in Default (Proton Experimental)")
        };
        let proton = find_tool_directory(&steam_root, &libraries, &tool).or_else(|| {
            if source == "Steam built-in Default (Proton Experimental)" {
                find_tool_directory(&steam_root, &libraries, "proton-experimental")
            } else { None }
        }).ok_or_else(|| format!(
            "Steam selected Proton tool '{tool}', but its installed Proton executable could not be located."
        ))?;
        let executable = proton.join("proton");
        if !executable.is_file() {
            return Err(format!("selected Proton tool has no proton launcher: {}", executable.display()));
        }
        let compat_data_path = steam_library.join("steamapps/compatdata").join(LMP_GAME_APP_ID);
        return Ok(SteamProtonSelection {
            steam_root,
            steam_library,
            proton_executable: executable,
            compat_data_path,
            tool_name: tool,
            selection_source: source.to_owned(),
        });
    }
    Err(format!(
        "Could not find Steam App ID {LMP_GAME_APP_ID} in any detected Steam library. Install or locate Legendary Edition through Steam before selecting its Proton runtime."
    ))
}

fn steam_roots() -> Vec<PathBuf> {
    let Some(home) = env::var_os("HOME").map(PathBuf::from) else { return Vec::new(); };
    let mut candidates = vec![home.join(".steam/steam"), home.join(".steam/root"), home.join(".local/share/Steam"), home.join(".var/app/com.valvesoftware.Steam/.local/share/Steam")];
    if let Some(xdg) = env::var_os("XDG_DATA_HOME").map(PathBuf::from) { candidates.push(xdg.join("Steam")); }
    let mut roots = Vec::new();
    for candidate in candidates {
        if let Ok(path) = candidate.canonicalize() {
            if path.is_dir() && !roots.contains(&path) { roots.push(path); }
        }
    }
    roots
}

fn find_game_library(libraries: &[PathBuf], app_id: &str) -> Option<PathBuf> {
    libraries.iter()
        .find(|library| library.join("steamapps").join(format!("appmanifest_{app_id}.acf")).is_file())
        .cloned()
}

fn steam_libraries(root: &Path) -> Vec<PathBuf> {
    let mut paths = vec![root.to_path_buf()];
    if let Ok(text) = fs::read_to_string(root.join("steamapps/libraryfolders.vdf")) {
        for line in text.lines() {
            let Some((key, value)) = quoted_pair(line) else { continue; };
            if key == "path" {
                let path = PathBuf::from(value);
                if path.is_dir() && !paths.contains(&path) { paths.push(path); }
            }
        }
    }
    paths
}

fn steam_installations_with_game(roots: Vec<PathBuf>) -> Vec<(PathBuf, Vec<PathBuf>, PathBuf)> {
    roots.into_iter().filter_map(|steam_root| {
        let libraries = steam_libraries(&steam_root);
        let steam_library = find_game_library(&libraries, LMP_GAME_APP_ID)?;
        Some((steam_root, libraries, steam_library))
    }).collect()
}

fn quoted_pair(line: &str) -> Option<(String, String)> {
    let mut parts = line.split('"');
    parts.next()?;
    let key = parts.next()?.to_owned();
    parts.next()?;
    let value = parts.next().unwrap_or("").to_owned();
    Some((key, value.replace("\\\\", "\\")))
}

fn selected_compat_tool(mapping: &BTreeMap<String, String>) -> Option<(&str, &'static str)> {
    // An empty per-game mapping means "use the global/default selection";
    // it must not mask a configured global override.
    mapping.get(LMP_GAME_APP_ID)
        .filter(|tool| !tool.trim().is_empty())
        .map(|tool| (tool.as_str(), "per-game Steam compatibility selection"))
        .or_else(|| {
            mapping.get("0")
                .filter(|tool| !tool.trim().is_empty())
                .map(|tool| (tool.as_str(), "Steam global compatibility-tool override"))
        })
}

fn read_compat_mapping(path: &Path) -> BTreeMap<String, String> {
    let Ok(contents) = fs::read_to_string(path) else { return BTreeMap::new(); };
    let mut mapping = BTreeMap::new();
    let mut in_mapping = false;
    let mut mapping_depth = 0_i32;
    let mut current_app: Option<String> = None;
    let mut app_depth = 0_i32;
    for line in contents.lines() {
        let trimmed = line.trim();
        if !in_mapping {
            if trimmed.trim_matches('"').eq_ignore_ascii_case("CompatToolMapping") {
                in_mapping = true;
            }
            continue;
        }
        if trimmed == "{" { mapping_depth += 1; continue; }
        if trimmed == "}" {
            if current_app.is_some() && mapping_depth == app_depth { current_app = None; }
            mapping_depth -= 1;
            if mapping_depth <= 0 { break; }
            continue;
        }
        if let Some((key, value)) = quoted_pair(trimmed) {
            if value == "" && key.chars().all(|c| c.is_ascii_digit()) {
                current_app = Some(key);
                mapping_depth += 1; // VDF writes the app object's opening brace on this line.
                app_depth = mapping_depth;
            } else if key.eq_ignore_ascii_case("name") {
                if let Some(app) = &current_app { mapping.insert(app.clone(), value); }
            }
        }
    }
    mapping
}

fn compatibility_tool_roots(steam_root: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = vec![steam_root.join("compatibilitytools.d")];
    if let Some(home) = home {
        roots.push(home.join(".steam/root/compatibilitytools.d"));
        roots.push(home.join(".local/share/Steam/compatibilitytools.d"));
        // Flatpak Steam keeps its user data tree separately from its XDG
        // config tree; custom compatibility tools may be installed here.
        roots.push(home.join(".var/app/com.valvesoftware.Steam/data/Steam/compatibilitytools.d"));
    }
    roots
}

fn find_tool_directory(steam_root: &Path, libraries: &[PathBuf], internal_name: &str) -> Option<PathBuf> {
    let normalized = internal_name.to_ascii_lowercase().replace([' ', '-', '_', '.'], "");
    let mut roots = libraries.iter().map(|library| library.join("steamapps/common")).collect::<Vec<_>>();
    roots.extend(compatibility_tool_roots(
        steam_root,
        env::var_os("HOME").map(PathBuf::from).as_deref(),
    ));
    for root in roots {
        let Ok(entries) = fs::read_dir(root) else { continue; };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() { continue; }
            let dir_name = entry.file_name().to_string_lossy().to_ascii_lowercase().replace([' ', '-', '_', '.'], "");
            if dir_name == normalized && path.join("proton").is_file() { return Some(path); }
            let manifest = path.join("compatibilitytool.vdf");
            if let Ok(text) = fs::read_to_string(manifest) {
                if text.to_ascii_lowercase().contains(&format!("\"{}\"", internal_name.to_ascii_lowercase())) && path.join("proton").is_file() {
                    return Some(path);
                }
            }
        }
    }
    // Valve's built-in Proton names have stable internal IDs and display folders.
    let display = match internal_name.to_ascii_lowercase().as_str() {
        "proton_experimental" | "proton-experimental" => "Proton - Experimental",
        "proton_hotfix" | "proton-hotfix" => "Proton - Hotfix",
        "proton_10" => "Proton 10.0",
        "proton_9" => "Proton 9.0",
        "proton_8" => "Proton 8.0",
        _ => return None,
    };
    libraries.iter().map(|library| library.join("steamapps/common").join(display))
        .find(|path| path.join("proton").is_file())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, time::{SystemTime, UNIX_EPOCH}};
    #[test]
    fn includes_flatpak_steam_custom_compatibility_tool_directory() {
        let home = Path::new("/home/tester");
        let roots = compatibility_tool_roots(
            &home.join(".var/app/com.valvesoftware.Steam/.local/share/Steam"),
            Some(home),
        );
        assert!(roots.contains(&home.join(".var/app/com.valvesoftware.Steam/data/Steam/compatibilitytools.d")));
        assert!(roots.contains(&home.join(".steam/root/compatibilitytools.d")));
    }

    #[test]
    fn reads_per_game_and_global_compat_tool_mappings() {
        let root = env::temp_dir().join(format!("ferrum-vdf-{}-{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("config.vdf");
        fs::write(&path, r#"
"InstallConfigStore"
{
  "Software"
  {
    "Valve"
    {
      "Steam"
      {
        "CompatToolMapping"
        {
          "0"
          {
            "name" "proton_experimental"
            "config" ""
          }
          "1328670"
          {
            "name" "proton_10"
            "config" ""
          }
        }
      }
    }
  }
}
"#).unwrap();
        let map = read_compat_mapping(&path);
        assert_eq!(map.get("0").map(String::as_str), Some("proton_experimental"));
        assert_eq!(map.get(LMP_GAME_APP_ID).map(String::as_str), Some("proton_10"));
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn locates_valve_proton_and_custom_compatibility_tools() {
        let root = env::temp_dir().join(format!("ferrum-proton-tools-{}-{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        let library = root.join("library");
        let valve = library.join("steamapps/common/Proton - Experimental");
        let custom = root.join("compatibilitytools.d/MyCustomProton");
        fs::create_dir_all(&valve).unwrap();
        fs::create_dir_all(&custom).unwrap();
        fs::write(valve.join("proton"), b"#!/bin/sh").unwrap();
        fs::write(custom.join("proton"), b"#!/bin/sh").unwrap();
        fs::write(custom.join("compatibilitytool.vdf"), r#""compat_tools" { "my_custom_tool" { "display_name" "Custom" } }"#).unwrap();
        assert_eq!(find_tool_directory(&root, std::slice::from_ref(&library), "proton_experimental"), Some(valve));
        assert_eq!(find_tool_directory(&root, std::slice::from_ref(&library), "my_custom_tool"), Some(custom));
        fs::remove_dir_all(root).unwrap();
    }


    #[test]
    fn ignores_steam_roots_without_the_requested_game_install() {
        let root = env::temp_dir().join(format!("ferrum-steam-roots-{}-{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        let first = root.join("native");
        let second = root.join("flatpak");
        fs::create_dir_all(first.join("steamapps/common/Proton - Experimental")).unwrap();
        fs::create_dir_all(second.join("steamapps")).unwrap();
        fs::write(first.join("steamapps/common/Proton - Experimental/proton"), b"#!/bin/sh").unwrap();
        fs::write(second.join("steamapps/appmanifest_1328670.acf"), b"").unwrap();
        let installations = steam_installations_with_game(vec![first, second.clone()]);
        assert_eq!(installations.len(), 1);
        assert_eq!(installations[0].0, second);
        assert_eq!(installations[0].2, installations[0].0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn finds_game_library_from_steam_app_manifest() {
        let root = env::temp_dir().join(format!("ferrum-steam-library-{}-{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()));
        let first = root.join("first");
        let second = root.join("second");
        fs::create_dir_all(first.join("steamapps")).unwrap();
        fs::create_dir_all(second.join("steamapps")).unwrap();
        fs::write(second.join("steamapps/appmanifest_1328670.acf"), b"").unwrap();
        assert_eq!(find_game_library(&[first, second.clone()], LMP_GAME_APP_ID), Some(second));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn per_game_selection_overrides_global_and_default_is_not_guessed() {
        let mut mapping = BTreeMap::new();
        mapping.insert("0".into(), "proton_experimental".into());
        assert_eq!(selected_compat_tool(&mapping), Some(("proton_experimental", "Steam global compatibility-tool override")));
        mapping.insert(LMP_GAME_APP_ID.into(), "proton_10".into());
        assert_eq!(selected_compat_tool(&mapping), Some(("proton_10", "per-game Steam compatibility selection")));
        mapping.insert(LMP_GAME_APP_ID.into(), String::new());
        assert_eq!(selected_compat_tool(&mapping), Some(("proton_experimental", "Steam global compatibility-tool override")));
        mapping.remove("0");
        assert_eq!(selected_compat_tool(&mapping), None);
        // The caller resolves this no-mapping state to Steam's built-in Proton Experimental default.
    }

}
