//! Single publication boundary for a complete Project Milan fresh install.
//!
//! The operation-specific executors remain deliberately separate. The caller
//! supplies one staging callback that runs them in upstream order (vanilla
//! copy, MilanDelta, licensee conversion, slash, ModInstaller, finalization).
//! No output becomes visible at the target until the callback succeeds and
//! every manifest-declared final-file expectation has been verified.

use crate::{
    install_plan::{ExecutionCapabilities, MilanInstallPlan},
    transaction::{InstallCommit, InstallTransaction},
};
use std::path::{Path, PathBuf};

/// Run MilanDelta against the transaction staging tree, then perform the
/// upstream LE3-to-LMP licensee conversion over the complete staged tree.
/// Vanilla CopyManifest files must already have been staged. Raw, package
/// and TLK XML entries are dispatched to their verified format-specific codecs.
/// Slash, ModInstaller and finalization are later phases, not included here.
pub fn execute_delta_and_licensee_stage<C: crate::installer::MilanPackageCodec>(
    plan: &MilanInstallPlan,
    codec: &C,
    game_root: &Path,
    backup_root: Option<&Path>,
    database: &crate::source::VanillaDatabase,
    manifest_root: &Path,
    staging_root: &Path,
    extra_unchecked: &[&str],
    mem_marker: &[u8],
) -> Result<Vec<crate::delta_executor::PackageDeltaResult>, String> {
    let results = crate::delta_executor::execute_delta_operations_with_package_codec(
        &plan.delta_operations, codec, game_root, backup_root, database,
        manifest_root, staging_root, extra_unchecked, mem_marker,
    )?;
    crate::licensee::convert_tree_to_lmp(staging_root)?;
    Ok(results)
}

/// Execute the complete supported file-transformation sequence in staging:
/// MilanDelta, LMP licensee conversion, then Milan slash operations.
///
/// CopyManifest files must be staged first. The caller remains responsible for
/// Project Milan ModInstaller, linker merge, AutoTOC and Bink bypass before
/// committing the transaction. Any failure leaves publication to the caller
/// uncommitted, so the enclosing InstallTransaction can discard staging.
pub fn execute_core_milan_file_stages<C: crate::installer::MilanPackageCodec>(
    plan: &MilanInstallPlan,
    codec: &C,
    game_root: &Path,
    backup_root: Option<&Path>,
    database: &crate::source::VanillaDatabase,
    manifest_root: &Path,
    slash_payload_root: &Path,
    staging_root: &Path,
    extra_unchecked: &[&str],
    mem_marker: &[u8],
) -> Result<(), String> {
    execute_delta_and_licensee_stage(
        plan, codec, game_root, backup_root, database, manifest_root,
        staging_root, extra_unchecked, mem_marker,
    )?;
    crate::slash::execute_supported_slash_operations_with_package_codec(
        &plan.slash_operations, &plan.final_files, codec,
        slash_payload_root, staging_root,
    )?;
    Ok(())
}

/// Stage the already-resolved vanilla CopyManifest inventory, then run the
/// supported MilanDelta, LMP licensee and slash transformations in upstream
/// order. The caller must have completed CopyManifest expansion and MD5T/backup
/// source resolution before invoking this function. `left_in_source` entries
/// are intentionally not copied into the standalone target.
pub fn execute_copy_and_core_file_stages<C: crate::installer::MilanPackageCodec>(
    plan: &MilanInstallPlan,
    codec: &C,
    resolved_copies: &crate::copy_manifest::ResolvedCopyPlan,
    game_root: &Path,
    backup_root: Option<&Path>,
    database: &crate::source::VanillaDatabase,
    manifest_root: &Path,
    slash_payload_root: &Path,
    staging_root: &Path,
    extra_unchecked: &[&str],
    mem_marker: &[u8],
) -> Result<(), String> {
    crate::copy_manifest::stage_resolved_copies(
        staging_root, game_root, backup_root, &resolved_copies.copies,
    )?;
    execute_core_milan_file_stages(
        plan, codec, game_root, backup_root, database, manifest_root,
        slash_payload_root, staging_root, extra_unchecked, mem_marker,
    )
}

fn resolved_slash_vanilla_sources(
    resolved_copies: &crate::copy_manifest::ResolvedCopyPlan,
) -> std::collections::HashMap<String, crate::slash::SlashVanillaSource> {
    resolved_copies.copies.iter().chain(resolved_copies.left_in_source.iter())
        .map(|copy| (
            copy.destination.to_string_lossy().replace('\\', "/").to_ascii_lowercase(),
            crate::slash::SlashVanillaSource {
                root: copy.source_root.clone(),
                path: copy.source.clone(),
                effective_size: copy.source_length,
                expected_md5s: copy.expected_md5s.clone(),
            },
        )).collect()
}

