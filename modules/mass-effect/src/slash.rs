//! Project Milan slash build execution for raw file assembly.
use md5::Md5;
use sha2::{Digest, Sha256};
use std::{fs::{self, File, OpenOptions}, io::{Read, Seek, SeekFrom, Write}, path::{Path, PathBuf}, sync::atomic::{AtomicU64, Ordering}};

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashBuildSource { pub filename: String, pub payload: bool, pub size: u64 }
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashBuildSegment { pub source_index: usize, pub offset: u64, pub length: u64 }
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashBuild {
    pub filename: String,
    pub sources: Vec<SlashBuildSource>,
    pub segments: Vec<SlashBuildSegment>,
    pub destination_size: u64,
    pub destination_sha256: String,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashBuildResult { pub filename: String, pub size: u64, pub sha256: String }

pub fn validate_relative_path(value: &str) -> Result<PathBuf, String> {
    crate::installer::validate_manifest_path(value)
        .map_err(|error| format!("unsafe slash path {value:?}: {error}"))
}

fn checked_path(root: &Path, relative: &str, must_exist: bool) -> Result<PathBuf, String> {
    let relative = validate_relative_path(relative)?;
    let meta = fs::symlink_metadata(root).map_err(|e| format!("cannot inspect root {}: {e}", root.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() { return Err(format!("root is not a real directory: {}", root.display())); }
    let mut current = root.to_path_buf();
    let components: Vec<_> = relative.components().collect();
    for (index, component) in components.iter().enumerate() {
        current.push(component.as_os_str());
        let last = index + 1 == components.len();
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if meta.file_type().is_symlink() { return Err(format!("path traverses a symbolic link: {}", current.display())); }
                if !last && !meta.is_dir() { return Err(format!("path parent is not a directory: {}", current.display())); }
                if last && must_exist && !meta.is_file() { return Err(format!("source is not a regular file: {}", current.display())); }
                if last && !must_exist { return Err(format!("staging destination already exists: {}", current.display())); }
            }
            Err(e) if last && !must_exist && e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot inspect {}: {e}", current.display())),
        }
    }
    Ok(current)
}

/// Resolve a slash-build destination while allowing an existing regular
/// file to be replaced. Project Milan post-install builds can intentionally
/// replace files that ModInstaller has just installed.
fn checked_replaceable_output(root: &Path, relative: &str) -> Result<PathBuf, String> {
    let relative = validate_relative_path(relative)?;
    let meta = fs::symlink_metadata(root)
        .map_err(|e| format!("cannot inspect root {}: {e}", root.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(format!("root is not a real directory: {}", root.display()));
    }
    let components: Vec<_> = relative.components().collect();
    let mut current = root.to_path_buf();
    for (index, component) in components.iter().enumerate() {
        current.push(component.as_os_str());
        let last = index + 1 == components.len();
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!("slash output traverses a symbolic link: {}", current.display()));
            }
            Ok(meta) if !last && !meta.is_dir() => {
                return Err(format!("slash output parent is not a directory: {}", current.display()));
            }
            Ok(meta) if last && !meta.is_file() => {
                return Err(format!("slash output destination is not a regular file: {}", current.display()));
            }
            Ok(_) => {}
            Err(error) if last && error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("cannot inspect slash output {}: {error}", current.display())),
        }
    }
    Ok(current)
}

fn ensure_parent_directories(root: &Path, relative: &str) -> Result<(), String> {
    let relative = validate_relative_path(relative)?;
    let components: Vec<_> = relative.components().collect();
    let mut current = root.to_path_buf();
    for component in components.iter().take(components.len().saturating_sub(1)) {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => return Err(format!("staging path traverses a symbolic link: {}", current.display())),
            Ok(meta) if !meta.is_dir() => return Err(format!("staging parent is not a directory: {}", current.display())),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => fs::create_dir(&current).map_err(|e| format!("cannot create staging directory {}: {e}", current.display()))?,
            Err(e) => return Err(format!("cannot inspect staging directory {}: {e}", current.display())),
        }
    }
    Ok(())
}



fn create_temporary_output(destination: &Path, label: &str) -> Result<(PathBuf, File), String> {
    for _ in 0..128 {
        let sequence = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let temp = destination.with_file_name(format!(
            ".{}.ferrum-{}-{}-{}",
            destination.file_name().unwrap_or_default().to_string_lossy(),
            label,
            std::process::id(),
            sequence
        ));
        match OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(file) => return Ok((temp, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("cannot create temporary output {}: {error}", temp.display())),
        }
    }
    Err(format!("could not allocate a unique temporary output beside {}", destination.display()))
}

fn hash_file(path: &Path) -> Result<(u64, String), String> {
    let mut file = File::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 65536];
    loop {
        let n = file.read(&mut buffer).map_err(|e| format!("cannot hash {}: {e}", path.display()))?;
        if n == 0 { break; }
        hasher.update(&buffer[..n]);
    }
    Ok((size, format!("{:x}", hasher.finalize())))
}
fn valid_sha256(value: &str) -> bool { value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit()) }

/// Assemble raw slash builds into an existing staging root. Payload sources
/// come from payload_root; all other sources come from game_root. Game files
/// are read-only. Each output is verified before atomic publication in staging.
pub fn execute_raw_builds(builds: &[SlashBuild], payload_root: &Path, game_root: &Path, staging_root: &Path) -> Result<Vec<SlashBuildResult>, String> {
    execute_raw_builds_with_source_roots(builds, payload_root, game_root, staging_root, None, None)
}

