//! Read-only preflight for a fresh Project Milan/LMP installation.
//!
//! This composes the already-ported upstream manifest, MD5T source resolver,
//! CopyManifest planner, ModInstaller archive inspection and slash scheduler.
//! It deliberately does not create or modify the selected install target.

use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

static PREFLIGHT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize)]
pub struct LmpInstallPreflight {
    /// Result of validation only; this is not a completed installation.
    pub status: String,
    /// True when the transactional execute RPC is exposed; runtime and package checks still run again at execution time.
    pub execution_available: bool,
    pub game_root: String,
    pub target_root: String,
    pub archive_path: String,
    pub archive_sha256: String,
    pub mod_name: String,
    pub mod_version: Option<String>,
    pub launcher_mod_name: String,
    pub launcher_mod_version: Option<String>,
    pub launcher_mod_file_count: usize,
    pub copied_file_count: usize,
    pub retained_source_file_count: usize,
    pub delta_file_count: usize,
    pub slash_build_count: usize,
    pub slash_patch_count: usize,
    pub slash_deletion_count: usize,
    pub final_file_count: usize,
    pub mod_output_count: usize,
    pub unavailable_languages: Vec<String>,
    pub missing_optional_localizations: Vec<String>,
    pub skipped_drm_files: Vec<String>,
    pub explanation: String,
}

fn reject_symlink_components(path: &Path, label: &str) -> Result<(), String> {
    // Bazzite commonly exposes HOME through /home -> /var/home. Accept
    // symlinked ancestors, but never accept the selected game/backup/target
    // parent itself as a symlink. The caller canonicalizes the accepted root,
    // and file operations validate descendants beneath that canonical path.
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("cannot inspect selected {label} {}: {error}", path.display()))?;
    if metadata.file_type().is_symlink() {
        return Err(format!("selected {label} must not itself be a symbolic link: {}", path.display()));
    }
    if !metadata.is_dir() {
        return Err(format!("selected {label} is not a directory: {}", path.display()));
    }
    Ok(())
}

fn canonical_real_directory(path: &Path, label: &str) -> Result<PathBuf, String> {
    reject_symlink_components(path, label)?;
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("cannot inspect {label} {}: {error}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(format!("{label} must be a real directory, not a symlink"));
    }
    path.canonicalize()
        .map_err(|error| format!("cannot resolve {label} {}: {error}", path.display()))
}

/// Accept the Steam Legendary Edition library root shown by Steam as well as
/// the actual ME3 game root used by the upstream Milan CopyManifest. On Steam
/// the executable/content tree is nested under Game/ME3; treating the library
/// root as the ME3 root makes valid files such as Content/Foundry/... appear
/// missing during full-package preflight.
fn canonical_le3_game_root(path: &Path) -> Result<PathBuf, String> {
    let selected = canonical_real_directory(path, "LE3 source root")?;
    let candidates = [
        selected.clone(),
        selected.join("Game").join("ME3"),
        selected.join("ME3"),
    ];
    for candidate in candidates {
        let metadata = match fs::symlink_metadata(&candidate) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("cannot inspect possible ME3 game root {}: {error}", candidate.display())),
        };
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            continue;
        }
        let binaries = candidate.join("Binaries");
        let biogame = candidate.join("BioGame");
        let binaries_ok = fs::symlink_metadata(&binaries).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
        let biogame_ok = fs::symlink_metadata(&biogame).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
        if binaries_ok && biogame_ok {
            return candidate.canonicalize()
                .map_err(|error| format!("cannot resolve ME3 game root {}: {error}", candidate.display()));
        }
    }
    Err(format!(
        "selected directory {} is not a supported Legendary Edition source root: expected Binaries/ and BioGame/ directly inside it, or under Game/ME3/",
        selected.display()
    ))
}

