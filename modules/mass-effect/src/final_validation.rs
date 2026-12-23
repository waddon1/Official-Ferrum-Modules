//! Final-file verification for a staged Project Milan installation.
//!
//! The manifest-declared slash content's finalfiles list is the publication gate: every
 //! declared file must exist in staging and match its exact size, SHA-256 and,
 //! when supplied, MD5 before the install transaction may commit.
use crate::{install_plan::FinalFileExpectation, validate_relative_path};
use md5::Md5;
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs::{self, File},
    io::Read,
    path::Path,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedFinalFile {
    pub filename: String,
    pub size: u64,
    pub sha256: String,
    pub md5: Option<String>,
}

/// Verify every manifest-declared final file without following symlinks.
///
/// This intentionally verifies only files named by the manifest; it
/// does not reject additional files because Project Milan may install files
/// whose lifecycle is governed by its ModInstaller rather than slash.json.
pub fn verify_final_files(
    staging_root: &Path,
    expectations: &[FinalFileExpectation],
) -> Result<Vec<VerifiedFinalFile>, String> {
    let root_meta = fs::symlink_metadata(staging_root)
        .map_err(|e| format!("cannot inspect final-file staging root: {e}"))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err("final-file staging root must be a real directory".into());
    }

    let mut seen = HashSet::new();
    let mut verified = Vec::with_capacity(expectations.len());
    for expected in expectations {
        let relative = validate_relative_path(&expected.filename)
            .map_err(|e| format!("unsafe final-file path {}: {e}", expected.filename))?;
        if !seen.insert(expected.filename.to_ascii_lowercase()) {
            return Err(format!("duplicate final-file expectation: {}", expected.filename));
        }
        if expected.sha256.len() != 64
            || !expected.sha256.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(format!("malformed final-file SHA-256 for {}", expected.filename));
        }
        if expected.md5.as_ref().is_some_and(|hash| {
            hash.len() != 32 || !hash.bytes().all(|b| b.is_ascii_hexdigit())
        }) {
            return Err(format!("malformed final-file MD5 for {}", expected.filename));
        }

        let mut path = staging_root.to_path_buf();
        let components = relative.components().collect::<Vec<_>>();
        for (index, component) in components.iter().enumerate() {
            path.push(component.as_os_str());
            let metadata = fs::symlink_metadata(&path).map_err(|e| {
                format!("cannot inspect final file {}: {e}", expected.filename)
            })?;
            if metadata.file_type().is_symlink() {
                return Err(format!("final-file path traverses a symlink: {}", expected.filename));
            }
            if index + 1 < components.len() && !metadata.is_dir() {
                return Err(format!("final-file parent is not a directory: {}", expected.filename));
            }
            if index + 1 == components.len() && !metadata.is_file() {
                return Err(format!("final-file is not a regular file: {}", expected.filename));
            }
        }

        let metadata = fs::metadata(&path).map_err(|e| e.to_string())?;
        if metadata.len() != expected.size {
            return Err(format!(
                "final-file size mismatch for {}: expected {}, found {}",
                expected.filename, expected.size, metadata.len()
            ));
        }
        let mut file = File::open(&path)
            .map_err(|e| format!("cannot open final file {}: {e}", expected.filename))?;
        let mut sha256 = Sha256::new();
        let mut md5 = Md5::new();
        let mut buffer = [0u8; 64 * 1024];
        let mut actual_size = 0u64;
        loop {
            let count = file.read(&mut buffer)
                .map_err(|e| format!("cannot read final file {}: {e}", expected.filename))?;
            if count == 0 { break; }
            actual_size = actual_size.saturating_add(count as u64);
            sha256.update(&buffer[..count]);
            if expected.md5.is_some() { md5.update(&buffer[..count]); }
        }
        if actual_size != expected.size {
            return Err(format!(
                "final file changed while being verified: {} (expected {}, read {})",
                expected.filename, expected.size, actual_size
            ));
        }
        let actual_sha256 = format!("{:x}", sha256.finalize());
        if !actual_sha256.eq_ignore_ascii_case(&expected.sha256) {
            return Err(format!(
                "final-file SHA-256 mismatch for {}: expected {}, found {}",
                expected.filename, expected.sha256, actual_sha256
            ));
        }
        let actual_md5 = expected.md5.as_ref().map(|_| format!("{:x}", md5.finalize()));
        if let (Some(expected_md5), Some(actual_md5)) = (&expected.md5, &actual_md5) {
            if !actual_md5.eq_ignore_ascii_case(expected_md5) {
                return Err(format!(
                    "final-file MD5 mismatch for {}: expected {}, found {}",
                    expected.filename, expected_md5, actual_md5
                ));
            }
        }
        verified.push(VerifiedFinalFile {
            filename: expected.filename.clone(),
            size: actual_size,
            sha256: actual_sha256,
            md5: actual_md5,
        });
    }
    Ok(verified)
}

