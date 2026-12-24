//! Staged execution for signed MilanDelta operations.
//!
//! Raw files use streaming JPatch, Unreal packages use the LEC package codec,
//! and TLK XML operations use the LEC-compatible TLK codec. Each format is
//! dispatched explicitly; none is treated as an ordinary byte stream.
use crate::{
    install_plan::DeltaOperation,
    installer::{apply_verified_raw_delta, validate_manifest_path},
    source::{resolve_vanilla_source, VanillaDatabase},
};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

static OUTPUT_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawDeltaResult {
    pub filename: String,
    pub size: u64,
    pub sha256: String,
    pub source_origin: crate::source::VanillaSourceOrigin,
    pub marker_bytes_stripped: u64,
}

struct BoundedFile {
    file: File,
    length: u64,
    position: u64,
}

impl BoundedFile {
    fn open(path: &Path, length: u64) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("cannot open vanilla source {}: {e}", path.display()))?;
        let actual = file.metadata().map_err(|e| e.to_string())?.len();
        if length > actual {
            return Err(format!("resolved source length {length} exceeds {} bytes in {}", actual, path.display()));
        }
        Ok(Self { file, length, position: 0 })
    }
}

impl Read for BoundedFile {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let remaining = self.length.saturating_sub(self.position);
        if remaining == 0 || buffer.is_empty() { return Ok(0); }
        let limit = (buffer.len() as u64).min(remaining) as usize;
        let count = self.file.read(&mut buffer[..limit])?;
        self.position += count as u64;
        Ok(count)
    }
}

impl Seek for BoundedFile {
    fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
        let next = match from {
            SeekFrom::Start(position) => position as i128,
            SeekFrom::Current(offset) => self.position as i128 + offset as i128,
            SeekFrom::End(offset) => self.length as i128 + offset as i128,
        };
        if next < 0 || next > self.length as i128 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "seek outside bounded vanilla source"));
        }
        let next = next as u64;
        self.file.seek(SeekFrom::Start(next))?;
        self.position = next;
        Ok(next)
    }
}

fn checked_file(root: &Path, relative: &str, label: &str) -> Result<PathBuf, String> {
    let relative = validate_manifest_path(relative)?;
    let root_meta = fs::symlink_metadata(root).map_err(|e| format!("cannot inspect {label} root {}: {e}", root.display()))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(format!("{label} root must be a real directory"));
    }
    let mut path = root.to_path_buf();
    let components: Vec<_> = relative.components().collect();
    for (index, component) in components.iter().enumerate() {
        path.push(component.as_os_str());
        let meta = fs::symlink_metadata(&path).map_err(|e| format!("cannot inspect {label} {}: {e}", path.display()))?;
        if meta.file_type().is_symlink() {
            return Err(format!("{label} path traverses a symbolic link: {}", path.display()));
        }
        if index + 1 < components.len() && !meta.is_dir() {
            return Err(format!("{label} parent is not a directory: {}", path.display()));
        }
        if index + 1 == components.len() && !meta.is_file() {
            return Err(format!("{label} is not a regular file: {}", path.display()));
        }
    }
    Ok(path)
}

fn check_output_available(root: &Path, relative: &str) -> Result<(), String> {
    let relative = validate_manifest_path(relative)?;
    let components: Vec<_> = relative.components().collect();
    let mut current = root.to_path_buf();
    let mut missing_parent = false;
    for (index, component) in components.iter().enumerate() {
        current.push(component.as_os_str());
        if missing_parent { continue; }
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => return Err(format!("staging path traverses symlink: {}", current.display())),
            Ok(meta) if index + 1 < components.len() && !meta.is_dir() => return Err(format!("staging parent is not a directory: {}", current.display())),
            Ok(_) if index + 1 == components.len() => return Err(format!("staging output already exists: {}", current.display())),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => missing_parent = true,
            Err(e) => return Err(format!("cannot inspect staging output path {}: {e}", current.display())),
        }
    }
    Ok(())
}