/// Assemble post-install builds using ModInstaller outputs from staging and
/// vanilla source files from the read-only LE3 root. Payload segments continue
/// to come from the signed slash payload directory.
pub fn execute_scheduled_raw_builds(
    builds: &[SlashBuild],
    payload_root: &Path,
    vanilla_root: &Path,
    staging_source_paths: &std::collections::HashSet<String>,
    staging_root: &Path,
) -> Result<Vec<SlashBuildResult>, String> {
    execute_raw_builds_with_source_roots(
        builds, payload_root, vanilla_root, staging_root, Some(staging_source_paths), None,
    )
}

/// A source file resolved by the MD5T/backup resolver. Its effective size
/// excludes a verified trailing MEM marker when one was stripped logically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashVanillaSource {
    pub root: std::path::PathBuf,
    pub path: std::path::PathBuf,
    pub effective_size: u64,
    /// Accepted MD5T hashes for the effective source bytes; empty for
    /// unchecked files and TFC/AFC sources absent from MD5T.
    pub expected_md5s: Vec<String>,
}

/// Execute post-install builds using the exact source roots selected by
/// CopyManifest resolution, including backup fallback and bounded MEM files.
pub fn execute_scheduled_raw_builds_with_sources(
    builds: &[SlashBuild],
    payload_root: &Path,
    mod_output_paths: &std::collections::HashSet<String>,
    vanilla_sources: &std::collections::HashMap<String, SlashVanillaSource>,
    staging_root: &Path,
) -> Result<Vec<SlashBuildResult>, String> {
    execute_raw_builds_with_source_roots(
        builds, payload_root, staging_root, staging_root,
        Some(mod_output_paths), Some(vanilla_sources),
    )
}

fn verify_resolved_vanilla_source(
    path: &Path,
    effective_size: u64,
    expected_md5s: &[String],
) -> Result<(), String> {
    if expected_md5s.is_empty() { return Ok(()); }
    let mut file = File::open(path).map_err(|e| format!("cannot open resolved vanilla source: {e}"))?;
    let mut hasher = Md5::new();
    let mut remaining = effective_size;
    let mut buffer = [0u8; 64 * 1024];
    while remaining > 0 {
        let count = remaining.min(buffer.len() as u64) as usize;
        file.read_exact(&mut buffer[..count])
            .map_err(|e| format!("cannot read resolved vanilla source for MD5T verification: {e}"))?;
        hasher.update(&buffer[..count]);
        remaining -= count as u64;
    }
    let actual = format!("{:x}", hasher.finalize());
    if !expected_md5s.iter().any(|expected| expected.eq_ignore_ascii_case(&actual)) {
        return Err(format!("resolved vanilla source MD5T mismatch: {actual}"));
    }
    Ok(())
}

fn execute_raw_builds_with_source_roots(
    builds: &[SlashBuild],
    payload_root: &Path,
    game_root: &Path,
    staging_root: &Path,
    staging_source_paths: Option<&std::collections::HashSet<String>>,
    vanilla_source_overrides: Option<&std::collections::HashMap<String, SlashVanillaSource>>,
) -> Result<Vec<SlashBuildResult>, String> {
    let meta = fs::symlink_metadata(staging_root).map_err(|e| format!("cannot inspect staging root: {e}"))?;
    if meta.file_type().is_symlink() || !meta.is_dir() { return Err("staging root must be an existing real directory".into()); }
    let mut results = Vec::with_capacity(builds.len());
    for build in builds {
        let mut verified_vanilla_sources = std::collections::HashSet::new();
        if !valid_sha256(&build.destination_sha256) { return Err(format!("slash build {} has invalid SHA-256", build.filename)); }
        if build.sources.is_empty() || build.segments.is_empty() { return Err(format!("slash build {} has no sources or segments", build.filename)); }
        let mut total = 0u64;
        for segment in &build.segments {
            let source = build.sources.get(segment.source_index).ok_or_else(|| format!("slash build {} references missing source", build.filename))?;
            if segment.length == 0 { return Err(format!("slash build {} contains an empty segment", build.filename)); }
            let end = segment.offset.checked_add(segment.length).ok_or_else(|| "slash segment range overflows".to_string())?;
            if end > source.size { return Err(format!("slash build {} segment exceeds declared source size", build.filename)); }
            total = total.checked_add(segment.length).ok_or_else(|| "slash output size overflows".to_string())?;
        }
        if total != build.destination_size { return Err(format!("slash build {} segment lengths do not match destination size", build.filename)); }

        ensure_parent_directories(staging_root, &build.filename)?;
        let destination = checked_replaceable_output(staging_root, &build.filename)?;
        let (temp, mut output) = create_temporary_output(&destination, "build")?;

        let outcome = (|| -> Result<SlashBuildResult, String> {
            for segment in &build.segments {
                let source = &build.sources[segment.source_index];
                let source_key = source.filename.replace('\\', "/").to_ascii_lowercase();
                let (path, allow_trailing_bytes) = if source.payload {
                    (checked_path(payload_root, &source.filename, true)?, false)
                } else if staging_source_paths.is_some_and(|paths| paths.contains(&source_key)) {
                    (checked_path(staging_root, &source.filename, true)?, false)
                } else if let Some(resolved) = vanilla_source_overrides.and_then(|sources| sources.get(&source_key)) {
                    if resolved.effective_size != source.size {
                        return Err(format!("slash source {} effective size differs from its resolved vanilla size", source.filename));
                    }
                    let relative = resolved.path.to_string_lossy();
                    let path = checked_path(&resolved.root, &relative, true)?;
                    let verification_key = format!("{}|{}|{}", resolved.root.display(), relative, resolved.effective_size);
                    if verified_vanilla_sources.insert(verification_key) {
                        verify_resolved_vanilla_source(&path, resolved.effective_size, &resolved.expected_md5s)?;
                    }
                    (path, true)
                } else if vanilla_source_overrides.is_some() {
                    return Err(format!("slash source {} has no resolved vanilla source mapping", source.filename));
                } else {
                    (checked_path(game_root, &source.filename, true)?, false)
                };
                let metadata = fs::metadata(&path).map_err(|e| e.to_string())?;
                if (allow_trailing_bytes && metadata.len() < source.size)
                    || (!allow_trailing_bytes && metadata.len() != source.size)
                {
                    return Err(format!("slash source {} size mismatch", source.filename));
                }
                let mut input = File::open(&path).map_err(|e| format!("cannot open slash source: {e}"))?;
                input.seek(SeekFrom::Start(segment.offset)).map_err(|e| e.to_string())?;
                let mut remaining = segment.length;
                let mut buffer = [0u8; 65536];
                while remaining > 0 {
                    let count = remaining.min(buffer.len() as u64) as usize;
                    input.read_exact(&mut buffer[..count]).map_err(|e| format!("cannot read slash source {}: {e}", source.filename))?;
                    output.write_all(&buffer[..count]).map_err(|e| e.to_string())?;
                    remaining -= count as u64;
                }
            }
            output.flush().map_err(|e| e.to_string())?;
            output.sync_all().map_err(|e| e.to_string())?;
            drop(output);
            let (size, hash) = hash_file(&temp)?;
            if size != build.destination_size { return Err(format!("slash build {} output size mismatch", build.filename)); }
            if !hash.eq_ignore_ascii_case(&build.destination_sha256) { return Err(format!("slash build {} output SHA-256 mismatch", build.filename)); }
            fs::rename(&temp, &destination).map_err(|e| format!("cannot publish staged build: {e}"))?;
            Ok(SlashBuildResult { filename: build.filename.clone(), size, sha256: hash })
        })();
        if outcome.is_err() { let _ = fs::remove_file(&temp); }
        results.push(outcome?);
    }
    Ok(results)
}



