//! Production orchestration for a fresh Project Milan/LMP installation.
//!
//! The executor deliberately rebuilds preflight inputs at execution time. A
//! successful earlier UI preflight is informational only; it is never treated
//! as an execution authorization or trusted cache entry.

use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

static WORKSPACE_ID: AtomicU64 = AtomicU64::new(1);

struct TemporaryWorkspace(PathBuf);

impl TemporaryWorkspace {
    fn create() -> Result<Self, String> {
        for _ in 0..128 {
            let id = WORKSPACE_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "ferrum-lmp-install-{}-{id}",
                std::process::id()
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(format!(
                    "cannot create private LMP install workspace {}: {error}",
                    path.display()
                )),
            }
        }
        Err("could not allocate a unique LMP install workspace".into())
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TemporaryWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LmpInstallExecutionResult {
    pub status: String,
    pub installation_root: String,
    pub archive_sha256: String,
    pub update_code: Option<u32>,
    pub update_metadata_warning: Option<String>,
    pub mod_name: String,
    pub mod_version: Option<String>,
    pub project_milan_file_count: usize,
    pub mod_output_count: usize,
    pub lmp_tracked_paths: Vec<String>,
    pub milanhost_version: Option<String>,
    pub milanhost_tracked_paths: Vec<String>,
    pub launcher_installation_root: String,
    pub launcher_mod_version: Option<String>,
    pub launcher_mod_tracked_paths: Vec<String>,
    pub launcher_mod_backup: Option<String>,
    pub launcher_mod_warning: Option<String>,
    pub launcher_support_files: Vec<String>,
    pub launcher_support_warning: Option<String>,
    pub proton_tool: String,
    pub proton_selection_source: String,
    pub ferrum_compat_data_path: String,
    pub retained_backup: Option<String>,
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("cannot inspect LMP archive before installation: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("LMP archive must be a regular file and cannot be a symbolic link".into());
    }
    let mut file = File::open(path)
        .map_err(|error| format!("cannot open LMP archive for verification: {error}"))?;
    let opened = file.metadata()
        .map_err(|error| format!("cannot inspect opened LMP archive: {error}"))?;
    if !opened.is_file() {
        return Err("opened LMP archive is not a regular file".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.dev() != opened.dev() || metadata.ino() != opened.ino() {
            return Err("LMP archive changed while it was being opened; run preflight again".into());
        }
    }
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 1024 * 1024];
    loop {
        let count = file.read(&mut buffer)
            .map_err(|error| format!("cannot hash LMP archive: {error}"))?;
        if count == 0 { break; }
        digest.update(&buffer[..count]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

fn ensure_same_steam_install(
    game_root: &Path,
    selection: &crate::proton::SteamProtonSelection,
) -> Result<(), String> {
    let steam_game_root = selection.steam_library
        .join("steamapps/common/Mass Effect Legendary Edition")
        .canonicalize()
        .map_err(|error| format!(
            "cannot resolve the Legendary Edition installation belonging to Steam's selected Proton tool: {error}"
        ))?;
    let selected_game_root = game_root.canonicalize()
        .map_err(|error| format!("cannot resolve selected LE3 source directory: {error}"))?;
    if !selected_game_root.starts_with(&steam_game_root) {
        return Err(format!(
            "Steam selected Proton from {}, but the selected LE3 source is {}. Select the game directory from the same Steam library so Ferrum does not initialise the wrong Proton runtime.",
            steam_game_root.display(),
            selected_game_root.display()
        ));
    }
    Ok(())
}

/// Rebuild the complete install plan and execute it as one unpublished
/// directory transaction. The selected LE3 source and its Steam Proton prefix
/// are read-only; the LEC bridge receives a separate Ferrum-owned compatdata.
pub fn execute_project_milan_install(
    archive_path: &Path,
    game_root: &Path,
    backup_root: Option<&Path>,
    target_root: &Path,
) -> Result<LmpInstallExecutionResult, String> {
    // Always repeat the full read-only preflight. UI preflight data may be stale
    // or the archive/source files may have changed since the user pressed it.
    let checked = crate::install_preflight::preflight_project_milan_install(
        archive_path, game_root, backup_root, target_root,
    )?;
    let archive_path = PathBuf::from(&checked.archive_path);
    let game_root = PathBuf::from(&checked.game_root);
    let target_root = PathBuf::from(&checked.target_root);
    let backup_root = backup_root
        .map(|path| path.canonicalize()
            .map_err(|error| format!("cannot resolve selected LE3 backup: {error}")))
        .transpose()?;

    let actual_archive_sha256 = sha256_file(&archive_path)?;
    if actual_archive_sha256 != checked.archive_sha256 {
        return Err("LMP archive changed after preflight; run the installation checks again".into());
    }

    // Extract only the signed-manifest and patch subtree into an isolated,
    // automatically cleaned workspace. ModInstaller reads the original archive.
    let workspace = TemporaryWorkspace::create()?;
    let assets = crate::archive::extract_milan_delta_assets(
        &archive_path,
        &workspace.path().join("MilanDelta"),
    )?;
    let plan = crate::install_plan::load_milan_install_plan(&assets.root)?;
    let database = crate::source::load_pinned_le3_database()?;
    let mod_plan = crate::archive::inspect_project_milan_mod_archive(&archive_path)?;

    let delta_filenames = plan.delta_operations.iter()
        .map(|operation| operation.filename.clone())
        .collect::<Vec<_>>();
    let options = crate::copy_manifest::CopyPlanOptions {
        localizations: vec!["INT".into()],
        mod_outputs: mod_plan.mod_outputs.iter().cloned().collect(),
        delta_filenames,
        leave_basegame_tfcs_in_source: false,
    };
    let manifests = crate::upstream_manifest::project_milan_base_copy_manifests();
    let copy_plan = crate::copy_manifest::CopyPlan::build_with_options(
        &game_root,
        &manifests,
        &options,
        |candidate| {
            let Ok(relative) = candidate.strip_prefix(&game_root) else { return false; };
            let relative = relative.to_string_lossy().replace(std::path::MAIN_SEPARATOR, "/");
            crate::source::resolve_vanilla_source(
                &game_root,
                backup_root.as_deref(),
                &relative,
                &database,
                &[],
                b"MEM!",
            ).is_ok()
        },
    )?;
    if !copy_plan.missing_required.is_empty() {
        let preview = copy_plan.missing_required.iter().take(8)
            .cloned().collect::<Vec<_>>().join(", ");
        return Err(format!(
            "{} required LE3 source file(s) became unavailable after preflight. First missing files: {}",
            copy_plan.missing_required.len(), preview
        ));
    }

    let resolved_copies = crate::copy_manifest::resolve_copy_sources(
        &copy_plan,
        &game_root,
        backup_root.as_deref(),
        &database,
        &[],
        b"MEM!",
    )?;
    let (_, schedule) = crate::install_pipeline::prepare_project_milan_install_schedule_for_plan(
        &archive_path,
        &plan,
        &resolved_copies,
    )?;

    // Re-hash immediately before starting the transaction. This prevents a
    // package swap during manifest/copy-plan reconstruction from being used.
    if sha256_file(&archive_path)? != checked.archive_sha256 {
        return Err("LMP archive changed while installation was being prepared; no files were installed".into());
    }

    let selection = crate::proton::discover_steam_proton()?;
    ensure_same_steam_install(&game_root, &selection)?;

    let module_executable = std::env::current_exe()
        .map_err(|error| format!("cannot locate Ferrum Mass Effect module executable: {error}"))?;
    let module_directory = module_executable.parent()
        .ok_or("Ferrum Mass Effect module executable has no parent directory")?;
    let helper = module_directory.join("Ferrum.LecBridge.exe");
    let helper_metadata = fs::symlink_metadata(&helper)
        .map_err(|error| format!("bundled LEC bridge is missing: {error}"))?;
    if helper_metadata.file_type().is_symlink() || !helper_metadata.is_file() {
        return Err(format!("bundled LEC bridge is not a regular file: {}", helper.display()));
    }

    // archive::data_root is .../ferrum/mass-effect/imports. Keep the Proton
    // prefix and Oodle cache beside that private module-data directory.
    let imports_root = crate::archive::data_root()?;
    let module_data_root = imports_root.parent()
        .ok_or("cannot determine Ferrum Mass Effect module data directory")?;
    let ferrum_compat_data = module_data_root.join("lmp-proton-compatdata");
    let oodle_cache = module_data_root.join("oodle-cache");
    let codec = crate::lec_bridge::WineLecPackageCodec::from_steam_selection(
        &selection,
        helper,
        game_root.clone(),
        oodle_cache.clone(),
        &ferrum_compat_data,
    )?;

    let capabilities = crate::install_plan::ExecutionCapabilities {
        package_codec: true,
        tlk_xml_v1_codec: true,
        lmp_licensee_conversion: true,
        project_milan_mod_installer: true,
        // The bundled LEC bridge ports ME3Tweaks' linker-patch validation,
        // mount-order resolution, package copy and coalesced index generation.
        linker_patch_merge: true,
        autotoc: true,
        lmp_native_support: true,
    };
    // ModInstaller outputs are derived from the selected, inspected archive.
    // They may be outside slash.json's finalfiles list but are still expected
    // files in the final target, so explicitly whitelist only that derived set.
    let allowed_extra_files: Vec<String> = schedule.mod_output_paths.iter().cloned().collect();
    let context = crate::install_pipeline::MilanInstallExecutionContext {
        plan: &plan,
        schedule: &schedule,
        resolved_copies: &resolved_copies,
        codec: &codec,
        game_root: &game_root,
        backup_root: backup_root.as_deref(),
        database: &database,
        manifest_root: &assets.root,
        slash_payload_root: &assets.root,
        lmp_archive_path: &archive_path,
        lmp_archive_sha256: &checked.archive_sha256,
        extra_unchecked: &[],
        mem_marker: b"MEM!",
        allowed_extra_files: &allowed_extra_files,
        capabilities,
    };

    let (commit, mod_result) =
        crate::install_pipeline::execute_project_milan_install_transactionally(
            &target_root,
            context,
            |staging_root, _plan| codec.run_lmp_linker_patch_merge(staging_root),
            |_staging_root, _plan| Ok(Vec::new()),
        )?;

    // _metacmm.txt deliberately stores a Nexus update ID, not the ME3Tweaks
    // classic updater-service code. Persist the real code parsed from the
    // imported source ModDesc so later updates can use the classic protocol.
    let update_metadata = crate::update::FerrumLmpInstallMetadata {
        schema_version: 1,
        update_code: mod_plan.update_code,
        mod_name: Some(mod_result.mod_name.clone()),
        mod_version: mod_result.mod_version.clone().or_else(|| mod_plan.mod_version.clone()),
        archive_sha256: Some(checked.archive_sha256.clone()),
    };
    let update_metadata_warning =
        crate::update::write_ferrum_lmp_install_metadata(&commit.target, &update_metadata).err();

    let mut lmp_tracked_paths = plan.final_files.iter()
        .map(|file| file.filename.replace('\\', "/"))
        .chain(mod_result.mod_outputs.iter().map(|path| path.replace('\\', "/")))
        .collect::<Vec<_>>();
    lmp_tracked_paths.sort_by_key(|path| path.to_ascii_lowercase());
    lmp_tracked_paths.dedup_by(|left, right| left.eq_ignore_ascii_case(right));
    lmp_tracked_paths.retain(|relative| {
        let path = commit.target.join(relative);
        fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
    });
    lmp_tracked_paths.extend(collect_regular_files(
        &commit.target.join("BioGame/LinkerPatches"),
        &commit.target,
    ));
    lmp_tracked_paths.sort_by_key(|path| path.to_ascii_lowercase());
    lmp_tracked_paths.dedup_by(|left, right| left.eq_ignore_ascii_case(right));

    let (milanhost_version, milanhost_tracked_paths) = find_installed_milanhost(&commit.target);

    // The optional Project Milan Launcher mod itself is a separate LELAUNCHER
    // package, but its native integration is installed here into the sibling
    // Launcher target. Failure is reported separately because the LMP target
    // has already been safely committed and must not be misreported as absent.
    let launcher_root = commit.target.parent()
        .ok_or("LMP installation directory has no sibling Launcher location")?
        .join("Launcher");
    let launcher_mod_result =
        crate::archive::install_project_milan_launcher_mod_from_archive(&archive_path, &launcher_root);
    let (launcher_mod_version, launcher_mod_tracked_paths, launcher_mod_backup, launcher_mod_warning) =
        match launcher_mod_result {
            Ok(result) => (
                result.mod_version,
                result.installed_files,
                result.retained_backup,
                None,
            ),
            Err(error) => (None, Vec::new(), None, Some(error)),
        };
    let (launcher_support_files, launcher_support_warning) =
        match crate::native_mods::install_milan_launcher_support(&launcher_root) {
            Ok(files) => (files, None),
            Err(error) => (Vec::new(), Some(error)),
        };
    let install_status = if launcher_mod_warning.is_some() || launcher_support_warning.is_some() {
        "installed_with_launcher_warning"
    } else {
        "installed"
    };

    Ok(LmpInstallExecutionResult {
        status: install_status.into(),
        installation_root: commit.target.display().to_string(),
        archive_sha256: checked.archive_sha256,
        update_code: mod_plan.update_code,
        update_metadata_warning,
        mod_name: mod_result.mod_name,
        mod_version: mod_result.mod_version,
        project_milan_file_count: mod_result.installed_file_count,
        mod_output_count: mod_result.mod_outputs.len(),
        lmp_tracked_paths,
        milanhost_version,
        milanhost_tracked_paths,
        launcher_installation_root: launcher_root.display().to_string(),
        launcher_mod_version,
        launcher_mod_tracked_paths,
        launcher_mod_backup,
        launcher_mod_warning,
        launcher_support_files,
        launcher_support_warning,
        proton_tool: selection.tool_name,
        proton_selection_source: selection.selection_source,
        ferrum_compat_data_path: codec.steam_compat_data_path
            .as_ref().map(|path| path.display().to_string()).unwrap_or_default(),
        retained_backup: commit.retained_backup.map(|path| path.display().to_string()),
    })
}


fn compare_milanhost_versions(left: &str, right: &str) -> std::cmp::Ordering {
    let parse = |value: &str| {
        value.split('.')
            .map(|part| part.parse::<u64>().unwrap_or(0))
            .collect::<Vec<_>>()
    };
    let left = parse(left);
    let right = parse(right);
    for index in 0..left.len().max(right.len()) {
        let left_part = left.get(index).copied().unwrap_or(0);
        let right_part = right.get(index).copied().unwrap_or(0);
        match left_part.cmp(&right_part) {
            std::cmp::Ordering::Equal => {}
            ordering => return ordering,
        }
    }
    std::cmp::Ordering::Equal
}

fn find_installed_milanhost(root: &Path) -> (Option<String>, Vec<String>) {
    let asi_root = root.join("Binaries/Win64/ASI");
    let metadata = match fs::symlink_metadata(&asi_root) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() =>
            return (None, Vec::new()),
        Ok(metadata) => metadata,
        Err(_) => return (None, Vec::new()),
    };
    let _ = metadata;
    let mut found = Vec::new();
    let Ok(entries) = fs::read_dir(&asi_root) else { return (None, Vec::new()); };
    for entry in entries {
        let Ok(entry) = entry else { continue; };
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(version) = name.strip_prefix("LMPMilanHost-v").and_then(|value| value.strip_suffix(".asi")) else {
            continue;
        };
        if version.is_empty() || !version.split('.').all(|part| {
            !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())
        }) {
            continue;
        }
        let Ok(metadata) = fs::symlink_metadata(entry.path()) else { continue; };
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            continue;
        }
        found.push((version.to_owned(), format!("Binaries/Win64/ASI/{name}")));
    }
    found.sort_by(|left, right| compare_milanhost_versions(&left.0, &right.0));
    let Some((version, path)) = found.pop() else {
        return (None, Vec::new());
    };
    (Some(version), vec![path])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{time::{SystemTime, UNIX_EPOCH}};

    fn temp_root() -> PathBuf {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir().join(format!("ferrum-lmp-executor-{}-{nonce}", std::process::id()))
    }

    #[test]
    fn temporary_workspace_is_removed_when_scope_ends() {
        let path = {
            let workspace = TemporaryWorkspace::create().unwrap();
            let path = workspace.path().to_path_buf();
            assert!(path.is_dir());
            path
        };
        assert!(!path.exists());
    }

    #[test]
    fn proton_selection_must_belong_to_the_selected_steam_game_install() {
        let root = temp_root();
        let library = root.join("steam-library");
        let game = library.join("steamapps/common/Mass Effect Legendary Edition/Game/ME3");
        let other = root.join("unrelated-game");
        fs::create_dir_all(&game).unwrap();
        fs::create_dir_all(&other).unwrap();
        let selection = crate::proton::SteamProtonSelection {
            steam_root: root.join("steam-root"),
            steam_library: library,
            proton_executable: root.join("Proton/proton"),
            compat_data_path: root.join("steam-library/steamapps/compatdata/1328670"),
            tool_name: "proton-experimental".into(),
            selection_source: "test selection".into(),
        };
        assert!(ensure_same_steam_install(&game, &selection).is_ok());
        assert!(ensure_same_steam_install(&other, &selection).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn milanhost_version_comparison_is_numeric_and_zero_padded() {
        assert!(compare_milanhost_versions("25.0", "9.0").is_gt());
        assert!(compare_milanhost_versions("25.10", "25.9").is_gt());
        assert_eq!(
            compare_milanhost_versions("25.0", "25.0.0"),
            std::cmp::Ordering::Equal
        );
    }

    #[test]
    fn finds_and_versions_the_separately_tracked_milanhost_component() {
        let root = temp_root();
        let asi = root.join("Binaries/Win64/ASI");
        fs::create_dir_all(&asi).unwrap();
        fs::write(asi.join("LMPMilanHost-v9.0.asi"), b"old milanhost").unwrap();
        fs::write(asi.join("LMPMilanHost-v25.0.asi"), b"milanhost").unwrap();
        fs::write(asi.join("OtherPlugin.asi"), b"other").unwrap();
        let (version, paths) = find_installed_milanhost(&root);
        assert_eq!(version.as_deref(), Some("25.0"));
        assert_eq!(paths, vec!["Binaries/Win64/ASI/LMPMilanHost-v25.0.asi"]);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn refuses_a_symlinked_milanhost_directory() {
        use std::os::unix::fs::symlink;
        let root = temp_root();
        let outside = temp_root().with_extension("outside");
        fs::create_dir_all(root.join("Binaries/Win64")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, root.join("Binaries/Win64/ASI")).unwrap();
        assert_eq!(find_installed_milanhost(&root), (None, Vec::new()));
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }
}


fn collect_regular_files(directory: &Path, root: &Path) -> Vec<String> {
    let mut pending = vec![directory.to_path_buf()];
    let mut found = Vec::new();
    while let Some(current) = pending.pop() {
        let Ok(entries) = fs::read_dir(&current) else { continue; };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(metadata) = fs::symlink_metadata(&path) else { continue; };
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                pending.push(path);
            } else if metadata.is_file() {
                if let Ok(relative) = path.strip_prefix(root) {
                    found.push(relative.to_string_lossy().replace('\\', "/"));
                }
            }
        }
    }
    found
}