fn ensure_output_parent(root: &Path, relative: &str) -> Result<PathBuf, String> {
    let relative = validate_manifest_path(relative)?;
    let components: Vec<_> = relative.components().collect();
    let mut current = root.to_path_buf();
    for component in components.iter().take(components.len().saturating_sub(1)) {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => return Err(format!("staging path traverses symlink: {}", current.display())),
            Ok(meta) if !meta.is_dir() => return Err(format!("staging parent is not a directory: {}", current.display())),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir(&current)
                .map_err(|e| format!("cannot create staging directory {}: {e}", current.display()))?,
            Err(e) => return Err(format!("cannot inspect staging directory {}: {e}", current.display())),
        }
    }
    let destination = root.join(relative);
    match fs::symlink_metadata(&destination) {
        Ok(_) => return Err(format!("staging output already exists: {}", destination.display())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("cannot inspect staging output {}: {e}", destination.display())),
    }
    Ok(destination)
}

fn allocate_temp(destination: &Path) -> Result<(PathBuf, File), String> {
    for _ in 0..128 {
        let sequence = OUTPUT_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = destination.with_file_name(format!(
            ".{}.ferrum-delta-{}-{sequence}",
            destination.file_name().unwrap_or_default().to_string_lossy(),
            std::process::id()
        ));
        match OpenOptions::new().write(true).read(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("cannot create staged delta output {}: {e}", path.display())),
        }
    }
    Err(format!("cannot allocate temporary output beside {}", destination.display()))
}

fn hash_output(path: &Path) -> Result<(u64, String), String> {
    use sha2::{Digest, Sha256};
    let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if meta.file_type().is_symlink() || !meta.is_file() { return Err("delta output is not a regular file".into()); }
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer).map_err(|e| e.to_string())?;
        if count == 0 { break; }
        hash.update(&buffer[..count]);
    }
    Ok((meta.len(), format!("{:x}", hash.finalize())))
}

/// Result of a package-mode MilanDelta operation. The manifest hashes describe
/// the decompressed package stream; output_size/output_sha256 describe the
/// serialized on-disk package written into staging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageDeltaResult {
    pub filename: String,
    pub output_size: u64,
    pub output_sha256: String,
    pub decompressed_size: u64,
    pub decompressed_sha256: String,
    pub source_origin: crate::source::VanillaSourceOrigin,
    pub marker_bytes_stripped: u64,
}