/// A raw-mode slash patch. Package-mode patches must use the Unreal package
/// decompression/re-save handler and are intentionally not accepted here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashRawPatch {
    pub filename: String,
    pub delta: String,
    pub source_file_size: u64,
    pub source_file_sha256: String,
    pub source_size: u64,
    pub source_sha256: String,
    pub destination_size: u64,
    pub destination_sha256: String,
}

/// A slash deletion, checked against the expected pre-deletion file size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashDeletion {
    pub filename: String,
    pub expected_size: u64,
}

/// One signed expected file in the final LMP game tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashFinalFile {
    pub filename: String,
    pub size: u64,
    pub sha256: String,
}

fn digest_hex(hasher: Sha256) -> String { format!("{:x}", hasher.finalize()) }

fn hash_regular_file(path: &Path) -> Result<(u64, String), String> {
    let meta = fs::symlink_metadata(path).map_err(|e| format!("cannot inspect {}: {e}", path.display()))?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(format!("expected a regular file: {}", path.display()));
    }
    let mut file = File::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 65536];
    loop {
        let count = file.read(&mut buffer).map_err(|e| format!("cannot hash {}: {e}", path.display()))?;
        if count == 0 { break; }
        hasher.update(&buffer[..count]);
    }
    Ok((meta.len(), digest_hex(hasher)))
}

/// Apply raw slash patches to files read from game_root, publishing verified
/// outputs into staging_root. This never writes to game_root.
pub fn execute_raw_patches(
    patches: &[SlashRawPatch],
    payload_root: &Path,
    game_root: &Path,
    staging_root: &Path,
) -> Result<Vec<SlashBuildResult>, String> {
    let stage_meta = fs::symlink_metadata(staging_root).map_err(|e| format!("cannot inspect staging root: {e}"))?;
    if stage_meta.file_type().is_symlink() || !stage_meta.is_dir() {
        return Err("staging root must be an existing real directory".into());
    }
    let mut results = Vec::with_capacity(patches.len());
    for patch in patches {
        if !valid_sha256(&patch.source_file_sha256) || !valid_sha256(&patch.source_sha256)
            || !valid_sha256(&patch.destination_sha256) {
            return Err(format!("slash patch {} has malformed SHA-256 metadata", patch.filename));
        }
        let source_path = checked_path(game_root, &patch.filename, true)?;
        let (disk_size, disk_hash) = hash_regular_file(&source_path)?;
        if disk_size != patch.source_file_size || !disk_hash.eq_ignore_ascii_case(&patch.source_file_sha256) {
            return Err(format!("slash patch source-file verification failed for {}", patch.filename));
        }
        if disk_size != patch.source_size || !disk_hash.eq_ignore_ascii_case(&patch.source_sha256) {
            return Err(format!("raw slash patch input verification failed for {}", patch.filename));
        }

        let delta_path = checked_path(payload_root, &patch.delta, true)?;
        ensure_parent_directories(staging_root, &patch.filename)?;
        // The upstream installer stages patched packages inside the transaction
        // tree and replaces their prior staged copy only after verification.
        let destination = if game_root == staging_root {
            source_path.clone()
        } else {
            checked_path(staging_root, &patch.filename, false)?
        };
        let (temp, mut output) = create_temporary_output(&destination, "patch")?;
        let result = (|| -> Result<SlashBuildResult, String> {
            let mut source = File::open(&source_path).map_err(|e| format!("cannot open slash source: {e}"))?;
            let mut delta = File::open(&delta_path).map_err(|e| format!("cannot open slash delta: {e}"))?;
            crate::jpatch::apply_jpatch(&mut source, &mut delta, &mut output)?;
            output.flush().map_err(|e| e.to_string())?;
            output.sync_all().map_err(|e| e.to_string())?;
            drop(output);
            let (size, hash) = hash_regular_file(&temp)?;
            if size != patch.destination_size { return Err(format!("slash patch destination size mismatch: expected {}, found {size}", patch.destination_size)); }
            if !hash.eq_ignore_ascii_case(&patch.destination_sha256) { return Err("slash patch destination SHA-256 mismatch".into()); }
            fs::rename(&temp, &destination).map_err(|e| format!("cannot publish staged slash patch: {e}"))?;
            Ok(SlashBuildResult { filename: patch.filename.clone(), size, sha256: hash })
        })();
        if result.is_err() { let _ = fs::remove_file(&temp); }
        results.push(result?);
    }
    Ok(results)
}