/// Execute the base-game portion of an upstream-classified slash schedule.
///
/// Vanilla files replaced by slash builds or deletions are omitted from
/// CopyManifest staging. Remaining copies receive MilanDelta and LMP licensee
/// conversion; inline builds read their unmodified sources directly from LE3;
/// base-file slash patches are then applied to the completed staged files.
/// ModInstaller-owned patches/builds/deletions are intentionally deferred to
/// the post-install helpers and must not be run before ModInstaller completes.
pub fn execute_scheduled_base_file_stages<C: crate::installer::MilanPackageCodec>(
    plan: &MilanInstallPlan,
    schedule: &crate::install_plan::SlashExecutionSchedule,
    resolved_copies: &crate::copy_manifest::ResolvedCopyPlan,
    codec: &C,
    game_root: &Path,
    backup_root: Option<&Path>,
    database: &crate::source::VanillaDatabase,
    manifest_root: &Path,
    slash_payload_root: &Path,
    staging_root: &Path,
    extra_unchecked: &[&str],
    mem_marker: &[u8],
) -> Result<Vec<crate::delta_executor::PackageDeltaResult>, String> {
    let normalized = |value: &str| value.replace('\\', "/").to_ascii_lowercase();
    let skipped: std::collections::HashSet<String> = schedule.base_files_to_skip
        .iter().map(|path| normalized(path)).collect();

    let mut filtered_copies = resolved_copies.clone();
    let final_paths: std::collections::HashSet<String> = plan.final_files.iter()
        .map(|file| normalized(&file.filename)).collect();
    filtered_copies.copies.retain(|copy| {
        let destination = normalized(&copy.destination.to_string_lossy());
        !skipped.contains(&destination)
            && (plan.final_files.is_empty()
                || final_paths.contains(&destination)
                || crate::final_validation::is_excluded_final_state_path(&destination))
    });
    let retained: std::collections::HashSet<String> = filtered_copies.copies
        .iter().map(|copy| normalized(&copy.destination.to_string_lossy())).collect();

    let mut base_plan = plan.clone();
    base_plan.delta_operations.retain(|operation| retained.contains(&normalized(&operation.filename)));
    base_plan.slash_operations = schedule.base_file_patches.iter()
        .filter(|patch| retained.contains(&normalized(&patch.filename)))
        .cloned().map(crate::install_plan::SlashOperation::Patch).collect();
    base_plan.final_files.clear();

    crate::copy_manifest::stage_resolved_copies(
        staging_root, game_root, backup_root, &filtered_copies.copies,
    )?;
    let delta_results = execute_delta_and_licensee_stage(
        &base_plan, codec, game_root, backup_root, database, manifest_root,
        staging_root, extra_unchecked, mem_marker,
    )?;

    let inline_builds: Vec<crate::slash::SlashBuild> = schedule.inline_builds.iter().map(|build| {
        crate::slash::SlashBuild {
            filename: build.filename.clone(),
            sources: build.sources.iter().map(|source| crate::slash::SlashBuildSource {
                filename: source.filename.clone(),
                payload: source.is_payload,
                size: source.size,
            }).collect(),
            segments: build.segments.iter().map(|segment| crate::slash::SlashBuildSegment {
                source_index: segment.source_index,
                offset: segment.offset,
                length: segment.length,
            }).collect(),
            destination_size: build.destination_size,
            destination_sha256: build.destination_sha256.clone(),
        }
    }).collect();
    if !base_plan.slash_operations.is_empty() {
        crate::slash::execute_supported_slash_operations_with_package_codec(
            &base_plan.slash_operations, &[], codec, slash_payload_root, staging_root,
        )?;
    }

    let vanilla_sources = resolved_slash_vanilla_sources(resolved_copies);
    let no_mod_outputs = std::collections::HashSet::new();
    crate::slash::execute_scheduled_raw_builds_with_sources(
        &inline_builds, slash_payload_root, &no_mod_outputs,
        &vanilla_sources, staging_root,
    )?;
    Ok(delta_results)
}

/// Apply one Project Milan ModInstaller output patch from the
/// post-file-installed callback. The target file must already exist beneath
/// the unpublished staging tree.
pub fn execute_mod_installed_slash_patch<C: crate::installer::MilanPackageCodec>(
    patch: &crate::install_plan::SlashPatchOperation,
    codec: &C,
    slash_payload_root: &Path,
    staging_root: &Path,
) -> Result<(), String> {
    crate::slash::execute_supported_slash_operations_with_package_codec(
        &[crate::install_plan::SlashOperation::Patch(patch.clone())],
        &[], codec, slash_payload_root, staging_root,
    )?;
    Ok(())
}