/// Execute a mixed raw/package/TLK MilanDelta set. Package operations are
/// delegated to the supplied LEC-compatible package codec, TLK XML operations
/// use the native LEC-compatible TLK codec, and raw operations retain streaming
/// JPatch. All inputs and destinations are preflighted before staged outputs
/// are published. Manifest hashes for TLK operations describe canonical XML;
/// result output hashes describe the re-encoded compressed TLK file.
pub fn execute_delta_operations_with_package_codec<C: crate::installer::MilanPackageCodec>(
    operations: &[DeltaOperation],
    codec: &C,
    game_root: &Path,
    backup_root: Option<&Path>,
    database: &VanillaDatabase,
    manifest_root: &Path,
    staging_root: &Path,
    extra_unchecked: &[&str],
    mem_marker: &[u8],
) -> Result<Vec<PackageDeltaResult>, String> {
    let stage_meta = fs::symlink_metadata(staging_root).map_err(|e| format!("cannot inspect staging root: {e}"))?;
    if stage_meta.file_type().is_symlink() || !stage_meta.is_dir() {
        return Err("delta staging root must be an existing real directory".into());
    }

    let mut seen = HashSet::new();
    for operation in operations {
        let relative = operation.filename.replace('\\', "/");
        validate_manifest_path(&relative)?;
        if !seen.insert(relative.to_ascii_lowercase()) {
            return Err(format!("duplicate MilanDelta output path: {}", operation.filename));
        }
        if operation.preprocessing.is_some()
            && !Path::new(&relative).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("tlk"))
        {
            return Err(format!("{} declares TLK XML preprocessing but is not a .tlk file", operation.filename));
        }
        validate_manifest_path(&operation.patch_path.to_string_lossy())?;
        checked_file(manifest_root, &operation.patch_path.to_string_lossy(), "MilanDelta patch")?;
        check_output_available(staging_root, &relative)?;
    }

    // Resolve all vanilla sources before any writes, matching upstream planning.
    let mut resolved = Vec::with_capacity(operations.len());
    for operation in operations {
        let source = resolve_vanilla_source(
            game_root, backup_root, &operation.filename, database, extra_unchecked, mem_marker
        )?;
        let patch = checked_file(manifest_root, &operation.patch_path.to_string_lossy(), "MilanDelta patch")?;
        resolved.push((source, patch));
    }

    let mut results = Vec::with_capacity(operations.len());
    for (operation, (source, patch_path)) in operations.iter().zip(resolved) {
        let relative = operation.filename.replace('\\', "/");
        let destination = ensure_output_parent(staging_root, &relative)?;
        let (temporary, mut output) = allocate_temp(&destination)?;
        let package_mode = Path::new(&relative).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("pcc"));
        let applied = (|| -> Result<PackageDeltaResult, String> {
            let mut source_file = BoundedFile::open(&source.path, source.length)?;
            let mut patch = File::open(&patch_path).map_err(|e| format!("cannot open MilanDelta patch {}: {e}", patch_path.display()))?;
            let mut decompressed_size = operation.verification.destination_size;
            let mut decompressed_sha256 = operation.verification.destination_sha256.to_ascii_lowercase();

            if operation.preprocessing == Some(crate::install_plan::DeltaPreprocessing::TlkXmlV1) {
                let tlk_codec = crate::installer::PackageTlkCodecAdapter(codec);
                let encoded = crate::tlk::apply_verified_tlk_delta(
                    &tlk_codec,
                    &mut source_file,
                    &mut patch,
                    &operation.verification,
                )?;
                output.write_all(&encoded)
                    .map_err(|e| format!("cannot write re-encoded TLK {}: {e}", operation.filename))?;
            } else if package_mode {
                let serialized = crate::installer::apply_verified_package_patch(
                    codec, &relative, &mut source_file, &mut patch, &operation.verification, true
                )?;
                output.write_all(&serialized).map_err(|e| format!("cannot write serialized package: {e}"))?;
            } else {
                crate::installer::apply_verified_raw_delta(
                    &mut source_file, &mut patch, &mut output, &operation.verification
                )?;
            }
            output.flush().map_err(|e| e.to_string())?;
            output.sync_all().map_err(|e| e.to_string())?;
            drop(output);
            let (output_size, output_sha256) = hash_output(&temporary)?;
            if operation.preprocessing.is_none() && !package_mode {
                if output_size != operation.verification.destination_size
                    || !output_sha256.eq_ignore_ascii_case(&operation.verification.destination_sha256) {
                    return Err(format!("staged MilanDelta output verification failed for {}", operation.filename));
                }
                decompressed_size = output_size;
                decompressed_sha256 = output_sha256.clone();
            }
            fs::rename(&temporary, &destination)
                .map_err(|e| format!("cannot publish staged MilanDelta output {}: {e}", operation.filename))?;
            Ok(PackageDeltaResult {
                filename: operation.filename.clone(),
                output_size,
                output_sha256,
                decompressed_size,
                decompressed_sha256,
                source_origin: source.origin,
                marker_bytes_stripped: source.marker_bytes_stripped,
            })
        })();
        if applied.is_err() { let _ = fs::remove_file(&temporary); }
        results.push(applied?);
    }
    Ok(results)
}

