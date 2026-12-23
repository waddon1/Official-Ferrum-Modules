//! Project Milan's LE3-to-LMP package licensee conversion.
//! Mirrors ProjectMilanCore.MilanLicensee.RunPipeline: set byte 0x06 to 206,
//! then remove a trailing LECL tag and its length-prefixed payload when present.
//! Run only against the install transaction's staged tree.
use std::{fs::{self, OpenOptions}, io::{Read, Seek, SeekFrom, Write}, path::{Path, PathBuf}};

pub const LE3_LICENSEE_VERSION: u8 = 205;
pub const LMP_LICENSEE_VERSION: u8 = 206;
const LECL_TAG: &[u8; 4] = b"LECL";

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LicenseeConversionReport {
    pub packages_seen: usize,
    pub packages_converted: usize,
    pub lecl_trailers_removed: usize,
    pub bytes_removed: u64,
}

pub fn convert_tree_to_lmp(root: &Path) -> Result<LicenseeConversionReport, String> {
    let metadata = fs::symlink_metadata(root).map_err(|e| format!("cannot inspect {}: {e}", root.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("LMP conversion root must be a real directory".into());
    }
    let mut packages = Vec::new();
    collect_packages(root, &mut packages)?;
    packages.sort();
    let mut report = LicenseeConversionReport::default();
    for path in packages {
        report.packages_seen += 1;
        let (removed, bytes) = convert_package(&path)?;
        report.packages_converted += 1;
        if removed { report.lecl_trailers_removed += 1; report.bytes_removed += bytes; }
    }
    Ok(report)
}

fn collect_packages(directory: &Path, packages: &mut Vec<PathBuf>) -> Result<(), String> {
    for entry in fs::read_dir(directory).map_err(|e| format!("cannot enumerate {}: {e}", directory.display()))? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).map_err(|e| format!("cannot inspect {}: {e}", path.display()))?;
        if metadata.file_type().is_symlink() {
            return Err(format!("LMP conversion tree contains a symbolic link: {}", path.display()));
        }
        if metadata.is_dir() { collect_packages(&path, packages)?; }
        else if metadata.is_file() && path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("pcc")) {
            packages.push(path);
        }
    }
    Ok(())
}

fn convert_package(path: &Path) -> Result<(bool, u64), String> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)
        .map_err(|e| format!("cannot open package {}: {e}", path.display()))?;
    let original_len = file.metadata().map_err(|e| e.to_string())?.len();
    if original_len < 8 { return Err(format!("package is too short: {}", path.display())); }
    file.seek(SeekFrom::Start(0x06)).map_err(|e| e.to_string())?;
    let mut licensee = [0u8; 1];
    file.read_exact(&mut licensee).map_err(|e| format!("cannot read licensee byte: {e}"))?;
    if licensee[0] != LE3_LICENSEE_VERSION && licensee[0] != LMP_LICENSEE_VERSION {
        return Err(format!("{} has unsupported licensee {}; expected 205 or 206", path.display(), licensee[0]));
    }

    let mut trailer = [0u8; 4];
    file.seek(SeekFrom::End(-4)).map_err(|e| e.to_string())?;
    file.read_exact(&mut trailer).map_err(|e| e.to_string())?;
    let mut removed = false;
    let mut removed_bytes = 0u64;
    if &trailer == LECL_TAG {
        if original_len < 12 { return Err(format!("{} has a truncated LECL trailer", path.display())); }
        file.seek(SeekFrom::End(-8)).map_err(|e| e.to_string())?;
        let mut length_bytes = [0u8; 4];
        file.read_exact(&mut length_bytes).map_err(|e| e.to_string())?;
        let payload_len = i32::from_le_bytes(length_bytes);
        if payload_len < 0 { return Err(format!("{} has a negative LECL payload length", path.display())); }
        let trailer_len = (payload_len as u64).checked_add(8).ok_or("LECL length overflow")?;
        if trailer_len > original_len.saturating_sub(8) {
            return Err(format!("{} has an LECL payload extending before its package header", path.display()));
        }
        file.set_len(original_len - trailer_len).map_err(|e| format!("cannot strip LECL trailer: {e}"))?;
        removed = true;
        removed_bytes = trailer_len;
    }
    file.seek(SeekFrom::Start(0x06)).map_err(|e| e.to_string())?;
    file.write_all(&[LMP_LICENSEE_VERSION]).map_err(|e| format!("cannot write LMP licensee byte: {e}"))?;
    file.flush().map_err(|e| e.to_string())?;
    Ok((removed, removed_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    fn temp_root() -> PathBuf {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("ferrum-licensee-{}-{nonce}", std::process::id()));
        fs::create_dir_all(&root).unwrap(); root
    }

    #[test]
    fn converts_le3_licensee_byte_to_lmp() {
        let root = temp_root();
        fs::create_dir_all(root.join("BioGame/CookedPCConsole")).unwrap();
        let mut bytes = vec![0u8; 64]; bytes[6] = LE3_LICENSEE_VERSION;
        let path = root.join("BioGame/CookedPCConsole/Test.pcc"); fs::write(&path, bytes).unwrap();
        let report = convert_tree_to_lmp(&root).unwrap();
        assert_eq!(fs::read(&path).unwrap()[6], LMP_LICENSEE_VERSION);
        assert_eq!(report.packages_seen, 1); assert_eq!(report.packages_converted, 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn strips_length_prefixed_lecl_trailer() {
        let root = temp_root();
        let mut bytes = vec![0u8; 64]; bytes[6] = LE3_LICENSEE_VERSION;
        let payload = b"LECL payload bytes";
        bytes.extend_from_slice(payload); bytes.extend_from_slice(&(payload.len() as i32).to_le_bytes());
        bytes.extend_from_slice(LECL_TAG);
        let path = root.join("Test.pcc"); fs::write(&path, bytes).unwrap();
        let report = convert_tree_to_lmp(&root).unwrap();
        let result = fs::read(&path).unwrap();
        assert_eq!(result.len(), 64); assert_eq!(result[6], LMP_LICENSEE_VERSION);
        assert_eq!(report.lecl_trailers_removed, 1); assert_eq!(report.bytes_removed, payload.len() as u64 + 8);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_unknown_licensee_without_mutating_package() {
        let root = temp_root(); let path = root.join("Bad.pcc");
        let mut bytes = vec![0u8; 32]; bytes[6] = 12; fs::write(&path, &bytes).unwrap();
        assert!(convert_tree_to_lmp(&root).is_err()); assert_eq!(fs::read(&path).unwrap(), bytes);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinks_in_conversion_tree() {
        use std::os::unix::fs::symlink;
        let root = temp_root(); let outside = root.with_extension("outside");
        fs::create_dir_all(&outside).unwrap(); symlink(&outside, root.join("linked")).unwrap();
        assert!(convert_tree_to_lmp(&root).is_err());
        fs::remove_dir_all(root).unwrap(); fs::remove_dir_all(outside).unwrap();
    }
}
