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

    // Keep an immutable Ferrum-owned copy of the combined package and a
    // separate source Mod Manager library tree. The latter is the target of
    // ME3Tweaks' official .lmpdelta updater; it is not the deployed game root.
    let imported_package = crate::archive::import(&archive_path)?;
    if !imported_package.sha256.eq_ignore_ascii_case(&checked.archive_sha256) {
        return Err("content-addressed LMP import hash does not match the installation preflight".into());
    }
    let imports_root = crate::archive::data_root()?;
    let module_data_root = imports_root.parent()
        .ok_or("cannot determine Ferrum Mass Effect module data directory")?;
    let source_library_root = module_data_root.join("lmp-library")
        .join(&checked.archive_sha256).join("source");
    match fs::symlink_metadata(&source_library_root) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err("cached LMP source library path is not a real directory".into());
        }
        Ok(_) => {
            let cached = crate::update::read_classic_mod_metadata(&source_library_root)?;
            if !cached.mod_name.as_deref().is_some_and(|name| name.eq_ignore_ascii_case(&mod_plan.mod_name))
                || cached.mod_version.as_deref() != mod_plan.mod_version.as_deref() {
                return Err("cached LMP source library does not match the imported package; remove the corrupted Ferrum library cache and import again".into());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let parent = source_library_root.parent().ok_or("LMP source library has no parent directory")?;
            fs::create_dir_all(parent)
                .map_err(|error| format!("cannot create Ferrum LMP source library cache: {error}"))?;
            crate::archive::extract_project_milan_library(
                Path::new(&imported_package.stored_path),
                &source_library_root,
            )?;
            let cached = crate::update::read_classic_mod_metadata(&source_library_root)?;
            if !cached.mod_name.as_deref().is_some_and(|name| name.eq_ignore_ascii_case(&mod_plan.mod_name))
                || cached.mod_version.as_deref() != mod_plan.mod_version.as_deref() {
                let _ = fs::remove_dir_all(&source_library_root);
                return Err("extracted LMP source library does not match the imported package ModDesc".into());
            }
        }
        Err(error) => return Err(format!("cannot inspect Ferrum LMP source library cache: {error}")),
    }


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


fn canonical_existing_lmp_root(path: &Path) -> Result<(PathBuf, crate::LmpInspection), String> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("cannot inspect selected LMP installation {}: {error}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("selected LMP installation must be a real directory, not a symbolic link".into());
    }
    let root = path.canonicalize().map_err(|error| format!("cannot resolve selected LMP installation: {error}"))?;
    let inspection = crate::inspect_lmp_install(&root)?;
    if inspection.status == "not_lmp" || !inspection.lmp_mod_found {
        return Err("selected directory is not a recognised standalone LMP installation".into());
    }
    Ok((root, inspection))
}

fn allocate_update_sibling(target: &Path, label: &str) -> Result<PathBuf, String> {
    let parent = target.parent().ok_or("LMP installation has no parent directory")?;
    let name = target.file_name().ok_or("LMP installation has no final directory name")?.to_string_lossy();
    for _ in 0..128 {
        let sequence = WORKSPACE_ID.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{name}.ferrum-{label}-{}-{sequence}", std::process::id()));
        match fs::symlink_metadata(&candidate) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(candidate),
            Ok(_) => continue,
            Err(error) => return Err(format!("cannot inspect LMP update staging path {}: {error}", candidate.display())),
        }
    }
    Err("cannot allocate a unique LMP update staging directory".into())
}

fn compare_lmp_versions(left: &str, right: &str) -> std::cmp::Ordering {
    compare_milanhost_versions(left, right)
}

pub fn preflight_project_milan_update(
    archive_path: &Path,
    game_root: &Path,
    backup_root: Option<&Path>,
    installed_root: &Path,
) -> Result<serde_json::Value, String> {
    let (installed_root, installed) = canonical_existing_lmp_root(installed_root)?;
    let stage_root = allocate_update_sibling(&installed_root, "update-preflight")?;
    let plan = crate::install_preflight::preflight_project_milan_install(archive_path, game_root, backup_root, &stage_root)?;
    if let (Some(current), Some(requested)) = (installed.version.as_deref(), plan.mod_version.as_deref()) {
        if compare_lmp_versions(requested, current).is_lt() {
            return Err(format!("selected package version {requested} is older than installed version {current}; Ferrum will not downgrade the installation"));
        }
    }
    Ok(serde_json::json!({
        "status":"ready_to_update",
        "installed_root":installed_root.display().to_string(),
        "installed_version":installed.version,
        "target_version":plan.mod_version,
        "archive_path":plan.archive_path,
        "archive_sha256":plan.archive_sha256,
        "mod_name":plan.mod_name,
        "launcher_mod_name":plan.launcher_mod_name,
        "launcher_mod_version":plan.launcher_mod_version,
        "final_file_count":plan.final_file_count,
        "copied_file_count":plan.copied_file_count,
        "delta_file_count":plan.delta_file_count,
        "slash_build_count":plan.slash_build_count,
        "slash_patch_count":plan.slash_patch_count,
        "slash_deletion_count":plan.slash_deletion_count
    }))
}

