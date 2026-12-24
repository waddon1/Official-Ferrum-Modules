//! Conservative detection of Project Milan linker-patch merge requirements.
//!
//! This ports the discovery conditions from ME3TweaksCore-Next
//! LinkerPatchMerge.NeedsMerged: a pre-existing BioGame/LinkerPatches output
//! directory or at least one top-level *.m3lp manifest beneath an installed
//! DLC's LinkerPatches directory requires the merge stage.

use std::{fs, path::Path};

pub const LINKER_PATCH_DLC_FOLDERNAME: &str = "LinkerPatches";
pub const LINKER_PATCH_OUTPUT_FOLDERNAME: &str = "LinkerPatches";
pub const LINKER_PATCH_MANIFEST_EXTENSION: &str = ".m3lp";
pub const LINKER_PATCH_BUILD_RECORD_FILENAME: &str = "_m3linkerpatches.json";

pub fn needs_merge(staging_root: &Path) -> Result<bool, String> {
    let output = staging_root.join("BioGame").join(LINKER_PATCH_OUTPUT_FOLDERNAME);
    match fs::symlink_metadata(&output) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(format!("linker patch output directory is a symbolic link: {}", output.display()));
        }
        Ok(metadata) if metadata.is_dir() => return Ok(true),
        Ok(_) => return Err(format!("linker patch output path is not a directory: {}", output.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot inspect linker patch output directory: {error}")),
    }

    let dlc_root = staging_root.join("BioGame/DLC");
    let dlc_metadata = match fs::symlink_metadata(&dlc_root) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err("LMP DLC root is a symbolic link while checking linker patches".into());
        }
        Ok(metadata) if metadata.is_dir() => metadata,
        Ok(_) => return Err("LMP DLC root is not a directory while checking linker patches".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(format!("cannot inspect LMP DLC root: {error}")),
    };
    let _ = dlc_metadata;

    for dlc_entry in fs::read_dir(&dlc_root)
        .map_err(|e| format!("cannot enumerate LMP DLC root for linker patches: {e}"))?
    {
        let dlc_entry = dlc_entry.map_err(|e| format!("cannot inspect LMP DLC entry: {e}"))?;
        let dlc_path = dlc_entry.path();
        let dlc_metadata = fs::symlink_metadata(&dlc_path)
            .map_err(|e| format!("cannot inspect DLC path {}: {e}", dlc_path.display()))?;
        if dlc_metadata.file_type().is_symlink() {
            return Err(format!("LMP DLC tree contains a symbolic link: {}", dlc_path.display()));
        }
        if !dlc_metadata.is_dir()
            || !dlc_entry.file_name().to_string_lossy().to_ascii_lowercase().starts_with("dlc_")
        {
            continue;
        }

        let manifest_dir = dlc_path.join(LINKER_PATCH_DLC_FOLDERNAME);
        match fs::symlink_metadata(&manifest_dir) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(format!("linker patch manifest directory is a symbolic link: {}", manifest_dir.display()));
            }
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Err(format!("linker patch manifest path is not a directory: {}", manifest_dir.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("cannot inspect linker patch manifest directory: {error}")),
        }

        for entry in fs::read_dir(&manifest_dir)
            .map_err(|e| format!("cannot enumerate linker patch manifests in {}: {e}", manifest_dir.display()))?
        {
            let entry = entry.map_err(|e| format!("cannot inspect linker patch manifest entry: {e}"))?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)
                .map_err(|e| format!("cannot inspect linker patch manifest {}: {e}", path.display()))?;
            if metadata.file_type().is_symlink() {
                return Err(format!("linker patch manifest tree contains a symbolic link: {}", path.display()));
            }
            if metadata.is_file()
                && path.extension().is_some_and(|extension| extension.to_string_lossy().eq_ignore_ascii_case(LINKER_PATCH_MANIFEST_EXTENSION.trim_start_matches('.')))
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_root() -> std::path::PathBuf {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir().join(format!("ferrum-linker-patches-{}-{nonce}", std::process::id()))
    }

    #[test]
    fn detects_top_level_m3lp_manifests_under_dlc() {
        let root = temp_root();
        let manifest_dir = root.join("BioGame/DLC/DLC_MOD_ProjectMilan/LinkerPatches");
        fs::create_dir_all(&manifest_dir).unwrap();
        assert!(!needs_merge(&root).unwrap());
        fs::write(manifest_dir.join("project.m3lp"), b"manifest").unwrap();
        assert!(needs_merge(&root).unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn detects_existing_merged_output_directory() {
        let root = temp_root();
        fs::create_dir_all(root.join("BioGame/LinkerPatches")).unwrap();
        assert!(needs_merge(&root).unwrap());
        fs::remove_dir_all(root).unwrap();
    }
}
