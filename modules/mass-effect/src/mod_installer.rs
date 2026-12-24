//! Narrow, fail-closed Project Milan ModDesc planning.
//!
//! This models the Project Milan ModInstaller path used by MilanBaseInstaller:
//! a LMP ModDesc with CUSTOMDLC source/destination mappings is expanded into
//! game-relative output paths. Archive extraction and the post-file-installed
//! callback are deliberately separate from this pure planning layer.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModInstallFile {
    /// Path inside the imported archive, relative to its archive root.
    pub source_path: String,
    /// Path relative to the standalone LMP game root.
    pub destination_path: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModInstallPlan {
    pub mod_name: String,
    pub mod_version: Option<String>,
    /// ME3Tweaks classic updater-service code from [Updates] UpdateCode or legacy [ModInfo] UpdateCode.
    pub update_code: Option<u32>,
    pub descriptor_path: String,
    pub files: Vec<ModInstallFile>,
    pub splash_source_path: Option<String>,
    /// All outputs, including the separately copied splash bitmap.
    pub mod_outputs: HashSet<String>,
}

fn parse_ini(text: &str) -> HashMap<String, HashMap<String, String>> {
    let mut sections = HashMap::<String, HashMap<String, String>>::new();
    let mut section = String::new();
    for raw in text.trim_start_matches('\u{feff}').lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with(';') || line.starts_with('#') { continue; }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_ascii_lowercase();
            sections.entry(section.clone()).or_default();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue; };
        if section.is_empty() { continue; }
        sections.entry(section.clone()).or_default().insert(
            key.trim().to_ascii_lowercase(),
            value.trim().trim_matches('"').to_owned(),
        );
    }
    sections
}

fn get<'a>(sections: &'a HashMap<String, HashMap<String, String>>, section: &str, key: &str) -> Option<&'a str> {
    sections.get(section)?.get(key).map(String::as_str)
}

fn split_list(value: &str) -> Vec<String> {
    value.split(';').map(str::trim).filter(|part| !part.is_empty()).map(str::to_owned).collect()
}

fn normalize_archive_path(value: &str) -> Result<String, String> {
    let normalized = value.replace('\\', "/");
    crate::installer::validate_manifest_path(&normalized)
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .map_err(|error| format!("unsafe ModDesc path {value:?}: {error}"))
}

fn is_blocked_mod_file(path: &str) -> bool {
    Path::new(path).extension().is_some_and(|extension| {
        ["exe", "dll", "asi"].iter().any(|blocked| extension.eq_ignore_ascii_case(blocked))
    })
}

