//! Safe, read-only primitives for inspecting Mass Effect Legendary Edition installs.
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::Read,
    path::{Component, Path, PathBuf},
};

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
        std::env::current_dir()
            .map_err(|e| format!("cannot determine current directory: {e}"))?
            .join(path)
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
    reject_symlink_components(root)?;
    let metadata = fs::symlink_metadata(root)
        .map_err(|e| format!("cannot inspect selected directory: {e}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("selected installation must be a real directory".into());
    }
    let canonical = root.canonicalize().map_err(|e| e.to_string())?;

    let candidates = [
        ("Binaries/Win32/MassEffect3.exe", "BioGame/CookedPCConsole"),
        ("Game/ME3/Binaries/Win32/MassEffect3.exe", "Game/ME3/BioGame/CookedPCConsole"),
    ];
    for (exe_relative, cooked_relative) in candidates {
        let exe = canonical.join(exe_relative);
        let prefix = exe_relative.strip_suffix("Binaries/Win32/MassEffect3.exe").unwrap_or("");
        let bio = canonical.join(format!("{prefix}BioGame"));
        let cooked = canonical.join(cooked_relative);
        let exe_ok = fs::symlink_metadata(&exe).is_ok_and(|m| m.is_file() && !m.file_type().is_symlink());
        let bio_ok = fs::symlink_metadata(&bio).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
        let cooked_ok = fs::symlink_metadata(&cooked).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink());
        if exe_ok {
            let status = if bio_ok && cooked_ok { "recognized" } else { "needs_repair" };
            return Ok(InstallInspection {
                status: status.into(),
                root: canonical.display().to_string(),
                executable: Some(exe_relative.into()),
                has_biogame: bio_ok,
                has_cooked_content: cooked_ok,
                explanation: if status == "recognized" {
                    "Mass Effect 3 installation structure detected. This inspection is read-only; LMP compatibility and version checks are not yet implemented.".into()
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
    fn sha256_uses_standard_digest() {
        let path = std::env::temp_dir().join(format!("ferrum-me-sha-{}", std::process::id()));
        fs::write(&path, b"abc").unwrap();
        let digest = sha256_file(&path).unwrap();
        assert_eq!(digest.sha256, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let _ = fs::remove_file(path);
    }

    #[test]
    fn inspection_does_not_create_or_modify_files() {
        let root = std::env::temp_dir().join(format!("ferrum-me-inspect-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let result = inspect_existing_install(&root).unwrap();
        assert_eq!(result.status, "unsupported");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 0);
        fs::remove_dir(root).unwrap();
    }
}
