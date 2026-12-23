//! Same-filesystem directory swap for transactional LMP installation.
//!
//! Build and validate a complete installation in the returned staging
//! directory. The selected target is not touched until commit. If publishing
//! the staged tree fails after the old target has been moved aside, the old
//! target is restored before the error is returned.

use crate::install_plan::FinalFileExpectation;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

static TRANSACTION_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallCommit {
    /// The final installation directory.
    pub target: PathBuf,
    /// A previous installation that could not be removed after a successful
    /// swap. It is safe to remove manually after verifying the new install.
    pub retained_backup: Option<PathBuf>,
}

/// Owns a not-yet-published installation tree.
///
/// The staging directory is created beside the target so the final directory
/// renames remain on one filesystem. Dropping an uncommitted transaction
/// removes only its staging directory; it never removes or modifies target.
#[derive(Debug)]
pub(crate) struct InstallTransaction {
    target: PathBuf,
    staging: PathBuf,
    committed: bool,
}

impl InstallTransaction {
    /// Create an empty staging directory beside `target`.
    ///
    /// The target's parent must already exist and be a real directory. An
    /// existing target must also be a real directory, never a symlink.
    pub(crate) fn begin(target: impl AsRef<Path>) -> Result<Self, String> {
        let target = target.as_ref();
        let name = target.file_name()
            .ok_or("installation target must have a final directory name")?;
        let parent = target.parent().filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let parent_meta = fs::symlink_metadata(parent)
            .map_err(|e| format!("cannot inspect installation parent {}: {e}", parent.display()))?;
        if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
            return Err("installation parent must be a real directory".into());
        }
        let parent = parent.canonicalize()
            .map_err(|e| format!("cannot resolve installation parent: {e}"))?;
        let target = parent.join(name);
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                return Err("existing installation target must be a real directory".into());
            }
            Ok(_) => {
                let mut entries = fs::read_dir(&target)
                    .map_err(|e| format!("cannot inspect existing installation target contents: {e}"))?;
                if entries.next().is_some() {
                    return Err(format!(
                        "refusing to replace non-empty target {}; choose a new empty destination (managed reinstall is not enabled yet)",
                        target.display()
                    ));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("cannot inspect existing installation target: {error}")),
        }
        let staging = allocate_sibling(&target, "staging")?;
        fs::create_dir(&staging)
            .map_err(|e| format!("cannot create installation staging directory {}: {e}", staging.display()))?;
        Ok(Self { target, staging, committed: false })
    }

    /// Directory into which all installation work must be written.
    pub(crate) fn staging_root(&self) -> &Path {
        &self.staging
    }

    /// Verify every manifest-declared final-file expectation before publishing the staging tree.
    /// Any verification failure drops this transaction and removes staging while
    /// leaving an existing installation untouched.
    pub(crate) fn commit_verified(self, expectations: &[FinalFileExpectation]) -> Result<InstallCommit, String> {
        final_validation::verify_final_files(&self.staging, expectations)?;
        self.commit()
    }

    /// Verify the complete manifest-declared final state, including rejection of
    /// unexpected files and the upstream exclusions, before publication.
    pub(crate) fn commit_verified_final_state(
        self,
        expectations: &[FinalFileExpectation],
        allowed_extra_files: &[String],
        required_extra_files: &[String],
    ) -> Result<InstallCommit, String> {
        final_validation::verify_declared_extra_files(&self.staging, required_extra_files)?;
        final_validation::verify_final_state(&self.staging, expectations, allowed_extra_files)?;
        self.commit()
    }

    /// Atomically publish the staged directory, preserving the previous
    /// installation until the new tree has been moved into place.
    ///
    /// An existing target is accepted only when it is empty; it is first renamed
    /// to a unique sibling backup. Non-empty targets are rejected rather than
    /// replaced. If publishing fails, Ferrum attempts to restore the empty directory.
    /// A backup cleanup failure does not turn a successful publication into
    /// a reported installation failure; its path is returned in the outcome.
    pub(crate) fn commit(mut self) -> Result<InstallCommit, String> {
        let target_exists = match fs::symlink_metadata(&self.target) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                return Err("installation target changed and is no longer a real directory".into());
            }
            Ok(_) => {
                let mut entries = fs::read_dir(&self.target)
                    .map_err(|e| format!("cannot recheck installation target contents: {e}"))?;
                if entries.next().is_some() {
                    return Err(format!(
                        "installation target {} is no longer empty; refusing to replace it",
                        self.target.display()
                    ));
                }
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(format!("cannot recheck installation target: {error}")),
        };

        let backup = if target_exists {
            let path = allocate_sibling(&self.target, "backup")?;
            fs::rename(&self.target, &path)
                .map_err(|e| format!("cannot move previous installation to backup: {e}"))?;
            Some(path)
        } else {
            None
        };

        if let Err(publish_error) = fs::rename(&self.staging, &self.target) {
            if let Some(backup_path) = &backup {
                if let Err(restore_error) = fs::rename(backup_path, &self.target) {
                    return Err(format!(
                        "publishing staged installation failed ({publish_error}); restoring the previous installation also failed ({restore_error}); previous installation remains at {}",
                        backup_path.display()
                    ));
                }
            }
            return Err(format!("cannot publish staged installation: {publish_error}"));
        }

        self.committed = true;
        let retained_backup = backup.and_then(|path| {
            if fs::remove_dir_all(&path).is_ok() { None } else { Some(path) }
        });
        Ok(InstallCommit { target: self.target.clone(), retained_backup })
    }
}