fn ensure_staging_directory(root: &Path, relative: &str) -> Result<PathBuf, String> {
    let relative = crate::validate_relative_path(relative)
        .map_err(|e| format!("unsafe staging directory path {relative}: {e}"))?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component.as_os_str());
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(format!("staging directory traverses a symbolic link: {}", current.display()));
            }
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Err(format!("staging directory component is not a directory: {}", current.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&current)
                    .map_err(|e| format!("cannot create staging directory {}: {e}", current.display()))?;
            }
            Err(error) => return Err(format!("cannot inspect staging directory {}: {error}", current.display())),
        }
    }
    Ok(current)
}

/// Perform the two upstream target-preparation operations that occur after
/// CopyManifest/delta processing and before Project Milan ModInstaller:
/// rename the LE3 executable and create Engine/Shaders.
pub fn prepare_project_milan_target(staging_root: &Path) -> Result<(), String> {
    let root_metadata = std::fs::symlink_metadata(staging_root)
        .map_err(|e| format!("cannot inspect Milan staging root: {e}"))?;
    if root_metadata.file_type().is_symlink() || !root_metadata.is_dir() {
        return Err("Milan staging root must be a real directory".into());
    }
    let binary_directory = ensure_staging_directory(staging_root, "Binaries/Win64")?;
    let source = binary_directory.join("MassEffect3.exe");
    let destination = binary_directory.join("MassEffectMultiplayer.exe");
    let source_metadata = std::fs::symlink_metadata(&source)
        .map_err(|e| format!("cannot inspect source LE3 executable: {e}"))?;
    if source_metadata.file_type().is_symlink() || !source_metadata.is_file() {
        return Err("source LE3 executable must be a regular file".into());
    }
    match std::fs::symlink_metadata(&destination) {
        Ok(_) => return Err("LMP executable destination already exists".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot inspect LMP executable destination: {error}")),
    }
    std::fs::rename(&source, &destination)
        .map_err(|e| format!("cannot rename LE3 executable for Project Milan: {e}"))?;
    ensure_staging_directory(staging_root, "Engine/Shaders")?;
    Ok(())
}

/// Install Project Milan's custom-DLC component and apply each scheduled
/// ModInstaller output patch immediately after its file is written. The actual
/// archive-derived output set is compared with the set used during slash
/// scheduling; a mismatch aborts the enclosing directory transaction.
pub fn install_project_milan_mod_with_slash_callback<C: crate::installer::MilanPackageCodec>(
    archive_path: &Path,
    expected_archive_sha256: &str,
    schedule: &crate::install_plan::SlashExecutionSchedule,
    codec: &C,
    slash_payload_root: &Path,
    staging_root: &Path,
) -> Result<crate::archive::ProjectMilanInstallResult, String> {
    let patches: std::collections::HashMap<String, crate::install_plan::SlashPatchOperation> =
        schedule.mod_file_patches.iter().cloned()
            .map(|patch| (patch.filename.replace('\\', "/").to_ascii_lowercase(), patch))
            .collect();

    let mut applied_patches = std::collections::HashSet::new();
    let installed = crate::archive::install_imported_project_milan_mod(
        archive_path,
        expected_archive_sha256,
        staging_root,
        |relative_path, _installed_path| {
            let key = relative_path.replace('\\', "/").to_ascii_lowercase();
            if let Some(patch) = patches.get(&key) {
                execute_mod_installed_slash_patch(patch, codec, slash_payload_root, staging_root)?;
                applied_patches.insert(key);
            }
            Ok(())
        },
    )?;

    let missed: Vec<String> = patches.keys()
        .filter(|path| !applied_patches.contains(*path))
        .cloned().collect();
    if !missed.is_empty() {
        return Err(format!(
            "Project Milan ModInstaller did not invoke the slash callback for {} expected file(s); first: {}",
            missed.len(), missed[0]
        ));
    }

    let actual_outputs: std::collections::HashSet<String> = installed.mod_outputs.iter().cloned().collect();
    if actual_outputs != schedule.mod_output_paths {
        return Err("Project Milan archive outputs do not match the ModInstaller output set used to plan slash operations".into());
    }
    Ok(installed)
}

/// Finish the deferred slash work after Project Milan ModInstaller succeeds.
/// Post-install builds may replace ModInstaller-created outputs; deletions are
/// still size-checked and confined to the staging tree.
pub fn execute_post_install_slash_stages(
    schedule: &crate::install_plan::SlashExecutionSchedule,
    slash_payload_root: &Path,
    resolved_copies: &crate::copy_manifest::ResolvedCopyPlan,
    staging_root: &Path,
) -> Result<(), String> {
    let builds: Vec<crate::slash::SlashBuild> = schedule.post_install_builds.iter().map(|build| {
        crate::slash::SlashBuild {
            filename: build.filename.clone(),
            sources: build.sources.iter().map(|source| crate::slash::SlashBuildSource {
                filename: source.filename.clone(),
                payload: source.is_payload,
                size: source.size,
            }).collect(),
            segments: build.segments.iter().map(|segment| crate::slash::SlashBuildSegment {
                source_index: segment.source_index,
                offset: segment.offset,
                length: segment.length,
            }).collect(),
            destination_size: build.destination_size,
            destination_sha256: build.destination_sha256.clone(),
        }
    }).collect();
    if !builds.is_empty() {
        let vanilla_sources = resolved_slash_vanilla_sources(resolved_copies);
        crate::slash::execute_scheduled_raw_builds_with_sources(
            &builds, slash_payload_root, &schedule.mod_output_paths,
            &vanilla_sources, staging_root,
        )?;
    }
    let deletions: Vec<crate::slash::SlashDeletion> = schedule.post_install_deletions.iter().map(|deletion| {
        crate::slash::SlashDeletion {
            filename: deletion.filename.clone(),
            expected_size: deletion.expected_size,
        }
    }).collect();
    crate::slash::apply_slash_deletions(&deletions, staging_root)?;
    Ok(())
}

/// Inspect the actual LMP archive first, then partition manifest-declared slash
/// operations using its archive-derived ModOutputs and the resolved vanilla
/// file inventory. Pass the returned schedule to the transactional executor;
/// the ModInstaller stage will verify that the archive still produces the same
/// output set before the transaction can be published.
pub fn prepare_project_milan_install_schedule(
    archive_path: &Path,
    slash_operations: &[crate::install_plan::SlashOperation],
    vanilla_file_paths: &std::collections::HashSet<String>,
) -> Result<(crate::mod_installer::ModInstallPlan, crate::install_plan::SlashExecutionSchedule), String> {
    let mod_plan = crate::archive::inspect_project_milan_mod_archive(archive_path)?;
    let schedule = crate::install_plan::schedule_slash_operations(
        slash_operations,
        vanilla_file_paths,
        &mod_plan.mod_outputs,
    )?;
    Ok((mod_plan, schedule))
}

/// Preferred preflight entry point: derive ModOutputs from the actual
/// archive, then validate slash operations against the already-resolved
/// CopyManifest sources and MilanDelta modifications.
pub fn prepare_project_milan_install_schedule_for_plan(
    archive_path: &Path,
    plan: &MilanInstallPlan,
    resolved_copies: &crate::copy_manifest::ResolvedCopyPlan,
) -> Result<(crate::mod_installer::ModInstallPlan, crate::install_plan::SlashExecutionSchedule), String> {
    let mod_plan = crate::archive::inspect_project_milan_mod_archive(archive_path)?;
    let schedule = crate::install_plan::schedule_slash_operations_for_install(
        plan, resolved_copies, &mod_plan.mod_outputs,
    )?;
    Ok((mod_plan, schedule))
}

/// Convenience variant that derives the vanilla-file inventory directly
/// from the loaded MD5T database.
pub fn prepare_project_milan_install_schedule_from_database(
    archive_path: &Path,
    slash_operations: &[crate::install_plan::SlashOperation],
    database: &crate::source::VanillaDatabase,
) -> Result<(crate::mod_installer::ModInstallPlan, crate::install_plan::SlashExecutionSchedule), String> {
    let vanilla_paths = database.normalized_paths();
    prepare_project_milan_install_schedule(archive_path, slash_operations, &vanilla_paths)
}

/// Inputs required to execute the supported Project Milan file and mod stages.
pub struct MilanInstallExecutionContext<'a, C> {
    pub plan: &'a MilanInstallPlan,
    pub schedule: &'a crate::install_plan::SlashExecutionSchedule,
    pub resolved_copies: &'a crate::copy_manifest::ResolvedCopyPlan,
    pub codec: &'a C,
    pub game_root: &'a Path,
    pub backup_root: Option<&'a Path>,
    pub database: &'a crate::source::VanillaDatabase,
    pub manifest_root: &'a Path,
    pub slash_payload_root: &'a Path,
    pub lmp_archive_path: &'a Path,
    pub lmp_archive_sha256: &'a str,
    pub extra_unchecked: &'a [&'a str],
    pub mem_marker: &'a [u8],
    pub allowed_extra_files: &'a [String],
    pub capabilities: ExecutionCapabilities,
}

