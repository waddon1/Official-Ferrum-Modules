use md5::{Digest, Md5};
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{Cursor, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::Duration,
};

const LE3_DATABASE_URL: &str = "https://raw.githubusercontent.com/ME3Tweaks/ME3TweaksCore/f02727a4343596f8050abdce37a9c6ca5557cc04/ME3TweaksCore/Assets/VanillaDatabase/le3.bin";
const LE3_DATABASE_SHA256: &str = "c1b6cd0555bf4efe4dcefdb7493cc4feb0bbb1c160ba7f55c4e7ea08551aec3f";
const MAX_LE3_DATABASE_BYTES: usize = 16 * 1024 * 1024;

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

    /// Return the normalized case-insensitive vanilla path inventory used by
    /// slash planning to distinguish LE3 sources from Project Milan outputs.
    pub fn normalized_paths(&self) -> HashSet<String> {
        self.files.keys().cloned().collect()
    }
}


struct BoundedWriter {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for BoundedWriter {
    fn write(&mut self, input: &[u8]) -> std::io::Result<usize> {
        if self.bytes.len().saturating_add(input.len()) > self.limit {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "vanilla database expands beyond its declared size"));
        }
        self.bytes.extend_from_slice(input);
        Ok(input.len())
    }
    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}

/// Load the official ME3Tweaks MD5T vanilla database format (including its
/// LZMA-compressed table). The caller supplies the le3.bin asset.
/// Load the same embedded LE3 vanilla MD5T database used by
/// ME3TweaksCore's VanillaDatabaseService.LoadDatabaseFor(MEGame.LE3).
/// The resource is pinned to an immutable ME3TweaksCore-Next commit and
/// cached only after its SHA-256 has been verified.
pub fn load_pinned_le3_database() -> Result<VanillaDatabase, String> {
    let imports_root = crate::archive::data_root()?;
    let module_root = imports_root.parent()
        .ok_or("cannot determine Ferrum Mass Effect module data directory")?;
    let cache_root = module_root.join("vanilla-database");
    ensure_real_directory_tree(&cache_root)?;
    let database_path = cache_root.join("le3.bin");

    match fs::symlink_metadata(&database_path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err("cached LE3 vanilla database is not a regular file".into());
        }
        Ok(metadata) => {
            if metadata.len() > MAX_LE3_DATABASE_BYTES as u64 {
                return Err("cached LE3 vanilla database exceeds the size limit".into());
            }
            let bytes = fs::read(&database_path)
                .map_err(|e| format!("cannot read cached LE3 vanilla database: {e}"))?;
            if verify_le3_database_sha256(&bytes).is_ok() {
                return load_md5t_database(&database_path);
            }
            fs::remove_file(&database_path)
                .map_err(|e| format!("cannot replace invalid cached LE3 vanilla database: {e}"))?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot inspect cached LE3 vanilla database: {error}")),
    }

    let client = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .timeout(Duration::from_secs(120))
        .user_agent("Ferrum-Mass-Effect-Module")
        .build()
        .map_err(|e| format!("cannot create LE3 database download client: {e}"))?;
    let response = client.get(LE3_DATABASE_URL).send()
        .map_err(|e| format!("cannot download pinned LE3 vanilla database: {e}"))?
        .error_for_status()
        .map_err(|e| format!("LE3 vanilla database download returned an unsuccessful HTTP status: {e}"))?;
    if response.content_length().is_some_and(|size| size > MAX_LE3_DATABASE_BYTES as u64) {
        return Err("pinned LE3 vanilla database exceeds the download size limit".into());
    }
    let mut bytes = Vec::new();
    response.take(MAX_LE3_DATABASE_BYTES as u64 + 1).read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read pinned LE3 vanilla database: {e}"))?;
    if bytes.len() > MAX_LE3_DATABASE_BYTES {
        return Err("pinned LE3 vanilla database exceeds the download size limit".into());
    }
    verify_le3_database_sha256(&bytes)?;

    let temp = cache_root.join(format!(".le3.bin.ferrum-{}.tmp", std::process::id()));
    let mut file = OpenOptions::new().write(true).create_new(true).open(&temp)
        .map_err(|e| format!("cannot create temporary LE3 database cache file: {e}"))?;
    if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&temp);
        return Err(format!("cannot write LE3 database cache file: {error}"));
    }
    drop(file);
    if let Err(error) = fs::rename(&temp, &database_path) {
        let _ = fs::remove_file(&temp);
        return Err(format!("cannot publish LE3 database cache file: {error}"));
    }
    load_md5t_database(&database_path)
}