/// Apply slash deletions only inside the staged LMP tree. Every deletion is
/// checked against the signed expected size before the file is removed.
pub fn apply_slash_deletions(deletions: &[SlashDeletion], staging_root: &Path) -> Result<(), String> {
    let root_meta = fs::symlink_metadata(staging_root).map_err(|e| format!("cannot inspect staging root: {e}"))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err("staging root must be an existing real directory".into());
    }
    for deletion in deletions {
        let path = checked_path(staging_root, &deletion.filename, true)?;
        let meta = fs::symlink_metadata(&path).map_err(|e| format!("cannot inspect deletion target {}: {e}", deletion.filename))?;
        if !meta.is_file() || meta.file_type().is_symlink() {
            return Err(format!("slash deletion target is not a regular file: {}", deletion.filename));
        }
        if meta.len() != deletion.expected_size {
            return Err(format!("slash deletion size mismatch for {}: expected {}, found {}", deletion.filename, deletion.expected_size, meta.len()));
        }
        fs::remove_file(&path).map_err(|e| format!("cannot delete staged slash file {}: {e}", deletion.filename))?;
    }
    Ok(())
}

/// Verify the signed final-file inventory after all builds, patches, deletions,
/// and later installer steps (such as AutoTOC and Bink bypass) have completed.
pub fn verify_slash_final_files(files: &[SlashFinalFile], game_root: &Path) -> Result<Vec<SlashBuildResult>, String> {
    let mut seen = std::collections::HashSet::new();
    let mut results = Vec::with_capacity(files.len());
    for expected in files {
        let key = expected.filename.replace('\\', "/").to_ascii_lowercase();
        if !seen.insert(key) { return Err(format!("duplicate final-file entry: {}", expected.filename)); }
        if !valid_sha256(&expected.sha256) || expected.size == 0 {
            return Err(format!("invalid final-file metadata for {}", expected.filename));
        }
        let path = checked_path(game_root, &expected.filename, true)?;
        let (size, hash) = hash_regular_file(&path)?;
        if size != expected.size { return Err(format!("final-file size mismatch for {}: expected {}, found {size}", expected.filename, expected.size)); }
        if !hash.eq_ignore_ascii_case(&expected.sha256) { return Err(format!("final-file SHA-256 mismatch for {}", expected.filename)); }
        results.push(SlashBuildResult { filename: expected.filename.clone(), size, sha256: hash });
    }
    Ok(results)
}

fn verify_optional_final_md5(
    files: &[crate::install_plan::FinalFileExpectation],
    root: &Path,
) -> Result<(), String> {
    for file in files {
        let Some(expected) = &file.md5 else { continue; };
        if expected.len() != 32 || !expected.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(format!("invalid final-file MD5 metadata for {}", file.filename));
        }
        let path = checked_path(root, &file.filename, true)?;
        let mut input = File::open(&path).map_err(|e| format!("cannot open final file for MD5 verification: {e}"))?;
        let mut hasher = Md5::new();
        let mut buffer = [0u8; 65536];
        loop {
            let count = input.read(&mut buffer).map_err(|e| format!("cannot hash final file {}: {e}", file.filename))?;
            if count == 0 { break; }
            hasher.update(&buffer[..count]);
        }
        let actual = format!("{:x}", hasher.finalize());
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(format!("final-file MD5 mismatch for {}", file.filename));
        }
    }
    Ok(())
}