/// Apply all supported raw MilanDelta operations into an empty transaction
/// staging tree. The vanilla game and optional backup are read-only sources.
/// Every operation is checked for support before the first staged file is made.
pub fn execute_raw_delta_operations(
    operations: &[DeltaOperation],
    game_root: &Path,
    backup_root: Option<&Path>,
    database: &VanillaDatabase,
    manifest_root: &Path,
    staging_root: &Path,
    extra_unchecked: &[&str],
    mem_marker: &[u8],
) -> Result<Vec<RawDeltaResult>, String> {
    let stage_meta = fs::symlink_metadata(staging_root).map_err(|e| format!("cannot inspect staging root: {e}"))?;
    if stage_meta.file_type().is_symlink() || !stage_meta.is_dir() {
        return Err("delta staging root must be an existing real directory".into());
    }

    let mut seen = HashSet::new();
    for operation in operations {
        let relative = operation.filename.replace('\\', "/");
        validate_manifest_path(&relative)?;
        let key = relative.to_ascii_lowercase();
        if !seen.insert(key) { return Err(format!("duplicate MilanDelta output path: {}", operation.filename)); }
        if operation.preprocessing.is_some() {
            return Err(format!("{} requires TLK XML preprocessing and cannot run in the raw executor", operation.filename));
        }
        if Path::new(&relative).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("pcc")) {
            return Err(format!("{} requires the LEC Unreal package codec", operation.filename));
        }
        validate_manifest_path(&operation.patch_path.to_string_lossy())?;
        checked_file(manifest_root, &operation.patch_path.to_string_lossy(), "MilanDelta patch")?;
        check_output_available(staging_root, &relative)?;
    }

    // Resolve and verify every source and patch before creating the first output.
    // This mirrors the upstream install-plan preflight and prevents a later
    // missing/modified source from leaving a partially executed operation set.
    let mut resolved_inputs = Vec::with_capacity(operations.len());
    for operation in operations {
        let source = resolve_vanilla_source(
            game_root, backup_root, &operation.filename, database, extra_unchecked, mem_marker
        )?;
        let patch_path = checked_file(manifest_root, &operation.patch_path.to_string_lossy(), "MilanDelta patch")?;
        resolved_inputs.push((source, patch_path));
    }

    let mut results = Vec::with_capacity(operations.len());
    for (operation, (source, patch_path)) in operations.iter().zip(resolved_inputs) {
        let relative = operation.filename.replace('\\', "/");
        let destination = ensure_output_parent(staging_root, &relative)?;
        let (temporary, mut output) = allocate_temp(&destination)?;
        let applied = (|| -> Result<(), String> {
            let mut source_file = BoundedFile::open(&source.path, source.length)?;
            let mut patch = File::open(&patch_path).map_err(|e| format!("cannot open delta patch {}: {e}", patch_path.display()))?;
            apply_verified_raw_delta(&mut source_file, &mut patch, &mut output, &operation.verification)?;
            output.flush().map_err(|e| e.to_string())?;
            output.sync_all().map_err(|e| e.to_string())?;
            drop(output);
            let (size, sha256) = hash_output(&temporary)?;
            if size != operation.verification.destination_size
                || !sha256.eq_ignore_ascii_case(&operation.verification.destination_sha256) {
                return Err(format!("staged MilanDelta output verification failed for {}", operation.filename));
            }
            fs::rename(&temporary, &destination)
                .map_err(|e| format!("cannot publish staged delta {}: {e}", operation.filename))?;
            Ok(())
        })();
        if applied.is_err() { let _ = fs::remove_file(&temporary); }
        applied?;
        results.push(RawDeltaResult {
            filename: operation.filename.clone(),
            size: operation.verification.destination_size,
            sha256: operation.verification.destination_sha256.to_ascii_lowercase(),
            source_origin: source.origin,
            marker_bytes_stripped: source.marker_bytes_stripped,
        });
    }
    Ok(results)
}

#[cfg(test)]
mod package_executor_tests {
    use super::*;
    use crate::{install_plan::DeltaOperation, installer::{DeltaVerification, MilanPackageCodec}, source::{VanillaFileRecord, VanillaDatabase}};
    use md5::{Digest as Md5Digest, Md5};
    use sha2::{Digest, Sha256};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct IdentityCodec;
    impl MilanPackageCodec for IdentityCodec {
        fn decompress_package(&self, _path: &str, bytes: &[u8]) -> Result<Vec<u8>, String> {
            Ok(bytes.to_vec())
        }
        fn serialize_package(&self, _path: &str, bytes: &[u8], compress: bool) -> Result<Vec<u8>, String> {
            if !compress { return Err("Project Milan package deltas must be re-saved compressed".into()); }
            Ok(bytes.to_vec())
        }
    }