/// Match the upstream MilanFinalState exclusions: generated TOCs, game
/// executables, Bink bypass files, ASI support files, DRM activation DLLs,
/// metadata and the linker-patch build record are not part of the manifest-declared
/// content state.
pub fn is_excluded_final_state_path(relative_path: &str) -> bool {
    let normalized = relative_path.replace('\\', "/").to_ascii_lowercase();
    let filename = Path::new(&normalized).file_name()
        .map(|name| name.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    if matches!(filename.as_str(), "_metacmm.txt" | "activation.dll" | "activation64.dll") {
        return true;
    }
    if normalized == "binaries/win64/masseffect3.exe"
        || normalized == "binaries/win64/masseffectmultiplayer.exe"
        || normalized == "binaries/win64/bink2w64.dll"
        || normalized == "binaries/win64/bink2w64_original.dll"
        || normalized.starts_with("binaries/win64/asi/")
        || normalized == "pcconsoletoc.bin"
        || normalized.ends_with("/pcconsoletoc.bin")
        || normalized.starts_with("biogame/linkerpatches/")
        || normalized == "biogame/linkerpatches/_m3linkerpatches.json"
        || normalized == "cmm_vanilladb.bin"
        || normalized.ends_with("/cmm_vanilladb.bin")
    {
        return true;
    }
    false
}

/// Recursively enumerate regular files without following symbolic links.
fn collect_final_state_files(
    root: &Path,
    directory: &Path,
    output: &mut Vec<String>,
) -> Result<(), String> {
    let entries = fs::read_dir(directory)
        .map_err(|e| format!("cannot enumerate final-state directory {}: {e}", directory.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("cannot read final-state directory entry: {e}"))?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .map_err(|e| format!("cannot inspect final-state path {}: {e}", path.display()))?;
        if metadata.file_type().is_symlink() {
            return Err(format!("final-state tree contains a symbolic link: {}", path.display()));
        }
        if metadata.is_dir() {
            collect_final_state_files(root, &path, output)?;
        } else if metadata.is_file() {
            let relative = path.strip_prefix(root)
                .map_err(|_| "final-state file escaped the staging root")?
                .to_string_lossy().replace('\\', "/");
            output.push(relative);
        } else {
            return Err(format!("final-state tree contains a non-regular entry: {}", path.display()));
        }
    }
    Ok(())
}

/// Verify paths returned by a finalization callback. Unlike
/// `allowed_extra_files`, these are required outputs and must exist as regular
/// files beneath the staging root.
pub fn verify_declared_extra_files(
    staging_root: &Path,
    required_files: &[String],
) -> Result<(), String> {
    for filename in required_files {
        let relative = validate_relative_path(&filename.replace('\\', "/"))
            .map_err(|e| format!("unsafe declared finalization output {filename}: {e}"))?;
        let mut current = staging_root.to_path_buf();
        let components: Vec<_> = relative.components().collect();
        for (index, component) in components.iter().enumerate() {
            current.push(component.as_os_str());
            let metadata = fs::symlink_metadata(&current)
                .map_err(|e| format!("declared finalization output {filename} is missing or unreadable: {e}"))?;
            if metadata.file_type().is_symlink() {
                return Err(format!("declared finalization output traverses a symlink: {filename}"));
            }
            if index + 1 < components.len() && !metadata.is_dir() {
                return Err(format!("declared finalization output parent is not a directory: {filename}"));
            }
            if index + 1 == components.len() && !metadata.is_file() {
                return Err(format!("declared finalization output is not a regular file: {filename}"));
            }
        }
    }
    Ok(())
}

/// Verify the complete final installation, not just the manifest-listed files.
/// Missing non-INT localization files are tolerated exactly as in upstream;
/// unlisted files are rejected unless explicitly allowed by the caller.
pub fn verify_final_state(
    staging_root: &Path,
    expectations: &[FinalFileExpectation],
    allowed_extra_files: &[String],
) -> Result<Vec<VerifiedFinalFile>, String> {
    if expectations.is_empty() {
        return Err("slash manifest contains no final-file state; installation cannot be verified".into());
    }
    let root_meta = fs::symlink_metadata(staging_root)
        .map_err(|e| format!("cannot inspect final-state staging root: {e}"))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err("final-state staging root must be a real directory".into());
    }

    let mut expected = Vec::new();
    for item in expectations {
        if is_excluded_final_state_path(&item.filename) { continue; }
        let relative = validate_relative_path(&item.filename.replace('\\', "/"))
            .map_err(|e| format!("unsafe final-state path {}: {e}", item.filename))?;
        let full_path = staging_root.join(relative);
        match fs::symlink_metadata(&full_path) {
            Ok(_) => {
                let mut normalized = item.clone();
                normalized.filename = item.filename.replace('\\', "/");
                expected.push(normalized);
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
                && crate::copy_manifest::is_optional_localization(&item.filename) => {}
            Err(error) => return Err(format!("cannot inspect expected final-state file {}: {error}", item.filename)),
        }
    }

    let verified = verify_final_files(staging_root, &expected)?;
    let expected_names: HashSet<String> = expected.iter()
        .map(|item| item.filename.replace('\\', "/").to_ascii_lowercase())
        .collect();
    let allowed_names: HashSet<String> = allowed_extra_files.iter()
        .map(|path| path.replace('\\', "/").to_ascii_lowercase())
        .collect();
    let mut actual = Vec::new();
    collect_final_state_files(staging_root, staging_root, &mut actual)?;
    let mut actual_names = HashSet::new();
    for path in &actual {
        if !actual_names.insert(path.to_ascii_lowercase()) {
            return Err(format!("final-state tree contains duplicate case-insensitive paths: {path}"));
        }
    }
    let unexpected: Vec<String> = actual.into_iter()
        .filter(|path| !is_excluded_final_state_path(path))
        .filter(|path| {
            let key = path.to_ascii_lowercase();
            !expected_names.contains(&key) && !allowed_names.contains(&key)
        })
        .collect();
    if !unexpected.is_empty() {
        let mut unexpected = unexpected;
        unexpected.sort_by_key(|path| path.to_ascii_lowercase());
        return Err(format!(
            "final-state verification found {} unexpected file(s); first: {}",
            unexpected.len(), unexpected[0]
        ));
    }
    Ok(verified)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use sha2::{Digest, Sha256};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_root() -> PathBuf {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir().join(format!("ferrum-final-verify-{}-{nonce}", std::process::id()))
    }

    fn expectation(name: &str, bytes: &[u8]) -> FinalFileExpectation {
        FinalFileExpectation {
            filename: name.into(),
            size: bytes.len() as u64,
            sha256: format!("{:x}", Sha256::digest(bytes)),
            md5: Some(format!("{:x}", Md5::digest(bytes))),
        }
    }

    #[test]
    fn matches_upstream_milan_final_state_exclusions() {
        for path in [
            "BioGame/cmm_vanilladb.bin",
            "BioGame/LinkerPatches/_m3linkerpatches.json",
            "BioGame/LinkerPatches/Patch_0001.pcc",
            "Binaries/Win64/ASI/LMPMilanHost-v25.0.asi",
            "Binaries/Win64/Activation.dll",
            "Binaries/Win64/Activation64.dll",
            "BioGame/CookedPCConsole/PCConsoleTOC.bin",
            "BioGame/_metacmm.txt",
        ] {
            assert!(is_excluded_final_state_path(path), "should exclude {path}");
        }
        assert!(
            !is_excluded_final_state_path(
                "BioGame/DLC/DLC_MOD_ProjectMilan/LinkerPatches/project.m3lp"
            ),
            "input linker manifests remain part of the DLC final state"
        );
    }

    #[test]
    fn verifies_complete_final_state_and_rejects_unexpected_files() {
        let root = temp_root();
        fs::create_dir_all(root.join("Binaries/Win64")).unwrap();
        fs::write(root.join("expected.bin"), b"expected").unwrap();
        fs::write(root.join("Binaries/Win64/bink2w64.dll"), b"excluded").unwrap();
        let expected = vec![
            expectation("expected.bin", b"expected"),
            expectation("BioGame/CookedPCConsole/Voice_FRA.pcc", b"optional missing"),
            expectation("Binaries/Win64/bink2w64.dll", b"excluded"),
        ];
        let verified = verify_final_state(&root, &expected, &[]).unwrap();
        assert_eq!(verified.len(), 1);
        fs::write(root.join("unexpected.bin"), b"unexpected").unwrap();
        assert!(verify_final_state(&root, &expected, &[]).unwrap_err().contains("unexpected file"));
        assert!(verify_final_state(&root, &expected, &["unexpected.bin".into()]).is_ok());
        assert!(verify_final_state(
            &root, &expected,
            &["unexpected.bin".into(), "missing-extra.bin".into()],
        ).is_ok());
        assert!(verify_declared_extra_files(&root, &["missing-extra.bin".into()])
            .unwrap_err().contains("is missing"));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rejects_case_insensitive_duplicate_paths_in_final_state() {
        let root = temp_root();
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("Game.bin"), b"same").unwrap();
        fs::write(root.join("game.bin"), b"same").unwrap();
        let error = verify_final_state(&root, &[expectation("Game.bin", b"same")], &[]).unwrap_err();
        assert!(error.contains("duplicate case-insensitive paths"));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_directory_in_final_state_tree() {
        use std::os::unix::fs::symlink;
        let root = temp_root();
        fs::create_dir_all(&root).unwrap();
        let outside = root.with_extension("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("hidden.bin"), b"hidden").unwrap();
        symlink(&outside, root.join("linked")).unwrap();
        assert!(verify_final_state(&root, &[expectation("linked/hidden.bin", b"hidden")], &[]).is_err());
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[test]
    fn verifies_size_sha256_and_optional_md5() {
        let root = temp_root();
        fs::create_dir_all(root.join("BioGame")).unwrap();
        fs::write(root.join("BioGame/test.pcc"), b"verified package").unwrap();
        let result = verify_final_files(&root, &[expectation("BioGame/test.pcc", b"verified package")]).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].size, 16);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_hash_mismatch_and_duplicate_paths() {
        let root = temp_root();
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("test.bin"), b"actual").unwrap();
        assert!(verify_final_files(&root, &[expectation("test.bin", b"expected")]).is_err());
        let expected = expectation("test.bin", b"actual");
        assert!(verify_final_files(&root, &[expected.clone(), expected]).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_final_file() {
        use std::os::unix::fs::symlink;
        let root = temp_root();
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("outside"), b"payload").unwrap();
        symlink(root.join("outside"), root.join("linked")).unwrap();
        assert!(verify_final_files(&root, &[expectation("linked", b"payload")]).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}