impl Drop for InstallTransaction {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_dir_all(&self.staging);
        }
    }
}

fn allocate_sibling(target: &Path, label: &str) -> Result<PathBuf, String> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    for _ in 0..128 {
        let sequence = TRANSACTION_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".{name}.ferrum-{label}-{}-{sequence}",
            std::process::id()
        ));
        match fs::symlink_metadata(&candidate) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(candidate),
            Ok(_) => continue,
            Err(error) => return Err(format!("cannot inspect transaction path {}: {error}", candidate.display())),
        }
    }
    Err(format!("could not allocate a unique {label} directory beside {}", target.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_root() -> PathBuf {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir().join(format!("ferrum-install-transaction-{}-{nonce}", std::process::id()))
    }

    #[test]
    fn publishes_new_install_only_on_commit() {
        let parent = temp_root();
        fs::create_dir_all(&parent).unwrap();
        let target = parent.join("LMP");
        let transaction = InstallTransaction::begin(&target).unwrap();
        fs::write(transaction.staging_root().join("marker"), b"complete").unwrap();
        assert!(!target.exists());
        let result = transaction.commit().unwrap();
        assert_eq!(result.target, target);
        assert_eq!(fs::read(target.join("marker")).unwrap(), b"complete");
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn refuses_to_begin_over_a_non_empty_existing_target() {
        let parent = temp_root();
        fs::create_dir_all(parent.join("LMP")).unwrap();
        fs::write(parent.join("LMP/marker"), b"user data").unwrap();
        let error = InstallTransaction::begin(parent.join("LMP")).unwrap_err();
        assert!(error.contains("refusing to replace non-empty target"));
        assert_eq!(fs::read(parent.join("LMP/marker")).unwrap(), b"user data");
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn verified_commit_publishes_only_matching_final_files() {
        use sha2::{Digest, Sha256};
        let parent = temp_root();
        fs::create_dir_all(&parent).unwrap();
        let target = parent.join("LMP");
        let transaction = InstallTransaction::begin(&target).unwrap();
        fs::write(transaction.staging_root().join("final.bin"), b"complete").unwrap();
        let expectation = FinalFileExpectation {
            filename: "final.bin".into(),
            size: 8,
            sha256: format!("{:x}", Sha256::digest(b"complete")),
            md5: Some(format!("{:x}", md5::Md5::digest(b"complete"))),
        };
        transaction.commit_verified(&[expectation]).unwrap();
        assert_eq!(fs::read(target.join("final.bin")).unwrap(), b"complete");
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn failed_verified_commit_preserves_precreated_empty_target() {
        use sha2::{Digest, Sha256};
        let parent = temp_root();
        fs::create_dir_all(parent.join("LMP")).unwrap();
        let transaction = InstallTransaction::begin(parent.join("LMP")).unwrap();
        fs::write(transaction.staging_root().join("final.bin"), b"corrupt").unwrap();
        let expectation = FinalFileExpectation {
            filename: "final.bin".into(),
            size: 8,
            sha256: format!("{:x}", Sha256::digest(b"complete")),
            md5: None,
        };
        assert!(transaction.commit_verified(&[expectation]).is_err());
        assert!(parent.join("LMP").is_dir());
        assert_eq!(fs::read_dir(parent.join("LMP")).unwrap().count(), 0);
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 1);
        fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn commit_can_publish_into_a_precreated_empty_target() {
        let parent = temp_root();
        fs::create_dir_all(parent.join("LMP")).unwrap();
        let transaction = InstallTransaction::begin(parent.join("LMP")).unwrap();
        fs::write(transaction.staging_root().join("new"), b"new").unwrap();
        let result = transaction.commit().unwrap();
        assert!(result.retained_backup.is_none());
        assert_eq!(fs::read(parent.join("LMP/new")).unwrap(), b"new");
        fs::remove_dir_all(parent).unwrap();
    }
}

/// Manifest-declared final-file verification used immediately before transaction commit.
#[path = "final_validation.rs"]
pub mod final_validation;