pub fn execute_project_milan_update(
    archive_path: &Path,
    game_root: &Path,
    backup_root: Option<&Path>,
    installed_root: &Path,
) -> Result<LmpInstallExecutionResult, String> {
    let (installed_root, installed) = canonical_existing_lmp_root(installed_root)?;
    let stage_root = allocate_update_sibling(&installed_root, "update-stage")?;
    let mut result = match execute_project_milan_install(archive_path, game_root, backup_root, &stage_root) {
        Ok(result) => result,
        Err(error) => {
            let _ = fs::remove_dir_all(&stage_root);
            return Err(error);
        }
    };
    let stage_meta = fs::symlink_metadata(&stage_root)
        .map_err(|error| format!("updated LMP stage was not published: {error}"))?;
    if stage_meta.file_type().is_symlink() || !stage_meta.is_dir() {
        let _ = fs::remove_dir_all(&stage_root);
        return Err("updated LMP staging target is not a real directory; the original installation was left untouched".into());
    }
    let staged = crate::inspect_lmp_install(&stage_root)?;
    if staged.status == "not_lmp" || !staged.lmp_mod_found {
        let _ = fs::remove_dir_all(&stage_root);
        return Err("rebuilt LMP target failed installation recognition; the original installation was left untouched".into());
    }
    if let (Some(current), Some(requested)) = (installed.version.as_deref(), staged.version.as_deref()) {
        if compare_lmp_versions(requested, current).is_lt() {
            let _ = fs::remove_dir_all(&stage_root);
            return Err(format!("rebuilt package {requested} is older than installed LMP {current}; original installation was left untouched"));
        }
    }
    let rollback_root = allocate_update_sibling(&installed_root, "rollback")?;
    fs::rename(&installed_root, &rollback_root)
        .map_err(|error| format!("cannot move current LMP directory to rollback backup: {error}"))?;
    if let Err(publish_error) = fs::rename(&stage_root, &installed_root) {
        if let Err(restore_error) = fs::rename(&rollback_root, &installed_root) {
            return Err(format!("publishing updated LMP failed ({publish_error}); restoring the previous installation also failed ({restore_error}); previous installation remains at {}", rollback_root.display()));
        }
        let _ = fs::remove_dir_all(&stage_root);
        return Err(format!("publishing updated LMP failed; the previous installation was restored: {publish_error}"));
    }
    result.status = if result.launcher_mod_warning.is_some() || result.launcher_support_warning.is_some() {
        "updated_with_launcher_warning".into()
    } else {
        "updated".into()
    };
    result.installation_root = installed_root.display().to_string();
    result.retained_backup = Some(rollback_root.display().to_string());
    Ok(result)
}

fn get_or_extract_lmp_source_library(
    metadata: &crate::update::FerrumLmpInstallMetadata,
) -> Result<(PathBuf, PathBuf), String> {
    let archive_hash = metadata.archive_sha256.as_deref()
        .ok_or("this LMP installation has no Ferrum source-package record; import and reinstall it with Ferrum before automatic Delta updates")?;
    let archive = crate::archive::resolve_imported_package(archive_hash)?;
    let library_root = crate::archive::source_library_cache_path(archive_hash)?;
    match fs::symlink_metadata(&library_root) {
        Ok(info) if info.file_type().is_symlink() || !info.is_dir() => return Err("Ferrum LMP source library cache path is not a real directory".into()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(library_root.parent().ok_or("LMP source library cache has no parent")?)
                .map_err(|error| format!("cannot create Ferrum LMP source library cache: {error}"))?;
            crate::archive::extract_project_milan_library(&archive, &library_root)?;
        }
        Err(error) => return Err(format!("cannot inspect Ferrum LMP source library: {error}")),
    }
    let cached = crate::update::read_classic_mod_metadata(&library_root)?;
    if let Some(expected) = metadata.mod_name.as_deref() {
        if !cached.mod_name.as_deref().is_some_and(|name| name.eq_ignore_ascii_case(expected)) {
            return Err("Ferrum LMP source library name does not match installed LMP metadata".into());
        }
    }
    if let (Some(expected), Some(actual)) = (metadata.mod_version.as_deref(), cached.mod_version.as_deref()) {
        if !compare_lmp_versions(expected, actual).is_eq() {
            return Err(format!("Ferrum source library is at {actual}, but installed LMP is at {expected}; source and game versions do not match"));
        }
    }
    Ok((archive, library_root))
}

pub fn check_project_milan_delta_update(
    installation_root: &Path,
) -> Result<crate::lmp_delta_update::LmpDeltaUpdateCheck, String> {
    let (root, inspection) = canonical_existing_lmp_root(installation_root)?;
    let metadata = crate::update::read_ferrum_lmp_install_metadata(&root)?
        .ok_or("this LMP installation was not installed by Ferrum; import and reinstall it once to enable automatic .lmpdelta updates")?;
    let (_, library_root) = get_or_extract_lmp_source_library(&metadata)?;
    let source = crate::update::read_classic_mod_metadata(&library_root)?;
    let game_version = inspection.version.as_deref()
        .ok_or("installed LMP release version could not be established; automatic Delta update is unsafe")?;
    let source_version = source.mod_version.as_deref()
        .ok_or("Ferrum source Mod Manager library has no release version; automatic Delta update is unsafe")?;
    if !compare_lmp_versions(game_version, source_version).is_eq() {
        return Err(format!("LMP game version {game_version} differs from Ferrum source library version {source_version}; automatic Delta updates are blocked"));
    }
    crate::lmp_delta_update::check_library_update(&library_root)
}