/// Execute typed Milan slash operations with an LEC-compatible package codec.
/// Package patches follow upstream PatchPackage semantics: verify the on-disk
/// source, decompress, verify and patch the decompressed stream, then re-save
/// through the codec using the manifest's compressed flag.
pub fn execute_supported_slash_operations_with_package_codec<C: crate::installer::MilanPackageCodec>(
    operations: &[crate::install_plan::SlashOperation],
    final_files: &[crate::install_plan::FinalFileExpectation],
    codec: &C,
    payload_root: &Path,
    staging_root: &Path,
) -> Result<Vec<SlashBuildResult>, String> {
    let mut builds = Vec::new();
    let mut raw_patches = Vec::new();
    let mut package_patches = Vec::new();
    let mut deletions = Vec::new();
    let mut outputs = std::collections::HashSet::new();

    // Validate every operation and source before creating any staged output.
    for operation in operations {
        match operation {
            crate::install_plan::SlashOperation::Build(build) => {
                validate_relative_path(&build.filename)?;
                if !outputs.insert(build.filename.to_ascii_lowercase()) {
                    return Err(format!("duplicate slash output: {}", build.filename));
                }
                for source in &build.sources {
                    validate_relative_path(&source.filename)?;
                    let root = if source.is_payload { payload_root } else { staging_root };
                    let path = checked_path(root, &source.filename, true)?;
                    if fs::metadata(&path).map_err(|e| e.to_string())?.len() != source.size {
                        return Err(format!("slash build source size mismatch for {}", source.filename));
                    }
                }
                builds.push(SlashBuild {
                    filename: build.filename.clone(),
                    sources: build.sources.iter().map(|source| SlashBuildSource {
                        filename: source.filename.clone(), payload: source.is_payload, size: source.size,
                    }).collect(),
                    segments: build.segments.iter().map(|segment| SlashBuildSegment {
                        source_index: segment.source_index, offset: segment.offset, length: segment.length,
                    }).collect(),
                    destination_size: build.destination_size,
                    destination_sha256: build.destination_sha256.clone(),
                });
            }
            crate::install_plan::SlashOperation::Patch(patch) => {
                validate_relative_path(&patch.filename)?;
                validate_relative_path(&patch.patch_path.to_string_lossy())?;
                if !outputs.insert(patch.filename.to_ascii_lowercase()) {
                    return Err(format!("duplicate slash output: {}", patch.filename));
                }
                checked_path(staging_root, &patch.filename, true)?;
                checked_path(payload_root, &patch.patch_path.to_string_lossy(), true)?;
                match patch.mode {
                    crate::install_plan::SlashPatchMode::Raw => {
                        if patch.compressed {
                            return Err(format!("raw slash patch {} cannot request package compression", patch.filename));
                        }
                        raw_patches.push(SlashRawPatch {
                            filename: patch.filename.clone(),
                            delta: patch.patch_path.to_string_lossy().into_owned(),
                            source_file_size: patch.source_file_size,
                            source_file_sha256: patch.source_file_sha256.clone(),
                            source_size: patch.verification.source_size,
                            source_sha256: patch.verification.source_sha256.clone(),
                            destination_size: patch.verification.destination_size,
                            destination_sha256: patch.verification.destination_sha256.clone(),
                        });
                    }
                    crate::install_plan::SlashPatchMode::Package => package_patches.push(patch.clone()),
                }
            }
            crate::install_plan::SlashOperation::Delete(deletion) => {
                validate_relative_path(&deletion.filename)?;
                if outputs.contains(&deletion.filename.to_ascii_lowercase()) {
                    return Err(format!("slash path is both written and deleted: {}", deletion.filename));
                }
                deletions.push(SlashDeletion {
                    filename: deletion.filename.clone(), expected_size: deletion.expected_size,
                });
            }
        }
    }
    for file in final_files { validate_relative_path(&file.filename)?; }

    // Upstream operation ordering: assemble, patch, delete, verify final state.
    execute_raw_builds(&builds, payload_root, staging_root, staging_root)?;
    execute_raw_patches(&raw_patches, payload_root, staging_root, staging_root)?;

    for patch in package_patches {
        let source_path = checked_path(staging_root, &patch.filename, true)?;
        let (source_size, source_hash) = hash_regular_file(&source_path)?;
        if source_size != patch.source_file_size
            || !source_hash.eq_ignore_ascii_case(&patch.source_file_sha256) {
            return Err(format!("slash package source-file verification failed for {}", patch.filename));
        }
        let source_bytes = fs::read(&source_path)
            .map_err(|e| format!("cannot read slash package {}: {e}", patch.filename))?;
        let patch_path = checked_path(payload_root, &patch.patch_path.to_string_lossy(), true)?;
        let mut patch_file = File::open(&patch_path)
            .map_err(|e| format!("cannot open slash package patch: {e}"))?;
        let serialized = crate::installer::apply_verified_package_patch(
            codec,
            &patch.filename,
            &mut std::io::Cursor::new(source_bytes),
            &mut patch_file,
            &patch.verification,
            patch.compressed,
        )?;
        let reopened = codec.decompress_package(&patch.filename, &serialized)?;
        let (reopened_size, reopened_hash) = hash_bytes(&reopened);
        if reopened_size != patch.verification.destination_size
            || !reopened_hash.eq_ignore_ascii_case(&patch.verification.destination_sha256) {
            return Err(format!("serialized slash package failed round-trip verification: {}", patch.filename));
        }
        let destination = checked_path(staging_root, &patch.filename, true)?;
        let (temporary, mut output) = create_temporary_output(&destination, "package-patch")?;
        let written = (|| -> Result<(), String> {
            output.write_all(&serialized).map_err(|e| e.to_string())?;
            output.flush().map_err(|e| e.to_string())?;
            output.sync_all().map_err(|e| e.to_string())?;
            drop(output);
            let (size, _hash) = hash_regular_file(&temporary)?;
            if size == 0 { return Err(format!("serialized slash package is empty: {}", patch.filename)); }
            fs::rename(&temporary, &destination)
                .map_err(|e| format!("cannot publish slash package {}: {e}", patch.filename))?;
            Ok(())
        })();
        if written.is_err() { let _ = fs::remove_file(&temporary); }
        written?;
    }

    apply_slash_deletions(&deletions, staging_root)?;
    let expected = final_files.iter().map(|file| SlashFinalFile {
        filename: file.filename.clone(), size: file.size, sha256: file.sha256.clone(),
    }).collect::<Vec<_>>();
    let verified = verify_slash_final_files(&expected, staging_root)?;
    verify_optional_final_md5(final_files, staging_root)?;
    Ok(verified)
}

fn hash_bytes(bytes: &[u8]) -> (u64, String) {
    (bytes.len() as u64, format!("{:x}", Sha256::digest(bytes)))
}