/// Runs the exact pinned Legendary Explorer TOCCreator for an unpublished LMP target.
pub trait MilanAutoTocRunner {
    fn run_milan_autotoc(&self, target_root: &Path) -> Result<(), String>;
}

impl MilanAutoTocRunner for crate::lec_bridge::WineLecPackageCodec {
    fn run_milan_autotoc(&self, target_root: &Path) -> Result<(), String> {
        crate::lec_bridge::WineLecPackageCodec::run_milan_autotoc(self, target_root)
    }
}

fn ensure_target_separate_from_sources(
    target: &Path,
    game_root: &Path,
    backup_root: Option<&Path>,
) -> Result<(), String> {
    let target_name = target.file_name()
        .ok_or("installation target must have a final directory name")?;
    let target_parent = target.parent().filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .canonicalize()
        .map_err(|e| format!("cannot resolve installation target parent: {e}"))?;
    let target = target_parent.join(target_name);

    let mut protected_roots = vec![("LE3 source", game_root.canonicalize()
        .map_err(|e| format!("cannot resolve LE3 source root: {e}"))?)];
    if let Some(backup) = backup_root {
        protected_roots.push(("LE3 backup", backup.canonicalize()
            .map_err(|e| format!("cannot resolve LE3 backup root: {e}"))?));
    }

    for (label, protected) in protected_roots {
        if target.starts_with(&protected) || protected.starts_with(&target) {
            return Err(format!(
                "installation target {} overlaps the protected {label} directory {}; choose a separate destination",
                target.display(), protected.display()
            ));
        }
    }
    Ok(())
}