/// Build the file map that ME3Tweaks' ModInstaller would produce for the
/// supported Project Milan CUSTOMDLC job. The caller supplies the archive's
/// regular-file paths and uncompressed sizes; no files are extracted here.
///
/// This intentionally rejects alternate-file/DLC options and unsupported
/// installation jobs instead of silently installing a different file set.
pub fn build_project_milan_install_plan(
    descriptor_path: &str,
    descriptor_text: &str,
    archive_files: &[(String, u64)],
) -> Result<ModInstallPlan, String> {
    let descriptor_path = normalize_archive_path(descriptor_path)?;
    let sections = parse_ini(descriptor_text);
    let mod_name = get(&sections, "modinfo", "modname")
        .filter(|value| !value.trim().is_empty())
        .ok_or("Project Milan ModDesc is missing [ModInfo] ModName")?
        .to_owned();
    let lower_name = mod_name.to_ascii_lowercase();
    if !(lower_name.contains("legendary edition multiplayer")
        || lower_name.contains("milan")
        || lower_name == "lmp"
        || lower_name.starts_with("lmp ")) {
        return Err(format!("ModDesc name does not identify Project Milan/LMP: {mod_name}"));
    }
    if !get(&sections, "modinfo", "moddesc").is_some_and(|description| !description.trim().is_empty()) {
        return Err("Project Milan ModDesc is missing required [ModInfo] ModDesc".into());
    }
    let moddesc_version = get(&sections, "modmanager", "cmmver")
        .ok_or("Project Milan ModDesc is missing [ModManager] cmmver")?
        .parse::<f64>()
        .map_err(|_| "Project Milan ModDesc has an invalid cmmver")?;
    if !moddesc_version.is_finite() || moddesc_version < 7.0 {
        return Err(format!("LMP ModDesc version {moddesc_version} is unsupported; Legendary Edition mods require cmmver 7.0 or newer"));
    }

    for (section, key) in [
        ("customdlc", "altfiles"),
        ("customdlc", "altdlc"),
        ("customdlc", "outdatedcustomdlc"),
        ("customdlc", "requireddlc"),
    ] {
        if get(&sections, section, key).is_some_and(|value| !value.trim().is_empty()) {
            return Err(format!("Project Milan ModDesc uses unsupported [{section}] {key} options"));
        }
    }
    let supported_sections = ["modinfo", "modmanager", "customdlc", "updates"];
    let install_keys = ["moddir", "newfiles", "replacefiles", "addfiles", "addfilestargets", "sourcedirs", "destdirs"];
    for (section, values) in &sections {
        if !supported_sections.contains(&section.as_str())
            && values.keys().any(|key| install_keys.contains(&key.as_str()))
        {
            return Err(format!("Project Milan ModDesc contains an unsupported [{section}] installation job"));
        }
    }

    let mod_root = Path::new(&descriptor_path).parent()
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let source_dirs = split_list(get(&sections, "customdlc", "sourcedirs")
        .ok_or("Project Milan ModDesc is missing [CUSTOMDLC] sourcedirs")?);
    let destination_dirs = split_list(get(&sections, "customdlc", "destdirs")
        .ok_or("Project Milan ModDesc is missing [CUSTOMDLC] destdirs")?);
    if source_dirs.is_empty() || source_dirs.len() != destination_dirs.len() {
        return Err("Project Milan ModDesc CUSTOMDLC sourcedirs/destdirs must be non-empty lists of equal length".into());
    }

    let mut entries = Vec::<(String, u64)>::with_capacity(archive_files.len());
    let mut seen_archive = HashSet::new();
    for (path, size) in archive_files {
        let normalized = normalize_archive_path(path)?;
        if !seen_archive.insert(normalized.to_ascii_lowercase()) {
            return Err(format!("duplicate archive file path: {normalized}"));
        }
        entries.push((normalized, *size));
    }

    let mut mapped = BTreeMap::<String, ModInstallFile>::new();
    for (source_dir, destination_dir) in source_dirs.iter().zip(destination_dirs.iter()) {
        let source_dir = if source_dir.trim() == "." {
            String::new()
        } else {
            normalize_archive_path(source_dir)?
        };
        let source_prefix = if mod_root.is_empty() {
            if source_dir.is_empty() { String::new() } else { format!("{source_dir}/") }
        } else if source_dir.is_empty() {
            format!("{mod_root}/")
        } else {
            format!("{mod_root}/{source_dir}/")
        };
        let destination_dir = destination_dir.trim();
        if !destination_dir.to_ascii_uppercase().starts_with("DLC_")
            || destination_dir.eq_ignore_ascii_case("__metadata")
            || destination_dir.chars().any(|character| matches!(character, '/' | '\\' | ':'))
            || destination_dir.contains("..")
        {
            return Err(format!("Project Milan custom DLC destination must be a safe DLC_* folder: {destination_dir}"));
        }

        let mut found = 0usize;
        for (archive_path, size) in &entries {
            if !archive_path.to_ascii_lowercase().starts_with(&source_prefix.to_ascii_lowercase()) {
                continue;
            }
            let relative = &archive_path[source_prefix.len()..];
            if relative.is_empty() { continue; }
            let relative = normalize_archive_path(relative)?;
            if is_blocked_mod_file(&relative) {
                return Err(format!("ModInstaller refuses executable or native-code payload: {archive_path}"));
            }
            let destination = format!("BioGame/DLC/{destination_dir}/{relative}");
            let destination = normalize_archive_path(&destination)?;
            let key = destination.to_ascii_lowercase();
            mapped.insert(key, ModInstallFile {
                source_path: archive_path.clone(),
                destination_path: destination,
                size: *size,
            });
            found += 1;
        }
        if found == 0 {
            return Err(format!("Project Milan CUSTOMDLC source directory is empty or missing: {source_dir}"));
        }
    }

    if mapped.is_empty() {
        return Err("Project Milan ModDesc produced no installable files".into());
    }
    let mut files: Vec<ModInstallFile> = mapped.into_values().collect();
    files.sort_by(|left, right| left.destination_path.to_ascii_lowercase().cmp(&right.destination_path.to_ascii_lowercase()));

    let splash_candidate = if mod_root.is_empty() {
        "MilanSplash/splash.bmp".to_owned()
    } else {
        format!("{mod_root}/MilanSplash/splash.bmp")
    };
    let splash_source_path = entries.iter()
        .find(|(path, _)| path.eq_ignore_ascii_case(&splash_candidate))
        .map(|(path, _)| path.clone());

    let mut mod_outputs: HashSet<String> = files.iter()
        .map(|file| file.destination_path.to_ascii_lowercase())
        .collect();
    if splash_source_path.is_some() {
        mod_outputs.insert("biogame/splash/pc/splash.bmp".into());
    }

    Ok(ModInstallPlan {
        mod_name,
        mod_version: get(&sections, "modinfo", "modver")
            .or_else(|| get(&sections, "modinfo", "modversion"))
            .map(str::to_owned),
        update_code: get(&sections, "updates", "updatecode")
            .or_else(|| get(&sections, "modinfo", "updatecode"))
            .map(|value| value.parse::<u32>().map_err(|_| "Project Milan ModDesc contains an invalid classic update code".to_owned()))
            .transpose()?
            .filter(|value| *value > 0),
        descriptor_path,
        files,
        splash_source_path,
        mod_outputs,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODDESC: &str = "[ModManager]\ncmmver=9.0\n\n[ModInfo]\nModName=Legendary Edition Multiplayer\nModDesc=Project Milan multiplayer installation\nModVer=1.1\n\n[Updates]\nUpdateCode=42001\n\n[CUSTOMDLC]\nSourceDirs=ProjectMilan\nDestDirs=DLC_MOD_ProjectMilan\n";

    #[test]
    fn maps_custom_dlc_archive_files_to_lmp_game_paths() {
        let files = vec![
            ("LMP/ModDesc.ini".into(), 128),
            ("LMP/ProjectMilan/BioGame.pcc".into(), 1024),
            ("LMP/ProjectMilan/Default.sfar".into(), 2048),
            ("LMP/ProjectMilan/CookedPCConsole/BIOP_MP_Common.pcc".into(), 4096),
            ("LMP/MilanSplash/splash.bmp".into(), 256),
        ];
        let plan = build_project_milan_install_plan("LMP/ModDesc.ini", MODDESC, &files).unwrap();
        assert_eq!(plan.mod_name, "Legendary Edition Multiplayer");
        assert_eq!(plan.mod_version.as_deref(), Some("1.1"));
        assert_eq!(plan.update_code, Some(42001));
        assert_eq!(plan.files.len(), 3);
        assert!(plan.files.iter().any(|file| file.destination_path == "BioGame/DLC/DLC_MOD_ProjectMilan/BioGame.pcc"));
        assert!(plan.files.iter().any(|file| file.destination_path == "BioGame/DLC/DLC_MOD_ProjectMilan/CookedPCConsole/BIOP_MP_Common.pcc"));
        assert_eq!(plan.splash_source_path.as_deref(), Some("LMP/MilanSplash/splash.bmp"));
        assert!(plan.mod_outputs.contains("biogame/splash/pc/splash.bmp"));
    }

    #[test]
    fn rejects_wrong_game_unsupported_jobs_and_native_code_files() {
        let wrong_name = MODDESC.replace("Legendary Edition Multiplayer", "Unrelated Mod");
        assert!(build_project_milan_install_plan("LMP/ModDesc.ini", &wrong_name, &[("LMP/ProjectMilan/file.pcc".into(), 1)]).is_err());
        let native_file = vec![("LMP/ProjectMilan/evil.dll".into(), 10)];
        assert!(build_project_milan_install_plan("LMP/ModDesc.ini", MODDESC, &native_file).is_err());
        let unsupported = MODDESC.replace("[CUSTOMDLC]", "[BASEGAME]\nModDir=Base\n[CUSTOMDLC]");
        assert!(build_project_milan_install_plan("LMP/ModDesc.ini", &unsupported, &[("LMP/ProjectMilan/file.pcc".into(), 1)]).is_err());
        let unknown_job = MODDESC.replace("[CUSTOMDLC]", "[LMPJOB]\nModDir=SomeFiles\n[CUSTOMDLC]");
        assert!(build_project_milan_install_plan("LMP/ModDesc.ini", &unknown_job, &[("LMP/ProjectMilan/file.pcc".into(), 1)]).is_err());
    }

    #[test]
    fn rejects_path_traversal_and_non_mod_dlc_destinations() {
        let traversal = MODDESC.replace("ProjectMilan", "../outside");
        assert!(build_project_milan_install_plan("LMP/ModDesc.ini", &traversal, &[("LMP/../outside/file.pcc".into(), 1)]).is_err());
        let unsafe_dest = MODDESC.replace("DLC_MOD_ProjectMilan", "NOT_A_DLC");
        assert!(build_project_milan_install_plan("LMP/ModDesc.ini", &unsafe_dest, &[("LMP/ProjectMilan/file.pcc".into(), 1)]).is_err());
    }
}