/// Execute the raw-file subset of a typed Milan slash plan inside an existing
/// transaction staging tree. All unsupported package/compressed patch modes
/// are rejected before the first staged file is changed.
pub fn execute_supported_raw_slash_operations(
    operations: &[crate::install_plan::SlashOperation],
    final_files: &[crate::install_plan::FinalFileExpectation],
    payload_root: &Path,
    staging_root: &Path,
) -> Result<Vec<SlashBuildResult>, String> {
    let mut builds = Vec::new();
    let mut patches = Vec::new();
    let mut deletions = Vec::new();

    // Complete capability/path preflight before any output is written.
    for operation in operations {
        match operation {
            crate::install_plan::SlashOperation::Build(build) => {
                validate_relative_path(&build.filename)?;
                for source in &build.sources { validate_relative_path(&source.filename)?; }
                builds.push(SlashBuild {
                    filename: build.filename.clone(),
                    sources: build.sources.iter().map(|source| SlashBuildSource {
                        filename: source.filename.clone(),
                        payload: source.is_payload,
                        size: source.size,
                    }).collect(),
                    segments: build.segments.iter().map(|segment| SlashBuildSegment {
                        source_index: segment.source_index,
                        offset: segment.offset,
                        length: segment.length,
                    }).collect(),
                    destination_size: build.destination_size,
                    destination_sha256: build.destination_sha256.clone(),
                });
            }
            crate::install_plan::SlashOperation::Patch(patch) => {
                if patch.mode != crate::install_plan::SlashPatchMode::Raw || patch.compressed {
                    return Err(format!(
                        "slash patch {} requires the unsupported package or compressed-patch codec",
                        patch.filename
                    ));
                }
                validate_relative_path(&patch.filename)?;
                validate_relative_path(&patch.patch_path.to_string_lossy())?;
                patches.push(SlashRawPatch {
                    filename: patch.filename.clone(),
                    delta: patch.patch_path.to_string_lossy().into_owned(),
                    source_file_size: patch.source_file_size,
                    source_file_sha256: patch.source_file_sha256.clone(),
                    source_size: patch.verification.source_size,
                    source_sha256: patch.verification.source_sha256.clone(),
                    destination_size: patch.verification.destination_size,
                    destination_sha256: patch.verification.destination_sha256.clone(),
                });
            }
            crate::install_plan::SlashOperation::Delete(deletion) => {
                validate_relative_path(&deletion.filename)?;
                deletions.push(SlashDeletion {
                    filename: deletion.filename.clone(),
                    expected_size: deletion.expected_size,
                });
            }
        }
    }
    for file in final_files {
        validate_relative_path(&file.filename)?;
    }

    // At this point all operations are known to be supported. The staging
    // tree is both the source and destination: build outputs feed later builds
    // and patches, while the original LE3 installation remains untouched.
    execute_raw_builds(&builds, payload_root, staging_root, staging_root)?;
    execute_raw_patches(&patches, payload_root, staging_root, staging_root)?;
    apply_slash_deletions(&deletions, staging_root)?;
    let expected = final_files.iter().map(|file| SlashFinalFile {
        filename: file.filename.clone(),
        size: file.size,
        sha256: file.sha256.clone(),
    }).collect::<Vec<_>>();
    let verified = verify_slash_final_files(&expected, staging_root)?;
    verify_optional_final_md5(final_files, staging_root)?;
    Ok(verified)
}

#[cfg(test)]
mod package_slash_tests {
    use super::*;
    use crate::{install_plan::{FinalFileExpectation, SlashOperation, SlashPatchMode, SlashPatchOperation}, installer::{DeltaVerification, MilanPackageCodec}};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct IdentityCodec;
    impl MilanPackageCodec for IdentityCodec {
        fn decompress_package(&self, _path: &str, bytes: &[u8]) -> Result<Vec<u8>, String> { Ok(bytes.to_vec()) }
        fn serialize_package(&self, _path: &str, bytes: &[u8], _compress: bool) -> Result<Vec<u8>, String> { Ok(bytes.to_vec()) }
    }