fn validate_target(target: &Path, game_root: &Path, backup_root: Option<&Path>) -> Result<PathBuf, String> {
    let name = target.file_name()
        .ok_or("LMP installation target must have a final directory name")?;
    let parent = target.parent().filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent = canonical_real_directory(parent, "installation target parent")?;
    let target = parent.join(name);

    for (label, protected) in std::iter::once(("LE3 source", game_root))
        .chain(backup_root.map(|backup| ("LE3 backup", backup)))
    {
        let protected = protected.canonicalize()
            .map_err(|error| format!("cannot resolve protected {label}: {error}"))?;
        if target.starts_with(&protected) || protected.starts_with(&target) {
            return Err(format!(
                "LMP target {} overlaps the protected {label} directory {}",
                target.display(), protected.display()
            ));
        }
    }

    match fs::symlink_metadata(&target) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err("existing LMP target must be a real directory".into());
        }
        Ok(_) => {
            let mut entries = fs::read_dir(&target)
                .map_err(|error| format!("cannot inspect existing LMP target: {error}"))?;
            if entries.next().is_some() {
                return Err("fresh LMP installation target must be empty; existing non-empty directories are not overwritten".into());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot inspect LMP target: {error}")),
    }
    Ok(target)
}

fn sha256_file(path: &Path) -> Result<String, String> {
    // Do not follow a symlink if the selected archive is replaced between
    // archive inspection and hashing. Compare the opened file with the path
    // metadata on Unix so a path swap cannot silently redirect the read.
    let path_metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("cannot inspect LMP archive before SHA-256: {error}"))?;
    if path_metadata.file_type().is_symlink() || !path_metadata.is_file() {
        return Err("LMP archive must remain a regular file and cannot be a symbolic link".into());
    }
    let mut file = File::open(path)
        .map_err(|error| format!("cannot open LMP archive for SHA-256: {error}"))?;
    let opened_metadata = file.metadata()
        .map_err(|error| format!("cannot inspect opened LMP archive: {error}"))?;
    if !opened_metadata.is_file() {
        return Err("opened LMP archive is not a regular file".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if path_metadata.dev() != opened_metadata.dev() || path_metadata.ino() != opened_metadata.ino() {
            return Err("LMP archive path changed while it was being opened; run preflight again".into());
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

/// Re-hash the source archive after preflight so a package changed while its
/// manifests and payloads were being inspected cannot receive a valid result.
fn verify_archive_unchanged(path: &Path, expected_sha256: &str) -> Result<(), String> {
    let actual_sha256 = sha256_file(path)?;
    if actual_sha256 != expected_sha256 {
        return Err(format!(
            "LMP archive changed during preflight (expected SHA-256 {expected_sha256}, found {actual_sha256}); run preflight again"
        ));
    }
    Ok(())
}

/// Inspect all inputs and resolve the complete vanilla source inventory before
/// allowing a later install action to create a transaction or write game files.
pub fn preflight_project_milan_install(
    archive_path: &Path,
    game_root: &Path,
    backup_root: Option<&Path>,
    target_root: &Path,
) -> Result<LmpInstallPreflight, String> {
    let game_root = canonical_le3_game_root(game_root)?;
    let backup_root = backup_root
        .map(|path| canonical_real_directory(path, "LE3 backup root"))
        .transpose()?;
    let target_root = validate_target(&target_root, &game_root, backup_root.as_deref())?;

    let archive_inspection = crate::archive::inspect(archive_path)?;
    let archive_path = PathBuf::from(&archive_inspection.source_path);
    let archive_sha256 = sha256_file(&archive_path)?;

    let mod_plan = crate::archive::inspect_project_milan_mod_archive(&archive_path)?;
    if mod_plan.files.is_empty() || mod_plan.mod_outputs.is_empty() {
        return Err("selected archive contains no supported Project Milan ModInstaller outputs".into());
    }
    let launcher_mod_plan = crate::archive::inspect_project_milan_launcher_mod_archive(&archive_path)?;
    if launcher_mod_plan.files.is_empty() {
        return Err("combined LMP archive contains no supported Project Milan Launcher Content files".into());
    }

    let launcher_root = target_root.parent()
        .ok_or("selected LMP target has no sibling Legendary Edition Launcher directory")?
        .join("Launcher");
    crate::native_mods::validate_milan_launcher_target(&launcher_root)?;

    let workspace = std::env::temp_dir().join(format!(
        "ferrum-lmp-preflight-{}-{}",
        std::process::id(),
        PREFLIGHT_ID.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&workspace)
        .map_err(|error| format!("cannot create temporary LMP preflight workspace: {error}"))?;

    let result = (|| -> Result<LmpInstallPreflight, String> {
        let assets = crate::archive::extract_milan_delta_assets(
            &archive_path,
            &workspace.join("MilanDelta"),
        )?;
        let plan = crate::install_plan::load_milan_install_plan(&assets.root)?;
        let database = crate::source::load_pinned_le3_database()?;

        let delta_filenames = plan.delta_operations.iter()
            .map(|operation| operation.filename.clone())
            .collect::<Vec<_>>();
        let mod_outputs = mod_plan.mod_outputs.iter().cloned().collect::<Vec<_>>();
        let options = crate::copy_manifest::CopyPlanOptions {
            localizations: vec!["INT".into()],
            mod_outputs,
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
                "{} required LE3 source file(s) are missing or cannot be verified. First missing files: {}",
                copy_plan.missing_required.len(), preview
            ));
        }

        let resolved = crate::copy_manifest::resolve_copy_sources(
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
            &resolved,
        )?;

        Ok(LmpInstallPreflight {
            status: "preflight_passed".into(),
            execution_available: true,
            game_root: game_root.display().to_string(),
            target_root: target_root.display().to_string(),
            archive_path: archive_path.display().to_string(),
            archive_sha256: archive_sha256.clone(),
            mod_name: mod_plan.mod_name,
            mod_version: mod_plan.mod_version,
            launcher_mod_name: launcher_mod_plan.mod_name,
            launcher_mod_version: launcher_mod_plan.mod_version,
            launcher_mod_file_count: launcher_mod_plan.files.len(),
            copied_file_count: resolved.copies.len(),
            retained_source_file_count: resolved.left_in_source.len(),
            delta_file_count: plan.delta_operations.len(),
            slash_build_count: schedule.inline_builds.len() + schedule.post_install_builds.len(),
            slash_patch_count: schedule.base_file_patches.len() + schedule.mod_file_patches.len(),
            slash_deletion_count: schedule.post_install_deletions.len(),
            final_file_count: plan.final_files.len(),
            mod_output_count: schedule.mod_output_paths.len(),
            unavailable_languages: resolved.unavailable_languages,
            missing_optional_localizations: copy_plan.missing_optional_localizations,
            skipped_drm_files: copy_plan.skipped_drm_files,
            explanation: "All required inputs, upstream manifests, vanilla source files, the LMP ModInstaller outputs, the companion LELAUNCHER ModDesc outputs, the six required launcher files and slash dependencies passed read-only preflight. Install LMP will deploy the LMP game and launcher mod to separate targets, then install MilanHost and Milan Launcher native support. No game files were changed.".into(),
        })
    })();

    // The archive is read repeatedly by inspection, manifest extraction and
    // ModInstaller planning. Confirm the exact bytes are still the ones whose
    // digest is returned to the caller before approving this preflight result.
    let result = match verify_archive_unchanged(&archive_path, &archive_sha256) {
        Ok(()) => result,
        Err(integrity_error) => Err(match result {
            Ok(_) => integrity_error,
            Err(preflight_error) => format!("{integrity_error}; earlier preflight error: {preflight_error}"),
        }),
    };

    let _ = fs::remove_dir_all(&workspace);
    result
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_root(label: &str) -> PathBuf {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir().join(format!(
            "ferrum-lmp-preflight-{label}-{}-{nonce}",
            std::process::id()
        ))
    }

    #[test]
    fn detects_archive_mutation_after_preflight_hashing() {
        let root = temp_root("archive-mutation");
        fs::create_dir_all(&root).unwrap();
        let archive = root.join("lmp.7z");
        fs::write(&archive, b"original package bytes").unwrap();
        let expected = sha256_file(&archive).unwrap();

        fs::write(&archive, b"replacement package bytes").unwrap();

        let error = verify_archive_unchanged(&archive, &expected).unwrap_err();
        assert!(error.contains("changed during preflight"));
        assert!(error.contains("run preflight again"));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn refuses_to_hash_a_symlinked_lmp_archive() {
        use std::os::unix::fs::symlink;
        let root = temp_root("archive-symlink");
        fs::create_dir_all(&root).unwrap();
        let original = root.join("original.7z");
        let link = root.join("selected.7z");
        fs::write(&original, b"archive bytes").unwrap();
        symlink(&original, &link).unwrap();

        let error = sha256_file(&link).unwrap_err();
        assert!(error.contains("regular file"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn refuses_to_hash_a_directory_as_an_lmp_archive() {
        let root = temp_root("archive-directory");
        fs::create_dir_all(&root).unwrap();
        let error = sha256_file(&root).unwrap_err();
        assert!(error.contains("regular file"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn resolves_steam_legendary_edition_library_root_to_game_me3() {
        let root = temp_root("steam-le3-root");
        let me3 = root.join("Game/ME3");
        fs::create_dir_all(me3.join("Binaries")).unwrap();
        fs::create_dir_all(me3.join("BioGame/DLC")).unwrap();

        let resolved = canonical_le3_game_root(&root).unwrap();
        assert_eq!(resolved, me3.canonicalize().unwrap());

        let direct = canonical_le3_game_root(&me3).unwrap();
        assert_eq!(direct, resolved);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_directory_without_a_legendary_edition_game_layout() {
        let root = temp_root("not-le3-root");
        fs::create_dir_all(&root).unwrap();
        let error = canonical_le3_game_root(&root).unwrap_err();
        assert!(error.contains("not a supported Legendary Edition source root"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_target_inside_original_game_directory() {
        let root = temp_root("overlap");
        fs::create_dir_all(&root).unwrap();
        let target = root.join("LMP");
        let error = validate_target(&target, &root, None).unwrap_err();
        assert!(error.contains("overlaps the protected LE3 source"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_non_empty_existing_target() {
        let root = temp_root("non-empty");
        let game = root.join("Game");
        let target = root.join("LMP");
        fs::create_dir_all(&game).unwrap();
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("user-data.txt"), b"preserve").unwrap();

        let error = validate_target(&target, &game, None).unwrap_err();
        assert!(error.contains("must be empty"));
        assert_eq!(fs::read(target.join("user-data.txt")).unwrap(), b"preserve");
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn accepts_symlinked_home_ancestor_but_rejects_a_symlinked_selected_root() {
        use std::os::unix::fs::symlink;
        let root = temp_root("home-alias");
        let real_home = root.join("var-home");
        let home_alias = root.join("home");
        let real_game = real_home.join("user/Game/ME3");
        fs::create_dir_all(&real_game).unwrap();
        symlink(&real_home, &home_alias).unwrap();

        let selected_through_alias = home_alias.join("user/Game/ME3");
        let canonical = canonical_real_directory(&selected_through_alias, "LE3 source root").unwrap();
        assert_eq!(canonical, real_game.canonicalize().unwrap());

        let selected_root_link = root.join("selected-game-link");
        symlink(&real_game, &selected_root_link).unwrap();
        assert!(canonical_real_directory(&selected_root_link, "LE3 source root")
            .unwrap_err().contains("must not itself be a symbolic link"));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_game_root_components() {
        use std::os::unix::fs::symlink;
        let root = temp_root("symlink");
        let real = root.join("real");
        let link = root.join("link");
        fs::create_dir_all(&real).unwrap();
        symlink(&real, &link).unwrap();

        let error = canonical_real_directory(&link, "LE3 source root").unwrap_err();
        assert!(error.contains("symbolic link"));
        fs::remove_dir_all(root).unwrap();
    }
}