fn verify_le3_database_sha256(bytes: &[u8]) -> Result<(), String> {
    let actual = format!("{:x}", sha2::Sha256::digest(bytes));
    if !actual.eq_ignore_ascii_case(LE3_DATABASE_SHA256) {
        return Err(format!("pinned LE3 database SHA-256 mismatch: expected {LE3_DATABASE_SHA256}, received {actual}"));
    }
    Ok(())
}

fn ensure_real_directory_tree(path: &Path) -> Result<(), String> {
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(format!("LE3 database cache path traverses a non-directory or symlink: {}", current.display()));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&current)
                    .map_err(|e| format!("cannot create LE3 database cache directory {}: {e}", current.display()))?;
            }
            Err(error) => return Err(format!("cannot inspect LE3 database cache directory {}: {error}", current.display())),
        }
    }
    Ok(())
}

pub fn load_md5t_database(path: &Path) -> Result<VanillaDatabase, String> {
    let metadata = fs::symlink_metadata(path).map_err(|e| format!("cannot inspect vanilla database: {e}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("vanilla database must be a regular file".into());
    }
    if metadata.len() > 64 * 1024 * 1024 {
        return Err("vanilla database exceeds the 64 MiB safety limit".into());
    }
    let bytes = fs::read(path).map_err(|e| format!("cannot read vanilla database: {e}"))?;
    if bytes.len() < 9 || &bytes[..4] != b"MD5T" {
        return Err("vanilla database has an invalid MD5T header".into());
    }
    let declared_size = u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize;
    if declared_size == 0 || declared_size > 128 * 1024 * 1024 {
        return Err(format!("vanilla database declares an invalid decompressed size: {declared_size}"));
    }
    let raw_lzma = &bytes[8..];
    if raw_lzma.len() < 5 {
        return Err("MD5T compressed payload is truncated".into());
    }
    // ME3TweaksCore uses LZMA.Decompress(rawPayload, decompressedSize):
    // the MD5T header stores the size separately and the payload begins with
    // the 5-byte LZMA properties, without an embedded 8-byte size field.
    let mut lzma_alone = Vec::with_capacity(raw_lzma.len() + 8);
    lzma_alone.extend_from_slice(&raw_lzma[..5]);
    lzma_alone.extend_from_slice(&(declared_size as u64).to_le_bytes());
    lzma_alone.extend_from_slice(&raw_lzma[5..]);
    let mut input = Cursor::new(&lzma_alone);
    let mut output = BoundedWriter { bytes: Vec::with_capacity(declared_size), limit: declared_size };
    lzma_rs::lzma_decompress(&mut input, &mut output)
        .map_err(|e| format!("cannot decompress vanilla MD5T database: {e}"))?;
    if output.bytes.len() != declared_size {
        return Err(format!("vanilla database decompressed size mismatch: expected {declared_size}, found {}", output.bytes.len()));
    }
    parse_md5t_table(&output.bytes)
}

/// Parse the uncompressed name and data tables inside an MD5T database.
pub fn parse_md5t_table(bytes: &[u8]) -> Result<VanillaDatabase, String> {
    let mut cursor = Cursor::new(bytes);
    fn read_i32(cursor: &mut Cursor<&[u8]>, label: &str) -> Result<i32, String> {
        let mut raw = [0u8; 4];
        cursor.read_exact(&mut raw).map_err(|e| format!("truncated vanilla database while reading {label}: {e}"))?;
        Ok(i32::from_le_bytes(raw))
    }
    fn read_count(cursor: &mut Cursor<&[u8]>, label: &str) -> Result<usize, String> {
        let count = read_i32(cursor, label)?;
        if count < 0 || count > 2_000_000 {
            return Err(format!("vanilla database has an invalid {label}: {count}"));
        }
        Ok(count as usize)
    }

    let name_count = read_count(&mut cursor, "name count")?;
    let mut names = Vec::with_capacity(name_count);
    for _ in 0..name_count {
        let mut raw = Vec::new();
        loop {
            let mut byte = [0u8; 1];
            cursor.read_exact(&mut byte).map_err(|e| format!("truncated vanilla database name table: {e}"))?;
            if byte[0] == 0 { break; }
            if !byte[0].is_ascii() || raw.len() >= 32 * 1024 {
                return Err("vanilla database contains an invalid or oversized filename".into());
            }
            raw.push(byte[0]);
        }
        let name = String::from_utf8(raw).map_err(|e| format!("invalid vanilla database filename: {e}"))?;
        names.push(name.replace('/', "\\").trim_start_matches('\\').to_owned());
    }

    let data_count = read_count(&mut cursor, "data count")?;
    let mut database = VanillaDatabase::default();
    for _ in 0..data_count {
        let index = read_i32(&mut cursor, "name index")?;
        let size = read_i32(&mut cursor, "file size")?;
        if index < 0 || index as usize >= names.len() || size < 0 {
            return Err("vanilla database contains an invalid data-table entry".into());
        }
        let mut digest = [0u8; 16];
        cursor.read_exact(&mut digest).map_err(|e| format!("truncated vanilla database hash table: {e}"))?;
        let mut md5 = String::with_capacity(32);
        for byte in digest {
            md5.push(char::from(b"0123456789abcdef"[(byte >> 4) as usize]));
            md5.push(char::from(b"0123456789abcdef"[(byte & 0x0f) as usize]));
        }
        database.insert(&names[index as usize], VanillaFileRecord { size: size as u64, md5 })?;
    }
    if cursor.position() != bytes.len() as u64 {
        return Err("vanilla database contains unexpected trailing table data".into());
    }
    Ok(database)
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
    fn loads_lzma_compressed_upstream_md5t_database() {
        let lzma_alone: [u8; 67] = [
            93, 0, 0, 1, 0, 255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 128,
            60, 131, 205, 74, 141, 50, 100, 253, 202, 221, 64, 161, 153, 70, 94,
            41, 81, 248, 220, 103, 100, 33, 133, 47, 169, 231, 58, 214, 75, 142,
            44, 18, 4, 228, 187, 153, 112, 128, 163, 217, 38, 109, 254, 37, 34,
            44, 127, 248, 243, 212, 0,
        ];
        let mut compressed = Vec::new();
        compressed.extend_from_slice(&lzma_alone[..5]);
        compressed.extend_from_slice(&lzma_alone[13..]);
        let path = temp_root("md5t");
        let mut bytes = b"MD5T".to_vec();
        bytes.extend_from_slice(&49u32.to_le_bytes());
        bytes.extend_from_slice(&compressed);
        fs::write(&path, bytes).unwrap();
        let db = load_md5t_database(&path).unwrap();
        let record = &db.records("BioGame/Core.pcc").unwrap()[0];
        assert_eq!(record.size, 7);
        assert_eq!(record.md5, "9a984c0f3a1b9d5e6f7d8c9b0a1b2c3d");
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn parses_pinned_me3tweaks_le3_vanilla_database_fixture() {
        let Ok(path) = std::env::var("FERRUM_TEST_LE3_DATABASE_PATH") else { return; };
        let bytes = fs::read(&path).unwrap();
        verify_le3_database_sha256(&bytes).unwrap();
        let db = load_md5t_database(Path::new(&path)).unwrap();
        assert!(db.normalized_paths().len() > 1_000);
        assert!(db.records("BioGame/CookedPCConsole/Core.pcc").is_some());
    }

    #[test]
    fn parses_upstream_md5t_name_and_hash_tables() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&1i32.to_le_bytes());
        bytes.extend_from_slice(b"BioGame\\Core.pcc\0");
        bytes.extend_from_slice(&1i32.to_le_bytes());
        bytes.extend_from_slice(&0i32.to_le_bytes());
        bytes.extend_from_slice(&7i32.to_le_bytes());
        // MD5 is stored as high nibble then low nibble, matching MD5Gen.
        let digest = [0x9a, 0x98, 0x4c, 0x0f, 0x3a, 0x1b, 0x9d, 0x5e, 0x6f, 0x7d, 0x8c, 0x9b, 0x0a, 0x1b, 0x2c, 0x3d];
        bytes.extend_from_slice(&digest);
        let db = parse_md5t_table(&bytes).unwrap();
        let records = db.records("BioGame/Core.pcc").unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].size, 7);
        assert_eq!(records[0].md5, "9a984c0f3a1b9d5e6f7d8c9b0a1b2c3d");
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
