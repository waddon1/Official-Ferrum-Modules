use md5::{Digest, Md5};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VanillaFileRecord {
    pub size: u64,
    pub md5: String,
}

#[derive(Debug, Clone, Default)]
pub struct VanillaDatabase {
    files: HashMap<String, Vec<VanillaFileRecord>>,
}

impl VanillaDatabase {
    pub fn insert(&mut self, relative_path: &str, record: VanillaFileRecord) -> Result<(), String> {
        let key = normalize_key(relative_path)?;
        self.files.entry(key).or_default().push(record);
        Ok(())
    }

    pub fn records(&self, relative_path: &str) -> Option<&[VanillaFileRecord]> {
        let key = normalize_key(relative_path).ok()?;
        self.files.get(&key).map(Vec::as_slice)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedVanillaSource {
    pub path: PathBuf,
    pub length: u64,
    pub marker_bytes_stripped: u64,
    pub origin: VanillaSourceOrigin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VanillaSourceOrigin {
    Game,
    Backup,
    GameWithoutMemMarker,
    Unchecked,
    NotInDatabase,
}

fn normalize_key(path: &str) -> Result<String, String> {
    let normalized = path.replace('\\', "/");
    crate::installer::validate_manifest_path(&normalized)?;
    Ok(normalized.to_ascii_lowercase())
}

fn safe_regular_file(root: &Path, relative: &str) -> Result<PathBuf, String> {
    let normalized = relative.replace('\\', "/");
    let relative = crate::installer::validate_manifest_path(&normalized)?;
    let root_meta = fs::symlink_metadata(root).map_err(|e| format!("cannot inspect source root {}: {e}", root.display()))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(format!("source root is not a real directory: {}", root.display()));
    }
    let mut path = root.to_path_buf();
    let components: Vec<_> = relative.components().collect();
    for (index, component) in components.iter().enumerate() {
        path.push(component.as_os_str());
        let metadata = fs::symlink_metadata(&path)
            .map_err(|e| format!("cannot inspect source file {}: {e}", path.display()))?;
        if metadata.file_type().is_symlink() {
            return Err(format!("source path traverses a symbolic link: {}", path.display()));
        }
        if index + 1 < components.len() && !metadata.is_dir() {
            return Err(format!("source path parent is not a directory: {}", path.display()));
        }
        if index + 1 == components.len() && !metadata.is_file() {
            return Err(format!("source path is not a regular file: {}", path.display()));
        }
    }
    Ok(path)
}

fn hash_file_prefix(path: &Path, length: u64) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let actual_len = file.metadata().map_err(|e| e.to_string())?.len();
    if length > actual_len {
        return Err(format!("requested hash length {length} exceeds file size {actual_len}"));
    }
    let mut remaining = length;
    let mut hasher = Md5::new();
    let mut buffer = [0u8; 1024 * 1024];
    while remaining > 0 {
        let count = remaining.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..count]).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        hasher.update(&buffer[..count]);
        remaining -= count as u64;
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn matches_record(path: &Path, length: u64, records: &[VanillaFileRecord], check_hash: bool) -> Result<bool, String> {
    if !records.iter().any(|record| record.size == length) {
        return Ok(false);
    }
    if !check_hash {
        return Ok(true);
    }
    let hash = hash_file_prefix(path, length)?;
    Ok(records.iter().any(|record| record.size == length && record.md5.eq_ignore_ascii_case(&hash)))
}

fn is_unchecked(relative_path: &str, extra_unchecked: &[&str]) -> bool {
    let key = relative_path.replace('\\', "/").to_ascii_lowercase();
    [
        "binaries/win64/masseffect3.exe",
        "binaries/win64/bink2w64.dll",
    ].iter().any(|path| *path == key)
        || extra_unchecked.iter().any(|path| path.replace('\\', "/").eq_ignore_ascii_case(&key))
}

/// Resolves a vanilla source using an LE3 vanilla database supplied by the caller.
/// TFC/AFC files are size-checked only, matching ME3Tweaks. Unknown database
/// entries and the two upstream unchecked binaries are accepted as-is.
pub fn resolve_vanilla_source(
    game_root: &Path,
    backup_root: Option<&Path>,
    relative_path: &str,
    database: &VanillaDatabase,
    extra_unchecked: &[&str],
    mem_marker: &[u8],
) -> Result<ResolvedVanillaSource, String> {
    let key = normalize_key(relative_path)?;
    let game_file = safe_regular_file(game_root, relative_path)?;
    let game_size = fs::metadata(&game_file).map_err(|e| e.to_string())?.len();

    if is_unchecked(relative_path, extra_unchecked) {
        return Ok(ResolvedVanillaSource { path: game_file, length: game_size, marker_bytes_stripped: 0, origin: VanillaSourceOrigin::Unchecked });
    }
    let Some(records) = database.files.get(&key) else {
        return Ok(ResolvedVanillaSource { path: game_file, length: game_size, marker_bytes_stripped: 0, origin: VanillaSourceOrigin::NotInDatabase });
    };
    let extension = Path::new(relative_path).extension().and_then(|v| v.to_str()).unwrap_or_default();
    let check_hash = !extension.eq_ignore_ascii_case("tfc") && !extension.eq_ignore_ascii_case("afc");

    if matches_record(&game_file, game_size, records, check_hash)? {
        return Ok(ResolvedVanillaSource { path: game_file, length: game_size, marker_bytes_stripped: 0, origin: VanillaSourceOrigin::Game });
    }

    if let Some(backup_root) = backup_root {
        if let Ok(backup_file) = safe_regular_file(backup_root, relative_path) {
            let backup_size = fs::metadata(&backup_file).map_err(|e| e.to_string())?.len();
            if matches_record(&backup_file, backup_size, records, check_hash)? {
                return Ok(ResolvedVanillaSource { path: backup_file, length: backup_size, marker_bytes_stripped: 0, origin: VanillaSourceOrigin::Backup });
            }
        }
    }

    if !mem_marker.is_empty() && game_size >= mem_marker.len() as u64 {
        let stripped_size = game_size - mem_marker.len() as u64;
        if records.iter().any(|record| record.size == stripped_size) {
            let mut file = File::open(&game_file).map_err(|e| e.to_string())?;
            file.seek(SeekFrom::End(-(mem_marker.len() as i64))).map_err(|e| e.to_string())?;
            let mut marker = vec![0u8; mem_marker.len()];
            file.read_exact(&mut marker).map_err(|e| e.to_string())?;
            if marker == mem_marker && matches_record(&game_file, stripped_size, records, true)? {
                return Ok(ResolvedVanillaSource {
                    path: game_file,
                    length: stripped_size,
                    marker_bytes_stripped: mem_marker.len() as u64,
                    origin: VanillaSourceOrigin::GameWithoutMemMarker,
                });
            }
        }
    }

    Err(format!("{relative_path} has no verified vanilla copy in the selected LE3 installation or its backup"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_root(label: &str) -> PathBuf {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir().join(format!("ferrum-source-{label}-{}-{nonce}", std::process::id()))
    }

    fn record(bytes: &[u8]) -> VanillaFileRecord {
        let mut hasher = Md5::new();
        hasher.update(bytes);
        VanillaFileRecord { size: bytes.len() as u64, md5: format!("{:x}", hasher.finalize()) }
    }

    #[test]
    fn chooses_verified_game_file_first() {
        let root = temp_root("game");
        fs::create_dir_all(root.join("BioGame/CookedPCConsole")).unwrap();
        fs::write(root.join("BioGame/CookedPCConsole/Core.pcc"), b"vanilla").unwrap();
        let mut db = VanillaDatabase::default();
        db.insert("BioGame\\CookedPCConsole\\Core.pcc", record(b"vanilla")).unwrap();
        let result = resolve_vanilla_source(&root, None, "BioGame/CookedPCConsole/Core.pcc", &db, &[], b"").unwrap();
        assert_eq!(result.origin, VanillaSourceOrigin::Game);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn falls_back_to_verified_backup_when_game_is_modified() {
        let game = temp_root("modified");
        let backup = temp_root("backup");
        fs::create_dir_all(game.join("BioGame")).unwrap();
        fs::create_dir_all(backup.join("BioGame")).unwrap();
        fs::write(game.join("BioGame/Core.pcc"), b"modded").unwrap();
        fs::write(backup.join("BioGame/Core.pcc"), b"vanilla").unwrap();
        let mut db = VanillaDatabase::default();
        db.insert("BioGame/Core.pcc", record(b"vanilla")).unwrap();
        let result = resolve_vanilla_source(&game, Some(&backup), "BioGame/Core.pcc", &db, &[], b"").unwrap();
        assert_eq!(result.origin, VanillaSourceOrigin::Backup);
        fs::remove_dir_all(game).unwrap();
        fs::remove_dir_all(backup).unwrap();
    }

    #[test]
    fn strips_only_a_matching_trailing_mem_marker() {
        let root = temp_root("marker");
        fs::create_dir_all(root.join("BioGame")).unwrap();
        let mut bytes = b"vanilla".to_vec();
        bytes.extend_from_slice(b"MEM!");
        fs::write(root.join("BioGame/Core.pcc"), bytes).unwrap();
        let mut db = VanillaDatabase::default();
        db.insert("BioGame/Core.pcc", record(b"vanilla")).unwrap();
        let result = resolve_vanilla_source(&root, None, "BioGame/Core.pcc", &db, &[], b"MEM!").unwrap();
        assert_eq!(result.origin, VanillaSourceOrigin::GameWithoutMemMarker);
        assert_eq!(result.length, 7);
        fs::remove_dir_all(root).unwrap();
    }
}