pub fn execute_project_milan_delta_update(
    installation_root: &Path,
    game_root: &Path,
    backup_root: Option<&Path>,
) -> Result<serde_json::Value, String> {
    let (installation_root, installed) = canonical_existing_lmp_root(installation_root)?;
    let metadata = crate::update::read_ferrum_lmp_install_metadata(&installation_root)?
        .ok_or("this LMP installation has no Ferrum-managed source package metadata; use the full-package update workflow")?;
    let (original_archive, library_root) = get_or_extract_lmp_source_library(&metadata)?;
    let game_version = installed.version.as_deref()
        .ok_or("installed LMP release version could not be established; automatic Delta update is unsafe")?;
    let source_metadata = crate::update::read_classic_mod_metadata(&library_root)?;
    let source_version = source_metadata.mod_version.as_deref()
        .ok_or("Ferrum source Mod Manager library has no release version; automatic Delta update is unsafe")?;
    if !compare_lmp_versions(game_version, source_version).is_eq() {
        return Err(format!("LMP game version {game_version} differs from Ferrum source library version {source_version}; automatic Delta update is blocked"));
    }
    let check = crate::lmp_delta_update::check_library_update(&library_root)?;
    if !check.delta_available {
        return Err(format!("No direct official .lmpdelta is available for {} -> {}. Use the full-release workflow: {}", check.installed_version, check.latest_version, check.full_release_url));
    }

    let selection = crate::proton::discover_steam_proton()?;
    ensure_same_steam_install(game_root, &selection)?;
    let module_executable = std::env::current_exe().map_err(|error| format!("cannot locate Ferrum Mass Effect module executable: {error}"))?;
    let module_directory = module_executable.parent().ok_or("Ferrum module executable has no parent directory")?;
    let helper = module_directory.join("Ferrum.LecBridge.exe");
    let helper_metadata = fs::symlink_metadata(&helper).map_err(|error| format!("bundled LEC bridge is missing: {error}"))?;
    if helper_metadata.file_type().is_symlink() || !helper_metadata.is_file() {
        return Err(format!("bundled LEC bridge is not a regular file: {}", helper.display()));
    }
    let imports = crate::archive::data_root()?;
    let module_data = imports.parent().ok_or("cannot determine Ferrum Mass Effect module data directory")?;
    let codec = crate::lec_bridge::WineLecPackageCodec::from_steam_selection(
        &selection, helper, game_root.to_path_buf(),
        module_data.join("oodle-cache"), module_data.join("lmp-proton-compatdata"),
    )?;

    let workspace = TemporaryWorkspace::create()?;
    let updated_library = workspace.path().join("updated-library");
    let delta = crate::lmp_delta_update::update_library_to_staging(&library_root, &updated_library, &codec)?;
    if let Some(current) = installed.version.as_deref() {
        if !compare_lmp_versions(&delta.updated_version, current).is_gt() {
            return Err("official Delta target version is not newer than the installed game version".into());
        }
    }
    let rebuilt_package = workspace.path().join("updated-combined-package.zip");
    let imported = crate::archive::repack_project_milan_with_updated_library(
        &original_archive, &updated_library, &rebuilt_package,
    )?;
    let install = execute_project_milan_update(
        Path::new(&imported.stored_path), game_root, backup_root, &installation_root,
    )?;
    Ok(serde_json::json!({
        "status":install.status,
        "update_method":"official_me3tweaks_lmp_delta_v2",
        "installed_version":check.installed_version,
        "updated_version":delta.updated_version,
        "latest_version":check.latest_version,
        "delta_archive_sha256":delta.archive_sha256,
        "delta_bundle_sha256":delta.bundle_sha256,
        "source_file_count":delta.source_file_count,
        "final_file_count":delta.final_file_count,
        "operation_count":delta.operation_count,
        "new_package_sha256":imported.sha256,
        "installation_root":install.installation_root,
        "retained_backup":install.retained_backup,
        "lmp_tracked_paths":install.lmp_tracked_paths,
        "milanhost_version":install.milanhost_version,
        "milanhost_tracked_paths":install.milanhost_tracked_paths,
        "launcher_installation_root":install.launcher_installation_root,
        "launcher_mod_version":install.launcher_mod_version,
        "launcher_mod_warning":install.launcher_mod_warning,
        "launcher_support_files":install.launcher_support_files,
        "launcher_support_warning":install.launcher_support_warning,
        "explanation":"Ferrum updated the source library using the official Delta, repacked the combined package, then rebuilt and replaced the LMP game installation. The prior game directory is retained as a rollback backup."
    }))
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