    #[test]
    fn applies_package_slash_patch_and_verifies_final_file() {
        let nonce=SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root=std::env::temp_dir().join(format!("ferrum-slash-package-{}-{nonce}",std::process::id()));
        let payload=root.join("payload"); let stage=root.join("stage");
        fs::create_dir_all(payload.join("patches")).unwrap();
        fs::create_dir_all(stage.join("BioGame")).unwrap();
        fs::write(stage.join("BioGame/test.pcc"),b"abc").unwrap();
        fs::write(payload.join("patches/test.jpd"),[0xA7,0xA6,b'x',b'y',b'z']).unwrap();
        let operation=SlashOperation::Patch(SlashPatchOperation{
            filename:"BioGame/test.pcc".into(),patch_path:PathBuf::from("patches/test.jpd"),
            mode:SlashPatchMode::Package,compressed:true,source_file_size:3,
            source_file_sha256:format!("{:x}",Sha256::digest(b"abc")),
            verification:DeltaVerification{
                source_size:3,source_sha256:format!("{:x}",Sha256::digest(b"abc")),
                destination_size:3,destination_sha256:format!("{:x}",Sha256::digest(b"xyz")),
            },
        });
        let final_files=vec![FinalFileExpectation{
            filename:"BioGame/test.pcc".into(),size:3,
            sha256:format!("{:x}",Sha256::digest(b"xyz")),md5:None,
        }];
        execute_supported_slash_operations_with_package_codec(
            &[operation],&final_files,&IdentityCodec,&payload,&stage,
        ).unwrap();
        assert_eq!(fs::read(stage.join("BioGame/test.pcc")).unwrap(),b"xyz");
        let bad_md5 = vec![FinalFileExpectation {
            filename:"BioGame/test.pcc".into(), size:3,
            sha256:format!("{:x}",Sha256::digest(b"xyz")), md5:Some("0".repeat(32)),
        }];
        assert!(verify_optional_final_md5(&bad_md5,&stage).is_err());
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    fn root(label: &str) -> PathBuf {
        let n = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        std::env::temp_dir().join(format!("ferrum-slash-{label}-{}-{n}", std::process::id()))
    }
    fn digest(bytes: &[u8]) -> String { format!("{:x}", Sha256::digest(bytes)) }

    #[test]
    fn builds_from_payload_and_game_segments_and_verifies_output() {
        let payload = root("payload"); let game = root("game"); let stage = root("stage");
        fs::create_dir_all(&payload).unwrap(); fs::create_dir_all(&game).unwrap(); fs::create_dir_all(&stage).unwrap();
        fs::write(payload.join("a.bin"), b"abc").unwrap(); fs::write(game.join("b.bin"), b"defg").unwrap();
        let build = SlashBuild {
            filename: "BioGame/test.bin".into(),
            sources: vec![
                SlashBuildSource { filename: "a.bin".into(), payload: true, size: 3 },
                SlashBuildSource { filename: "b.bin".into(), payload: false, size: 4 },
            ],
            segments: vec![
                SlashBuildSegment { source_index: 0, offset: 1, length: 2 },
                SlashBuildSegment { source_index: 1, offset: 0, length: 2 },
            ],
            destination_size: 4, destination_sha256: digest(b"bcde"),
        };
        let results = execute_raw_builds(&[build], &payload, &game, &stage).unwrap();
        assert_eq!(results[0].size, 4);
        assert_eq!(fs::read(stage.join("BioGame/test.bin")).unwrap(), b"bcde");
        fs::remove_dir_all(payload).unwrap(); fs::remove_dir_all(game).unwrap(); fs::remove_dir_all(stage).unwrap();
    }

    #[test]
    fn post_install_build_reads_vanilla_and_modinstaller_sources_from_separate_roots() {
        let payload=root("mixed-build-payload");
        let backup=root("mixed-build-backup");
        let staging=root("mixed-build-staging");
        fs::create_dir_all(&payload).unwrap();
        fs::create_dir_all(backup.join("resolved")).unwrap();
        fs::create_dir_all(staging.join("DLC_MOD")).unwrap();
        fs::create_dir_all(staging.join("BioGame")).unwrap();
        // The source has a verified trailing MEM marker; only its effective
        // four-byte vanilla length is visible to the slash build.
        fs::write(backup.join("resolved/base.bin"),b"baseMEM").unwrap();
        fs::write(staging.join("DLC_MOD/mod.bin"),b"mod!").unwrap();
        fs::write(staging.join("BioGame/combined.bin"),b"old").unwrap();
        let build=SlashBuild{
            filename:"BioGame/combined.bin".into(),
            sources:vec![
                SlashBuildSource{filename:"BioGame/vanilla.bin".into(),payload:false,size:4},
                SlashBuildSource{filename:"DLC_MOD/mod.bin".into(),payload:false,size:4},
            ],
            segments:vec![
                SlashBuildSegment{source_index:0,offset:0,length:4},
                SlashBuildSegment{source_index:1,offset:0,length:4},
            ],
            destination_size:8,
            destination_sha256:digest(b"basemod!"),
        };
        let mod_outputs=["dlc_mod/mod.bin".to_string()].into_iter().collect();
        let vanilla_sources=[(
            "biogame/vanilla.bin".to_string(),
            SlashVanillaSource {
                root: backup.clone(),
                path: std::path::PathBuf::from("resolved/base.bin"),
                effective_size: 4,
                expected_md5s: vec![format!("{:x}", Md5::digest(b"base"))],
            },
        )].into_iter().collect();
        execute_scheduled_raw_builds_with_sources(
            &[build.clone()], &payload, &mod_outputs, &vanilla_sources, &staging,
        ).unwrap();
        assert_eq!(fs::read(staging.join("BioGame/combined.bin")).unwrap(),b"basemod!");
        let wrong_sources=[(
            "biogame/vanilla.bin".to_string(),
            SlashVanillaSource {
                root: backup.clone(),
                path: std::path::PathBuf::from("resolved/base.bin"),
                effective_size: 4,
                expected_md5s: vec![format!("{:x}", Md5::digest(b"evil"))],
            },
        )].into_iter().collect();
        let error = execute_scheduled_raw_builds_with_sources(
            &[build], &payload, &mod_outputs, &wrong_sources, &staging,
        ).unwrap_err();
        assert!(error.contains("MD5T mismatch"));
        fs::remove_dir_all(payload).unwrap();
        fs::remove_dir_all(backup).unwrap();
        fs::remove_dir_all(staging).unwrap();
    }

    #[test]
    fn raw_slash_patch_can_atomically_replace_a_file_inside_staging() {
        let payload=root("raw-in-place-payload");
        let staging=root("raw-in-place-staging");
        fs::create_dir_all(payload.join("patches")).unwrap();
        fs::create_dir_all(staging.join("BioGame")).unwrap();
        fs::write(staging.join("BioGame/input.bin"),b"abc").unwrap();
        fs::write(payload.join("patches/input.jpd"),[0xA7,0xA6,b'x',b'y',b'z']).unwrap();
        let patch=SlashRawPatch{
            filename:"BioGame/input.bin".into(),delta:"patches/input.jpd".into(),
            source_file_size:3,source_file_sha256:digest(b"abc"),
            source_size:3,source_sha256:digest(b"abc"),
            destination_size:3,destination_sha256:digest(b"xyz"),
        };
        execute_raw_patches(&[patch],&payload,&staging,&staging).unwrap();
        assert_eq!(fs::read(staging.join("BioGame/input.bin")).unwrap(),b"xyz");
        fs::remove_dir_all(payload).unwrap();
        fs::remove_dir_all(staging).unwrap();
    }

    #[test]
    fn typed_raw_slash_plan_builds_and_verifies_in_transaction_staging() {
        let payload = root("typed-plan-payload");
        let staging = root("typed-plan-staging");
        fs::create_dir_all(&payload).unwrap();
        fs::create_dir_all(&staging).unwrap();
        fs::write(payload.join("piece.bin"), b"DATA").unwrap();
        let digest = digest(b"DATA");
        let operations = vec![crate::install_plan::SlashOperation::Build(
            crate::install_plan::SlashBuildOperation {
                filename: "BioGame/output.bin".into(),
                sources: vec![crate::install_plan::SlashBuildSource {
                    filename: "piece.bin".into(), is_payload: true, size: 4,
                }],
                segments: vec![crate::install_plan::SlashBuildSegment {
                    source_index: 0, offset: 0, length: 4,
                }],
                destination_size: 4,
                destination_sha256: digest.clone(),
            }
        )];
        let final_files = vec![crate::install_plan::FinalFileExpectation {
            filename: "BioGame/output.bin".into(),
            size: 4,
            sha256: digest.clone(),
            md5: Some(format!("{:x}", Md5::digest(b"DATA"))),
        }];
        let result = execute_supported_raw_slash_operations(
            &operations, &final_files, &payload, &staging,
        ).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(fs::read(staging.join("BioGame/output.bin")).unwrap(), b"DATA");
        let bad_md5 = vec![crate::install_plan::FinalFileExpectation {
            filename: "BioGame/output.bin".into(),
            size: 4,
            sha256: digest,
            md5: Some("0".repeat(32)),
        }];
        assert!(execute_supported_raw_slash_operations(
            &operations, &bad_md5, &payload, &staging,
        ).is_err());
        fs::remove_dir_all(payload).unwrap();
        fs::remove_dir_all(staging).unwrap();
    }

    #[test]
    fn typed_slash_plan_rejects_package_patch_before_any_build_output() {
        let payload = root("typed-plan-package-payload");
        let staging = root("typed-plan-package-staging");
        fs::create_dir_all(&payload).unwrap();
        fs::create_dir_all(&staging).unwrap();
        fs::write(payload.join("piece.bin"), b"DATA").unwrap();
        let operations = vec![
            crate::install_plan::SlashOperation::Build(crate::install_plan::SlashBuildOperation {
                filename: "BioGame/output.bin".into(),
                sources: vec![crate::install_plan::SlashBuildSource {
                    filename: "piece.bin".into(), is_payload: true, size: 4,
                }],
                segments: vec![crate::install_plan::SlashBuildSegment {
                    source_index: 0, offset: 0, length: 4,
                }],
                destination_size: 4,
                destination_sha256: digest(b"DATA"),
            }),
            crate::install_plan::SlashOperation::Patch(crate::install_plan::SlashPatchOperation {
                filename: "BioGame/package.pcc".into(),
                patch_path: PathBuf::from("package.jpd"),
                mode: crate::install_plan::SlashPatchMode::Package,
                compressed: false,
                source_file_size: 10,
                source_file_sha256: "a".repeat(64),
                verification: crate::installer::DeltaVerification {
                    source_size: 10, source_sha256: "b".repeat(64),
                    destination_size: 11, destination_sha256: "c".repeat(64),
                },
            }),
        ];
        assert!(execute_supported_raw_slash_operations(&operations, &[], &payload, &staging).is_err());
        assert!(!staging.join("BioGame/output.bin").exists());
        fs::remove_dir_all(payload).unwrap();
        fs::remove_dir_all(staging).unwrap();
    }

    #[test]
    fn rejects_traversal_paths() { assert!(validate_relative_path("../outside").is_err()); }

    #[test]
    fn raw_patch_is_verified_and_written_only_to_staging() {
        let payload = root("raw-patch-payload");
        let game = root("raw-patch-game");
        let stage = root("raw-patch-stage");
        fs::create_dir_all(&payload).unwrap();
        fs::create_dir_all(&game.join("BioGame")).unwrap();
        fs::create_dir_all(&stage).unwrap();
        fs::write(game.join("BioGame/test.bin"), b"abc").unwrap();
        fs::write(payload.join("patch.jpd"), [0xA7, 0xA6, b'x', b'y', b'z']).unwrap();
        let patch = SlashRawPatch {
            filename: "BioGame/test.bin".into(),
            delta: "patch.jpd".into(),
            source_file_size: 3,
            source_file_sha256: digest(b"abc"),
            source_size: 3,
            source_sha256: digest(b"abc"),
            destination_size: 3,
            destination_sha256: digest(b"xyz"),
        };
        let results = execute_raw_patches(&[patch], &payload, &game, &stage).unwrap();
        assert_eq!(results[0].sha256, digest(b"xyz"));
        assert_eq!(fs::read(game.join("BioGame/test.bin")).unwrap(), b"abc");
        assert_eq!(fs::read(stage.join("BioGame/test.bin")).unwrap(), b"xyz");
        verify_slash_final_files(&[SlashFinalFile {
            filename: "BioGame/test.bin".into(),
            size: 3,
            sha256: digest(b"xyz"),
        }], &stage).unwrap();
        fs::remove_dir_all(payload).unwrap();
        fs::remove_dir_all(game).unwrap();
        fs::remove_dir_all(stage).unwrap();
    }

    #[test]
    fn deletions_are_size_checked_and_final_verification_detects_mismatch() {
        let stage = root("delete-verify");
        fs::create_dir_all(stage.join("BioGame")).unwrap();
        fs::write(stage.join("BioGame/remove.bin"), b"old").unwrap();
        apply_slash_deletions(&[SlashDeletion {
            filename: "BioGame/remove.bin".into(),
            expected_size: 3,
        }], &stage).unwrap();
        assert!(!stage.join("BioGame/remove.bin").exists());
        fs::write(stage.join("BioGame/keep.bin"), b"bad").unwrap();
        assert!(verify_slash_final_files(&[SlashFinalFile {
            filename: "BioGame/keep.bin".into(),
            size: 3,
            sha256: digest(b"good"),
        }], &stage).is_err());
        fs::remove_dir_all(stage).unwrap();
    }

}