    #[test]
    fn executes_tlk_xml_delta_through_native_codec_and_stages_compressed_tlk() {
        use crate::tlk::{LecTlkCodec, MilanTlkDecoder, MilanTlkEncoder, TlkXmlEntry};

        let nonce=SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root=std::env::temp_dir().join(format!("ferrum-tlk-delta-{}-{nonce}",std::process::id()));
        let game=root.join("game"); let payload=root.join("payload"); let stage=root.join("stage");
        fs::create_dir_all(game.join("BioGame")).unwrap();
        fs::create_dir_all(payload.join("patches")).unwrap();
        fs::create_dir_all(&stage).unwrap();

        let tlk_codec=LecTlkCodec;
        let source_entries=vec![TlkXmlEntry{id:42,text:"Before".into()}];
        let destination_entries=vec![TlkXmlEntry{id:42,text:"After".into()}];
        let source_tlk=tlk_codec.encode_tlk(&source_entries).unwrap();
        let source_xml=crate::tlk::serialize_tlk_xml_v1(&source_entries);
        let destination_xml=crate::tlk::serialize_tlk_xml_v1(&destination_entries);
        assert!(source_xml.len() < 252, "fixture must fit the single-byte JPatch length form");

        // Delete the complete canonical source XML, then insert the destination XML.
        let mut patch=vec![0xA7,0xA4,(source_xml.len()-1) as u8,0xA7,0xA5];
        patch.extend_from_slice(&destination_xml);
        fs::write(game.join("BioGame/test.tlk"),&source_tlk).unwrap();
        fs::write(payload.join("patches/test.jpd"),patch).unwrap();

        let mut md5=Md5::new(); md5.update(&source_tlk);
        let mut db=VanillaDatabase::default();
        db.insert("BioGame/test.tlk",VanillaFileRecord{
            size:source_tlk.len() as u64,md5:format!("{:x}",md5.finalize())
        }).unwrap();
        let operation=DeltaOperation{
            filename:"BioGame/test.tlk".into(),
            patch_path:"patches/test.jpd".into(),
            preprocessing:Some(crate::install_plan::DeltaPreprocessing::TlkXmlV1),
            verification:DeltaVerification{
                source_size:source_xml.len() as u64,
                source_sha256:format!("{:x}",Sha256::digest(&source_xml)),
                destination_size:destination_xml.len() as u64,
                destination_sha256:format!("{:x}",Sha256::digest(&destination_xml)),
            },
        };

        let result=execute_delta_operations_with_package_codec(
            &[operation],&IdentityCodec,&game,None,&db,&payload,&stage,&[],b""
        ).unwrap();
        let staged=fs::read(stage.join("BioGame/test.tlk")).unwrap();
        assert_eq!(tlk_codec.decode_tlk(&staged).unwrap(),destination_entries);
        assert_eq!(fs::read(game.join("BioGame/test.tlk")).unwrap(),source_tlk);
        assert_eq!(result[0].decompressed_size,destination_xml.len() as u64);
        assert_eq!(result[0].decompressed_sha256,format!("{:x}",Sha256::digest(&destination_xml)));
        assert_eq!(result[0].output_size,staged.len() as u64);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn executes_package_delta_through_codec_and_stages_serialized_result() {
        let nonce=SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root=std::env::temp_dir().join(format!("ferrum-package-delta-{}-{nonce}",std::process::id()));
        let game=root.join("game"); let payload=root.join("payload"); let stage=root.join("stage");
        fs::create_dir_all(game.join("BioGame")).unwrap();
        fs::create_dir_all(payload.join("patches")).unwrap();
        fs::create_dir_all(&stage).unwrap();
        fs::write(game.join("BioGame/test.pcc"),b"abc").unwrap();
        fs::write(payload.join("patches/test.jpd"),[0xA7,0xA6,b'x',b'y',b'z']).unwrap();

        let mut md5=Md5::new(); md5.update(b"abc");
        let mut db=VanillaDatabase::default();
        db.insert("BioGame/test.pcc",VanillaFileRecord{size:3,md5:format!("{:x}",md5.finalize())}).unwrap();
        let operation=DeltaOperation{
            filename:"BioGame/test.pcc".into(),
            patch_path:"patches/test.jpd".into(),
            preprocessing:None,
            verification:DeltaVerification{
                source_size:3,source_sha256:format!("{:x}",Sha256::digest(b"abc")),
                destination_size:3,destination_sha256:format!("{:x}",Sha256::digest(b"xyz")),
            },
        };
        let result=execute_delta_operations_with_package_codec(
            &[operation],&IdentityCodec,&game,None,&db,&payload,&stage,&[],b""
        ).unwrap();
        assert_eq!(fs::read(stage.join("BioGame/test.pcc")).unwrap(),b"xyz");
        assert_eq!(fs::read(game.join("BioGame/test.pcc")).unwrap(),b"abc");
        assert_eq!(result[0].decompressed_size,3);
        assert_eq!(result[0].decompressed_sha256,format!("{:x}",Sha256::digest(b"xyz")));
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{install_plan::{DeltaOperation, DeltaPreprocessing}, installer::DeltaVerification, source::{VanillaFileRecord, VanillaDatabase}};
    use md5::{Digest as Md5Digest, Md5};
    use sha2::{Digest, Sha256};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn root(label: &str) -> PathBuf {
        let n = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir().join(format!("ferrum-raw-exec-{label}-{}-{n}", std::process::id()))
    }
    fn db_with(path: &str, bytes: &[u8]) -> VanillaDatabase {
        let mut h=Md5::new(); h.update(bytes);
        let mut db=VanillaDatabase::default();
        db.insert(path, VanillaFileRecord { size: bytes.len() as u64, md5: format!("{:x}",h.finalize()) }).unwrap();
        db
    }
    fn operation(path: &str, source: &[u8], destination: &[u8]) -> DeltaOperation {
        DeltaOperation {
            filename:path.into(), patch_path:"patches/test.jpd".into(), preprocessing:None,
            verification:DeltaVerification {
                source_size:source.len() as u64, source_sha256:format!("{:x}",Sha256::digest(source)),
                destination_size:destination.len() as u64, destination_sha256:format!("{:x}",Sha256::digest(destination)),
            }
        }
    }

    #[test]
    fn executes_verified_raw_delta_and_respects_mem_marker_boundary() {
        let root=root("ok"); let game=root.join("game"); let payload=root.join("payload"); let stage=root.join("stage");
        fs::create_dir_all(game.join("BioGame")).unwrap(); fs::create_dir_all(payload.join("patches")).unwrap(); fs::create_dir_all(&stage).unwrap();
        let mut vanilla=b"abc".to_vec(); vanilla.extend_from_slice(b"MEM!");
        fs::write(game.join("BioGame/test.bin"),vanilla).unwrap();
        fs::write(payload.join("patches/test.jpd"),[0xA7,0xA6,b'x',b'y',b'z']).unwrap();
        let op=operation("BioGame/test.bin",b"abc",b"xyz");
        let result=execute_raw_delta_operations(&[op],&game,None,&db_with("BioGame/test.bin",b"abc"),&payload,&stage,&[],b"MEM!").unwrap();
        assert_eq!(fs::read(stage.join("BioGame/test.bin")).unwrap(),b"xyz");
        assert_eq!(result[0].marker_bytes_stripped,4);
        assert_eq!(fs::read(game.join("BioGame/test.bin")).unwrap(),b"abcMEM!");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn resolves_all_vanilla_inputs_before_writing_any_output() {
        let root=root("all-inputs"); let game=root.join("game"); let payload=root.join("payload"); let stage=root.join("stage");
        fs::create_dir_all(game.join("BioGame")).unwrap(); fs::create_dir_all(payload.join("patches")).unwrap(); fs::create_dir_all(&stage).unwrap();
        fs::write(game.join("BioGame/present.bin"),b"abc").unwrap();
        fs::write(payload.join("patches/test.jpd"),[0xA7,0xA6,b'x',b'y',b'z']).unwrap();
        let ops=vec![
            operation("BioGame/present.bin",b"abc",b"xyz"),
            operation("BioGame/missing.bin",b"abc",b"xyz"),
        ];
        assert!(execute_raw_delta_operations(&ops,&game,None,&db_with("BioGame/present.bin",b"abc"),&payload,&stage,&[],b"").is_err());
        assert_eq!(fs::read_dir(&stage).unwrap().count(),0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn refuses_unsupported_tlk_before_writing_anything() {
        let root=root("tlk"); let game=root.join("game"); let payload=root.join("payload"); let stage=root.join("stage");
        fs::create_dir_all(&game).unwrap(); fs::create_dir_all(&payload).unwrap(); fs::create_dir_all(&stage).unwrap();
        let mut op=operation("BioGame/test.tlk",b"a",b"b"); op.preprocessing=Some(DeltaPreprocessing::TlkXmlV1);
        assert!(execute_raw_delta_operations(&[op],&game,None,&VanillaDatabase::default(),&payload,&stage,&[],b"").is_err());
        assert_eq!(fs::read_dir(&stage).unwrap().count(),0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn refuses_package_operations_before_staging() {
        let root=root("pcc"); let game=root.join("game"); let payload=root.join("payload"); let stage=root.join("stage");
        fs::create_dir_all(&game).unwrap(); fs::create_dir_all(&payload).unwrap(); fs::create_dir_all(&stage).unwrap();
        let op=operation("BioGame/test.pcc",b"a",b"b");
        assert!(execute_raw_delta_operations(&[op],&game,None,&VanillaDatabase::default(),&payload,&stage,&[],b"").is_err());
        assert_eq!(fs::read_dir(&stage).unwrap().count(),0);
        fs::remove_dir_all(root).unwrap();
    }
}