fn require_real_directory(root: &Path, relative: &str) -> Result<(), String> {
    let relative = crate::validate_relative_path(relative)
        .map_err(|e| format!("unsafe LMP target directory {relative}: {e}"))?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        current.push(component.as_os_str());
        let metadata = std::fs::symlink_metadata(&current)
            .map_err(|e| format!("required LMP target directory {} is missing: {e}", current.display()))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(format!("required LMP target directory is not a real directory: {}", current.display()));
        }
    }
    Ok(())
}

fn require_real_file(root: &Path, relative: &str) -> Result<(), String> {
    let relative = crate::validate_relative_path(relative)
        .map_err(|e| format!("unsafe LMP target file {relative}: {e}"))?;
    let mut current = root.to_path_buf();
    let components: Vec<_> = relative.components().collect();
    for (index, component) in components.iter().enumerate() {
        current.push(component.as_os_str());
        let metadata = std::fs::symlink_metadata(&current)
            .map_err(|e| format!("required LMP target file {} is missing: {e}", current.display()))?;
        if metadata.file_type().is_symlink()
            || (index + 1 < components.len() && !metadata.is_dir())
            || (index + 1 == components.len() && !metadata.is_file())
        {
            return Err(format!("required LMP target path is not a regular file beneath real directories: {}", current.display()));
        }
    }
    Ok(())
}

/// Structural validation after LEC AutoTOC and before Bink bypass/final-state verification.
/// This is deliberately read-only; it does not register the target or alter the original LE3 install.
pub fn validate_project_milan_target(staging_root: &Path) -> Result<(), String> {
    let metadata = std::fs::symlink_metadata(staging_root)
        .map_err(|e| format!("cannot inspect staged LMP target: {e}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("staged LMP target must be a real directory".into());
    }

    // Match ME3Tweaks GameTarget.ValidateTarget(MEGame.LMP) at the pinned
    // compatibility reference: the multiplayer executable and the Milan
    // common package are the required LMP identity files.
    require_real_directory(staging_root, "Binaries/Win64")?;
    require_real_directory(staging_root, "BioGame/CookedPCConsole")?;
    require_real_directory(staging_root, "BioGame/DLC/DLC_MOD_ProjectMilan/CookedPCConsole")?;
    require_real_directory(staging_root, "Engine/Shaders")?;
    require_real_file(staging_root, "Binaries/Win64/MassEffectMultiplayer.exe")?;
    require_real_file(staging_root, "BioGame/PCConsoleTOC.bin")?;
    require_real_file(
        staging_root,
        "BioGame/DLC/DLC_MOD_ProjectMilan/CookedPCConsole/BIOP_MP_Common.pcc",
    )?;

    let backup_marker = staging_root.join("cmm_vanilla");
    match std::fs::symlink_metadata(&backup_marker) {
        Ok(_) => return Err("staged LMP target contains the cmm_vanilla backup-protection marker".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot inspect LMP backup-protection marker: {error}")),
    }
    Ok(())
}

/// Run the supported fresh-install workflow as one directory transaction.
///
/// Linker patch merging runs before AutoTOC. The pinned LEC bridge then runs
/// the upstream TOCCreator against the staged LMP target. The next callback
/// performs target validation and the best-effort Bink bypass in upstream
/// order. The final callback writes the LMP vanilla database and restores
/// settings after final-state verification. Any error abandons staging.
pub fn execute_project_milan_install_transactionally<C, F, H>(
    target: impl AsRef<Path>,
    context: MilanInstallExecutionContext<'_, C>,
    merge_linker_patches: F,
    after_verification: H,
) -> Result<(InstallCommit, crate::archive::ProjectMilanInstallResult), String>
where
    C: crate::installer::MilanPackageCodec + MilanAutoTocRunner,
    F: FnOnce(&Path, &MilanInstallPlan) -> Result<Vec<String>, String>,
    H: FnOnce(&Path, &MilanInstallPlan) -> Result<Vec<String>, String>,
{
    context.plan.validate_capabilities(context.capabilities)?;
    ensure_target_separate_from_sources(target.as_ref(), context.game_root, context.backup_root)?;
    let transaction = InstallTransaction::begin(target)?;
    let staging_root = transaction.staging_root();
    execute_scheduled_base_file_stages(
        context.plan,
        context.schedule,
        context.resolved_copies,
        context.codec,
        context.game_root,
        context.backup_root,
        context.database,
        context.manifest_root,
        context.slash_payload_root,
        staging_root,
        context.extra_unchecked,
        context.mem_marker,
    )?;
    prepare_project_milan_target(staging_root)?;
    let mod_result = install_project_milan_mod_with_slash_callback(
        context.lmp_archive_path,
        context.lmp_archive_sha256,
        context.schedule,
        context.codec,
        context.slash_payload_root,
        staging_root,
    )?;
    if mod_result.installed_file_count == 0 || mod_result.mod_outputs.is_empty() {
        return Err("Project Milan ModInstaller produced no declared LMP output files".into());
    }
    execute_post_install_slash_stages(
        context.schedule,
        context.slash_payload_root,
        context.resolved_copies,
        staging_root,
    )?;

    // Match ME3Tweaks LinkerPatchMerge.NeedsMerged: run only when DLC
    // manifests or a pre-existing merged output directory require it.
    let linker_merge_needed = crate::linker_patches::needs_merge(staging_root)?;
    if linker_merge_needed && !context.capabilities.linker_patch_merge {
        return Err("the LMP package requires linker-patch merging, but this build has no merge executor".into());
    }
    let linker_files = if linker_merge_needed {
        merge_linker_patches(staging_root, context.plan)?
    } else {
        Vec::new()
    };
    crate::final_validation::verify_declared_extra_files(staging_root, &linker_files)?;
    context.codec.run_milan_autotoc(staging_root)?;
    validate_project_milan_target(staging_root)?;
    // The Bink proxy is installed before final-state verification, matching
    // ME3Tweaks. Its two files are excluded from the manifest-declared state.
    let bink_files = crate::native_mods::install_bink_asi_loader(staging_root)?;
    crate::final_validation::verify_declared_extra_files(staging_root, &bink_files)?;

    let mut required_extra_files = linker_files.clone();
    required_extra_files.extend(bink_files.clone());
    let mut allowed_extra_files = context.allowed_extra_files.to_vec();
    allowed_extra_files.extend(linker_files);
    allowed_extra_files.extend(bink_files);
    crate::final_validation::verify_final_state(
        staging_root,
        &context.plan.final_files,
        &allowed_extra_files,
    )?;

    // ASIManager installs the Wine VC runtime and required MilanHost ASI after
    // the base-game final-state check. This keeps runtime DLLs out of the
    // vanilla database comparison while still making them required commit files.
    // Match MilanBaseInstaller.WriteVanillaDatabase: VDB2 is generated from
    // the slash manifest final-file list only after the base state verifies.
    if let Some(target_database_file) =
        crate::target_database::write_target_database(staging_root, &context.plan.final_files)?
    {
        crate::final_validation::verify_declared_extra_files(staging_root, &[target_database_file.clone()])?;
        required_extra_files.push(target_database_file.clone());
        allowed_extra_files.push(target_database_file);
    }

    // Preserve any existing managed-target settings only after the VDB2 write.
    let post_verification_files = after_verification(staging_root, context.plan)?;
    crate::final_validation::verify_declared_extra_files(staging_root, &post_verification_files)?;
    required_extra_files.extend(post_verification_files.clone());
    allowed_extra_files.extend(post_verification_files);

    // ASIManager's Wine support is applied after the base-game final state and
    // VDB2 database are complete. The runtime files are allowed commit extras.
    let milan_host_files =
        crate::native_mods::install_milan_host_asi_and_vc145(staging_root)?;
    crate::final_validation::verify_declared_extra_files(staging_root, &milan_host_files)?;
    required_extra_files.extend(milan_host_files.clone());
    allowed_extra_files.extend(milan_host_files);
    crate::final_validation::verify_declared_extra_files(staging_root, &required_extra_files)?;
    let commit = transaction.commit_verified_final_state(
        &context.plan.final_files,
        &allowed_extra_files,
        &required_extra_files,
    )?;
    Ok((commit, mod_result))
}

/// Execute a fully prepared Milan plan inside one directory transaction.
///
/// Capability validation happens before a staging directory is created.
/// The stage callback must write every operation's output beneath the supplied
/// staging root and must not modify the source game, backup, or final target.
/// Returning an error abandons staging and leaves any existing installation
/// untouched. Publication is permitted only after the manifest-declared final-file list
/// passes size, SHA-256, and optional MD5 verification.
pub(crate) fn execute_install_transactionally<F>(
    target: impl AsRef<Path>,
    plan: &MilanInstallPlan,
    capabilities: ExecutionCapabilities,
    stage: F,
) -> Result<InstallCommit, String>
where
    F: FnOnce(&Path, &MilanInstallPlan) -> Result<(), String>,
{
    plan.validate_capabilities(capabilities)?;
    let transaction = InstallTransaction::begin(target)?;
    stage(transaction.staging_root(), plan)?;
    transaction.commit_verified(&plan.final_files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{install_plan::FinalFileExpectation, installer::ManifestPreflight};
    use sha2::{Digest, Sha256};
    use std::{
        fs,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn temp_root() -> PathBuf {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir().join(format!(
            "ferrum-install-pipeline-{}-{nonce}",
            std::process::id()
        ))
    }

    #[test]
    fn rejects_target_inside_or_around_the_game_source() {
        let root = temp_root();
        let game = root.join("Game");
        fs::create_dir_all(game.join("LMP")).unwrap();
        assert!(ensure_target_separate_from_sources(&game.join("LMP"), &game, None).is_err());
        assert!(ensure_target_separate_from_sources(&root, &game, None).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_target_overlapping_the_vanilla_backup() {
        let root = temp_root();
        let game = root.join("Game");
        let backup = root.join("Backup");
        fs::create_dir_all(&game).unwrap();
        fs::create_dir_all(backup.join("LMP")).unwrap();
        assert!(ensure_target_separate_from_sources(&backup.join("LMP"), &game, Some(&backup)).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    fn plan(bytes: &[u8]) -> MilanInstallPlan {
        MilanInstallPlan {
            preflight: ManifestPreflight {
                delta_version: 0.2,
                delta_count: 0,
                slash_version: 0.3,
                slash_build_count: 0,
                slash_patch_count: 0,
                slash_deletion_count: 0,
                final_file_count: 1,
                verified_delta_files: 0,
                verified_slash_payloads: 0,
                verified_slash_deltas: 0,
            },
            delta_operations: Vec::new(),
            slash_operations: Vec::new(),
            final_files: vec![FinalFileExpectation {
                filename: "BioGame/marker.bin".into(),
                size: bytes.len() as u64,
                sha256: format!("{:x}", Sha256::digest(bytes)),
                md5: None,
            }],
        }
    }

    fn complete_capabilities() -> ExecutionCapabilities {
        ExecutionCapabilities {
            package_codec: true,
            tlk_xml_v1_codec: true,
            lmp_licensee_conversion: true,
            project_milan_mod_installer: true,
            linker_patch_merge: true,
            autotoc: true,
            lmp_native_support: true,
        }
    }

    struct NoopCodec;
    impl crate::installer::MilanPackageCodec for NoopCodec {
        fn decompress_package(&self, _path: &str, bytes: &[u8]) -> Result<Vec<u8>, String> { Ok(bytes.to_vec()) }
        fn serialize_package(&self, _path: &str, bytes: &[u8], _compress: bool) -> Result<Vec<u8>, String> { Ok(bytes.to_vec()) }
    }

    #[test]
    fn validates_lmp_layout_against_upstream_required_files() {
        let root = temp_root();
        fs::create_dir_all(root.join("Binaries/Win64")).unwrap();
        fs::create_dir_all(root.join("BioGame/CookedPCConsole")).unwrap();
        fs::create_dir_all(root.join("BioGame/DLC/DLC_MOD_ProjectMilan/CookedPCConsole")).unwrap();
        fs::create_dir_all(root.join("Engine/Shaders")).unwrap();
        fs::write(root.join("Binaries/Win64/MassEffectMultiplayer.exe"), b"exe").unwrap();
        fs::write(root.join("BioGame/PCConsoleTOC.bin"), b"toc").unwrap();
        fs::write(root.join("BioGame/DLC/DLC_MOD_ProjectMilan/CookedPCConsole/BIOP_MP_Common.pcc"), b"pcc").unwrap();
        validate_project_milan_target(&root).unwrap();
        fs::write(root.join("cmm_vanilla"), b"backup marker").unwrap();
        assert!(validate_project_milan_target(&root).unwrap_err().contains("cmm_vanilla"));
        fs::remove_file(root.join("cmm_vanilla")).unwrap();
        fs::remove_file(root.join("BioGame/DLC/DLC_MOD_ProjectMilan/CookedPCConsole/BIOP_MP_Common.pcc")).unwrap();
        assert!(validate_project_milan_target(&root).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn prepares_milan_target_before_modinstaller() {
        let root = temp_root();
        fs::create_dir_all(root.join("Binaries/Win64")).unwrap();
        fs::write(root.join("Binaries/Win64/MassEffect3.exe"), b"LE3 executable").unwrap();
        prepare_project_milan_target(&root).unwrap();
        assert!(!root.join("Binaries/Win64/MassEffect3.exe").exists());
        assert_eq!(
            fs::read(root.join("Binaries/Win64/MassEffectMultiplayer.exe")).unwrap(),
            b"LE3 executable"
        );
        assert!(root.join("Engine/Shaders").is_dir());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn target_preparation_rejects_symlinked_binary_directory() {
        use std::os::unix::fs::symlink;
        let root = temp_root();
        let outside = root.with_extension("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, root.join("Binaries")).unwrap();
        assert!(prepare_project_milan_target(&root).is_err());
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[test]
    fn delta_stage_runs_licensee_conversion_after_delta_phase() {
        let parent = temp_root();
        let game = parent.join("LE3");
        let staging = parent.join("staging");
        let manifests = parent.join("MilanDelta");
        fs::create_dir_all(&game).unwrap();
        fs::create_dir_all(staging.join("BioGame/CookedPCConsole")).unwrap();
        fs::create_dir_all(&manifests).unwrap();
        let mut package = vec![0u8; 64];
        package[6] = 205;
        fs::write(staging.join("BioGame/CookedPCConsole/Vanilla.pcc"), package).unwrap();

        let mut install_plan = plan(b"unused");
        install_plan.final_files.clear();
        let database = crate::source::VanillaDatabase::default();
        execute_delta_and_licensee_stage(
            &install_plan, &NoopCodec, &game, None, &database,
            &manifests, &staging, &[], b"",
        ).unwrap();

        let converted = fs::read(staging.join("BioGame/CookedPCConsole/Vanilla.pcc")).unwrap();
        assert_eq!(converted[6], 206);
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn stages_and_publishes_only_after_manifest_outputs_verify() {
        let parent = temp_root();
        fs::create_dir_all(&parent).unwrap();
        let target = parent.join("LMP");
        let expected = b"complete";
        let result = execute_install_transactionally(
            &target,
            &plan(expected),
            complete_capabilities(),
            |staging, _| {
                fs::create_dir_all(staging.join("BioGame")).map_err(|e| e.to_string())?;
                fs::write(staging.join("BioGame/marker.bin"), expected)
                    .map_err(|e| e.to_string())
            },
        ).unwrap();
        assert_eq!(result.target, target);
        assert_eq!(fs::read(target.join("BioGame/marker.bin")).unwrap(), expected);
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn staging_failure_preserves_existing_install() {
        let parent = temp_root();
        fs::create_dir_all(parent.join("LMP")).unwrap();
        fs::write(parent.join("LMP/old.marker"), b"old").unwrap();
        let result = execute_install_transactionally(
            parent.join("LMP"),
            &plan(b"new"),
            complete_capabilities(),
            |_staging, _| Err("executor failed".into()),
        );
        assert!(result.is_err());
        assert_eq!(fs::read(parent.join("LMP/old.marker")).unwrap(), b"old");
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 1);
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn missing_capability_fails_before_staging_or_target_changes() {
        let parent = temp_root();
        fs::create_dir_all(parent.join("LMP")).unwrap();
        fs::write(parent.join("LMP/old.marker"), b"old").unwrap();
        let mut capabilities = complete_capabilities();
        capabilities.project_milan_mod_installer = false;
        let result = execute_install_transactionally(
            parent.join("LMP"),
            &plan(b"new"),
            capabilities,
            |_staging, _| panic!("staging must not begin without required capabilities"),
        );
        assert!(result.unwrap_err().contains("Project Milan mod installer"));
        assert_eq!(fs::read(parent.join("LMP/old.marker")).unwrap(), b"old");
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 1);
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn final_verification_failure_does_not_publish() {
        let parent = temp_root();
        fs::create_dir_all(parent.join("LMP")).unwrap();
        fs::write(parent.join("LMP/old.marker"), b"old").unwrap();
        let result = execute_install_transactionally(
            parent.join("LMP"),
            &plan(b"expected"),
            complete_capabilities(),
            |staging, _| {
                fs::create_dir_all(staging.join("BioGame")).map_err(|e| e.to_string())?;
                fs::write(staging.join("BioGame/marker.bin"), b"tampered")
                    .map_err(|e| e.to_string())
            },
        );
        assert!(result.is_err());
        assert_eq!(fs::read(parent.join("LMP/old.marker")).unwrap(), b"old");
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 1);
        fs::remove_dir_all(parent).unwrap();
    }
}
