//! Safe installation and update reconciliation for client-side modpack overrides.
//!
//! The registry records hashes of files Ferrum installed from pack overrides.
//! On later updates only unchanged files still owned by that registry are
//! replaced or removed. User-edited files and pre-existing files are preserved.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

const REGISTRY_DIRECTORY: &str = ".ferrum";
const REGISTRY_FILENAME: &str = "pack-overrides.json";
const REGISTRY_SCHEMA: u32 = 1;
const MAX_REGISTRY_BYTES: u64 = 8 * 1024 * 1024;
const MAX_ENTRIES: usize = 10_000;
const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 1024 * 1024 * 1024;
static WRITE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct OverrideRegistry {
    schema: u32,
    entries: Vec<OverrideEntry>,
}

impl Default for OverrideRegistry {
    fn default() -> Self {
        Self { schema: REGISTRY_SCHEMA, entries: Vec::new() }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct OverrideEntry {
    path: String,
    size: u64,
    sha256: String,
}

fn registry_path(game_dir: &Path) -> PathBuf {
    game_dir.join(REGISTRY_DIRECTORY).join(REGISTRY_FILENAME)
}

fn first_component_is(relative: &Path, name: &str) -> bool {
    relative.components().next()
        .and_then(|component| component.as_os_str().to_str())
        .is_some_and(|component| component.eq_ignore_ascii_case(name))
}

fn is_saved_world_path(relative: &Path) -> bool {
    first_component_is(relative, "saves")
}

fn portable_component(value: &str) -> bool {
    if value.is_empty() || value.ends_with('.') || value.ends_with(' ')
        || value.chars().any(char::is_control)
    {
        return false;
    }
    let stem = value.split('.').next().unwrap_or_default()
        .trim_end_matches(|character| character == ' ' || character == '.')
        .to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") {
        return false;
    }
    ![ "COM", "LPT" ].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|suffix| {
            suffix.len() == 1 && matches!(suffix.as_bytes()[0], b'1'..=b'9')
        })
    })
}

fn portable_relative_string(path: &Path) -> Result<String, String> {
    let mut components = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(value) => components.push(value.to_str()
                .ok_or("pack override path is not valid UTF-8")?),
            _ => return Err(format!("unsafe pack override path: {}", path.display())),
        }
    }
    if components.is_empty() {
        return Err("pack override path cannot be empty".into());
    }
    Ok(components.join("/"))
}

fn safe_relative(value: &str) -> Result<PathBuf, String> {
    if value.is_empty() || value.len() > 4096 || value.starts_with('/')
        || value.contains('\\') || value.contains(':') || value.contains('\0')
        || value.split('/').any(|component| !portable_component(component) || component == "." || component == "..")
    {
        return Err("pack override contains an unsafe relative path".into());
    }
    let path = Path::new(value);
    let components: Vec<_> = path.components().collect();
    let first_name = components.first().and_then(|part| part.as_os_str().to_str());
    let reserved = first_name.is_some_and(|name| {
        [REGISTRY_DIRECTORY, "versions", "libraries", "assets", "natives"]
            .iter().any(|reserved| name.eq_ignore_ascii_case(reserved))
    }) || (components.len() == 1 && first_name.is_some_and(|name| {
        name.eq_ignore_ascii_case(crate::fme::MANIFEST_FILE)
            || name.eq_ignore_ascii_case(crate::fme::LOCK_FILE)
    }));
    if components.is_empty()
        || components.iter().any(|part| !matches!(part, Component::Normal(_)))
        || reserved
    {
        return Err("pack override contains a reserved or unsafe path".into());
    }
    Ok(path.to_path_buf())
}

fn ensure_real_directory(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() =>
            Err(format!("pack override directory {} must be a real directory", path.display())),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound =>
            fs::create_dir(path).map_err(|error| format!("could not create {}: {error}", path.display())),
        Err(error) => Err(format!("could not inspect {}: {error}", path.display())),
    }
}

fn ensure_safe_parent(root: &Path, relative: &Path) -> Result<(), String> {
    let components: Vec<_> = relative.components().collect();
    if relative.is_absolute() || components.is_empty()
        || components.iter().any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(format!("unsafe pack override path: {}", relative.display()));
    }
    let mut current = root.to_path_buf();
    for component in &components[..components.len() - 1] {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() =>
                return Err(format!("pack override parent {} is not a real directory", current.display())),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound =>
                fs::create_dir(&current).map_err(|error| format!("could not create pack override directory: {error}"))?,
            Err(error) => return Err(format!("could not inspect pack override directory: {error}")),
        }
    }
    Ok(())
}

fn digest_file(path: &Path) -> Result<(u64, String), String> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("could not inspect pack override file {}: {error}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
        return Err(format!("pack override {} must be a regular file no larger than {} bytes", path.display(), MAX_FILE_BYTES));
    }
    let mut file = File::open(path).map_err(|error| format!("could not open pack override {}: {error}", path.display()))?;
    let mut hash = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|error| format!("could not read pack override {}: {error}", path.display()))?;
        if read == 0 { break; }
        total = total.checked_add(read as u64).ok_or("pack override size overflow")?;
        if total > MAX_FILE_BYTES {
            return Err(format!("pack override {} exceeds the {} byte limit", path.display(), MAX_FILE_BYTES));
        }
        hash.update(&buffer[..read]);
    }
    let sha256 = hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
    Ok((total, sha256))
}

fn validate_registry(registry: &OverrideRegistry) -> Result<(), String> {
    if registry.schema != REGISTRY_SCHEMA {
        return Err("unsupported pack override registry schema".into());
    }
    if registry.entries.len() > MAX_ENTRIES {
        return Err(format!("pack override registry exceeds the {MAX_ENTRIES} file limit"));
    }
    let mut paths = HashSet::new();
    let mut total = 0u64;
    for entry in &registry.entries {
        safe_relative(&entry.path)?;
        if !paths.insert(normalized_path_key(&entry.path)) {
            return Err(format!("pack override registry contains duplicate path {}", entry.path));
        }
        if entry.size > MAX_FILE_BYTES || entry.sha256.len() != 64
            || !entry.sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(format!("pack override registry has invalid integrity metadata for {}", entry.path));
        }
        total = total.checked_add(entry.size).ok_or("pack override registry size overflow")?;
        if total > MAX_TOTAL_BYTES {
            return Err("pack override registry exceeds the 1 GiB total file limit".into());
        }
    }
    Ok(())
}

fn read_registry(game_dir: &Path) -> Result<OverrideRegistry, String> {
    let directory = game_dir.join(REGISTRY_DIRECTORY);
    match fs::symlink_metadata(&directory) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(OverrideRegistry::default()),
        Err(error) => return Err(format!("could not inspect pack override registry directory: {error}")),
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() =>
            return Err("pack override registry directory must be a real directory".into()),
        Ok(_) => {}
    }
    let path = registry_path(game_dir);
    let metadata = match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(OverrideRegistry::default()),
        Err(error) => return Err(format!("could not inspect pack override registry: {error}")),
        Ok(metadata) => metadata,
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > MAX_REGISTRY_BYTES {
        return Err("pack override registry must be a regular file no larger than 8 MiB".into());
    }
    let registry: OverrideRegistry = serde_json::from_slice(&fs::read(&path).map_err(|error| error.to_string())?)
        .map_err(|error| format!("invalid pack override registry: {error}"))?;
    validate_registry(&registry)?;
    Ok(registry)
}

fn write_registry(game_dir: &Path, registry: &OverrideRegistry) -> Result<(), String> {
    validate_registry(registry)?;
    let directory = game_dir.join(REGISTRY_DIRECTORY);
    ensure_real_directory(&directory)?;
    let path = registry_path(game_dir);
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() =>
            return Err("pack override registry destination must be a regular file".into()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("could not inspect pack override registry destination: {error}")),
    }
    let nonce = WRITE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary = directory.join(format!(".pack-overrides-{}-{nonce}.tmp", std::process::id()));
    let bytes = serde_json::to_vec_pretty(registry)
        .map_err(|error| format!("could not serialize pack override registry: {error}"))?;
    if bytes.len() as u64 > MAX_REGISTRY_BYTES {
        return Err("pack override registry exceeds 8 MiB".into());
    }
    let mut file = OpenOptions::new().write(true).create_new(true).open(&temporary)
        .map_err(|error| format!("could not create temporary pack override registry: {error}"))?;
    if let Err(error) = file.write_all(&bytes).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&temporary);
        return Err(format!("could not write temporary pack override registry: {error}"));
    }
    drop(file);
    if let Err(error) = fs::rename(&temporary, &path) {
        let _ = fs::remove_file(&temporary);
        return Err(format!("could not publish pack override registry: {error}"));
    }
    Ok(())
}

fn collect_tree(source: &Path, relative: &Path, files: &mut Vec<(PathBuf, PathBuf)>) -> Result<(), String> {
    let metadata = fs::symlink_metadata(source)
        .map_err(|error| format!("could not inspect pack override source {}: {error}", source.display()))?;
    if metadata.file_type().is_symlink() {
        return Err("pack override tree contains a symbolic link".into());
    }
    if metadata.is_file() {
        let relative_text = portable_relative_string(relative)?;
        safe_relative(&relative_text)?;
        files.push((source.to_path_buf(), relative.to_path_buf()));
        if files.len() > MAX_ENTRIES {
            return Err(format!("pack contains more than {MAX_ENTRIES} client override files"));
        }
        return Ok(());
    }
    if !metadata.is_dir() {
        return Err("pack override tree contains an unsupported filesystem entry".into());
    }
    for entry in fs::read_dir(source).map_err(|error| format!("could not list pack override directory: {error}"))? {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name();
        let name = name.to_str().ok_or("pack override path is not valid UTF-8")?;
        let child_relative = relative.join(name);
        let child_text = portable_relative_string(&child_relative)?;
        safe_relative(&child_text)?;
        collect_tree(&entry.path(), &child_relative, files)?;
    }
    Ok(())
}

pub(crate) fn normalized_path_key(value: &str) -> String {
    #[cfg(target_os = "windows")]
    { value.to_ascii_lowercase() }
    #[cfg(not(target_os = "windows"))]
    { value.to_owned() }
}

fn managed_fme_paths(game_dir: &Path) -> Result<HashSet<String>, String> {
    let path = game_dir.join(crate::fme::LOCK_FILE);
    let metadata = fs::symlink_metadata(&path)
        .map_err(|error| format!("could not inspect FME lockfile before applying pack overrides: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > 16 * 1024 * 1024 {
        return Err("FME lockfile must be a regular file no larger than 16 MiB before applying pack overrides".into());
    }
    let contents = fs::read_to_string(&path)
        .map_err(|error| format!("could not read FME lockfile before applying pack overrides: {error}"))?;
    let lock = crate::fme::Lockfile::parse(&contents).map_err(|issues| {
        format!("FME lockfile is invalid before applying pack overrides: {}", issues.into_iter()
            .map(|issue| format!("{}: {}", issue.field, issue.message))
            .collect::<Vec<_>>().join("; "))
    })?;
    Ok(lock.entries.into_iter().map(|entry| normalized_path_key(&entry.path)).collect())
}

/// Copy supported client overrides from a normalized imported pack project and
/// record their integrity. Provider-managed destinations in the FME lockfile
/// take precedence; all other bundled files, including local mod JARs, are
/// tracked so later pack updates can safely replace/remove them.
pub fn copy_from_project(source: &Path, game_dir: &Path) -> Result<(), String> {
    let source_meta = fs::symlink_metadata(source).map_err(|error| error.to_string())?;
    if source_meta.file_type().is_symlink() || !source_meta.is_dir() {
        return Err("FME import directory must be a real directory".into());
    }
    ensure_real_directory(game_dir)?;

    let mut files = Vec::new();
    for entry in fs::read_dir(source).map_err(|error| error.to_string())? {
        let entry = entry.map_err(|error| error.to_string())?;
        let name = entry.file_name();
        let name_text = name.to_str().ok_or("FME override path is not valid UTF-8")?;
        if name_text.eq_ignore_ascii_case(crate::fme::MANIFEST_FILE)
            || name_text.eq_ignore_ascii_case(crate::fme::LOCK_FILE)
            || name_text == "server-overrides"
        {
            continue;
        }
        let metadata = fs::symlink_metadata(&entry.path()).map_err(|error| error.to_string())?;
        if metadata.file_type().is_symlink() {
            return Err("FME override tree contains a symbolic link".into());
        }
        if name_text == "client-overrides" {
            if !metadata.is_dir() { return Err("client-overrides must be a directory".into()); }
            for client_entry in fs::read_dir(entry.path()).map_err(|error| error.to_string())? {
                let client_entry = client_entry.map_err(|error| error.to_string())?;
                let client_name = client_entry.file_name();
                let client_name = client_name.to_str().ok_or("client override path is not valid UTF-8")?;
                let relative = PathBuf::from(client_name);
                safe_relative(client_name)?;
                collect_tree(&client_entry.path(), &relative, &mut files)?;
            }
        } else {
            let relative = PathBuf::from(name_text);
            safe_relative(name_text)?;
            collect_tree(&entry.path(), &relative, &mut files)?;
        }
    }

    files.sort_by(|left, right| left.1.cmp(&right.1));
    let managed_paths = managed_fme_paths(game_dir)?;
    let mut seen = HashSet::new();
    let mut registry = OverrideRegistry::default();
    let mut total = 0u64;
    for (source_file, relative) in files {
        let relative_text = portable_relative_string(&relative)?;
        if !seen.insert(relative_text.clone()) {
            return Err(format!("pack contains duplicate client override path {relative_text}"));
        }
        // Provider-managed files have already been installed from the verified
        // lockfile. Do not let a bundled override overwrite the selected version.
        if managed_paths.contains(&normalized_path_key(&relative_text)) {
            continue;
        }
        let (source_size, source_hash) = digest_file(&source_file)?;
        total = total.checked_add(source_size).ok_or("pack override size overflow")?;
        if total > MAX_TOTAL_BYTES { return Err("pack client overrides exceed the 1 GiB total file limit".into()); }

        ensure_safe_parent(game_dir, &relative)?;
        let destination = game_dir.join(&relative);
        let destination_exists = match fs::symlink_metadata(&destination) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() =>
                return Err(format!("pack override destination {} is not a regular file", relative.display())),
            Ok(_) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Err(format!("could not inspect pack override destination: {error}")),
        };

        if is_saved_world_path(&relative) {
            // Pack-provided example worlds may be copied on first installation,
            // but saved worlds are always user data and are never update-managed.
            if !destination_exists {
                fs::copy(&source_file, &destination)
                    .map_err(|error| format!("could not install pack world {}: {error}", relative.display()))?;
                let (installed_size, installed_hash) = digest_file(&destination)?;
                if installed_size != source_size || installed_hash != source_hash {
                    return Err(format!("installed pack world {} failed integrity verification", relative.display()));
                }
            }
            continue;
        }

        fs::copy(&source_file, &destination)
            .map_err(|error| format!("could not install pack override {}: {error}", relative.display()))?;
        let (installed_size, installed_hash) = digest_file(&destination)?;
        if installed_size != source_size || installed_hash != source_hash {
            return Err(format!("installed pack override {} failed integrity verification", relative.display()));
        }

        registry.entries.push(OverrideEntry {
            path: relative_text,
            size: source_size,
            sha256: source_hash,
        });
    }
    write_registry(game_dir, &registry)
}

/// Find candidate destinations that are still byte-identical to a file recorded
/// in the current pack override registry. The update transaction may safely
/// replace these tracked files when a new provider lock takes ownership.
pub fn unchanged_override_paths(
    game_dir: &Path,
    candidates: &BTreeSet<String>,
) -> Result<HashSet<String>, String> {
    let candidate_keys: HashSet<String> = candidates.iter()
        .map(|value| normalized_path_key(value))
        .collect();
    let registry = read_registry(game_dir)?;
    let mut unchanged = HashSet::new();
    for entry in registry.entries {
        let key = normalized_path_key(&entry.path);
        if !candidate_keys.contains(&key) { continue; }
        let relative = safe_relative(&entry.path)?;
        let path = game_dir.join(relative);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => continue,
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("could not inspect tracked pack override {}: {error}", entry.path)),
        };
        if metadata.len() != entry.size { continue; }
        let (size, digest) = digest_file(&path)?;
        if size == entry.size && digest.eq_ignore_ascii_case(&entry.sha256) {
            unchanged.insert(key);
        }
    }
    Ok(unchanged)
}

fn verify_staged_entry(staging_game_dir: &Path, entry: &OverrideEntry) -> Result<PathBuf, String> {
    let relative = safe_relative(&entry.path)?;
    let source = staging_game_dir.join(&relative);
    let (size, sha256) = digest_file(&source)?;
    if size != entry.size || !sha256.eq_ignore_ascii_case(&entry.sha256) {
        return Err(format!("staged pack override {} failed integrity verification", entry.path));
    }
    Ok(source)
}

fn backup_path(backup_root: &Path, relative: &Path) -> Result<PathBuf, String> {
    let destination = backup_root.join("overrides").join(relative);
    if !destination.starts_with(backup_root) {
        return Err("pack override backup path escapes the transaction directory".into());
    }
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("could not create override backup directory: {error}"))?;
    }
    Ok(destination)
}

/// Reconcile pack config/override files as part of the surrounding update
/// transaction. Only files whose current bytes still match Ferrum's previous
/// registry are replaced or deleted. Existing untracked or locally modified
/// files are retained and are not re-adopted by the new pack.
pub fn reconcile_update(
    game_dir: &Path,
    staging_game_dir: &Path,
    backup_root: &Path,
    backed_up: &mut Vec<(PathBuf, PathBuf)>,
    published: &mut Vec<PathBuf>,
) -> Result<serde_json::Value, String> {
    let previous = read_registry(game_dir)?;
    let next = read_registry(staging_game_dir)?;
    let previous_map: BTreeMap<String, OverrideEntry> = previous.entries.into_iter()
        .map(|entry| (entry.path.clone(), entry)).collect();
    let next_map: BTreeMap<String, OverrideEntry> = next.entries.into_iter()
        .map(|entry| (entry.path.clone(), entry)).collect();
    let next_provider_paths = managed_fme_paths(staging_game_dir)?;
    let paths: BTreeSet<String> = previous_map.keys().chain(next_map.keys()).cloned().collect();

    let mut installed = 0usize;
    let mut replaced = 0usize;
    let mut removed = 0usize;
    let mut preserved = 0usize;
    let mut provider_managed = 0usize;
    let mut managed = Vec::new();

    for path_text in paths {
        let relative = safe_relative(&path_text)?;
        let old = previous_map.get(&path_text);
        let new = next_map.get(&path_text);
        let destination = game_dir.join(&relative);
        if is_saved_world_path(&relative) {
            // Do not replace, delete, or newly adopt a world during pack update.
            preserved += 1;
            continue;
        }
        if next_provider_paths.contains(&normalized_path_key(&path_text)) {
            let provider_file = fs::symlink_metadata(&destination)
                .map_err(|error| format!("new provider-managed file {path_text} is unavailable after installation: {error}"))?;
            if provider_file.file_type().is_symlink() || !provider_file.is_file() {
                return Err(format!("new provider-managed destination {path_text} is not a regular file"));
            }
            // The FME lock now owns this destination. Never remove it as an
            // obsolete local override, even when its bytes match the old pack.
            provider_managed += 1;
            continue;
        }
        let destination_metadata = match fs::symlink_metadata(&destination) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_file() {
                    return Err(format!("pack override destination {} is not a regular file", path_text));
                }
                Some(metadata)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(format!("could not inspect pack override destination {path_text}: {error}")),
        };

        let previous_matches = if let (Some(old), Some(_)) = (old, destination_metadata.as_ref()) {
            let (size, digest) = digest_file(&destination)?;
            size == old.size && digest.eq_ignore_ascii_case(&old.sha256)
        } else {
            old.is_some() && destination_metadata.is_none()
        };

        match (old, new, destination_metadata) {
            (Some(_), Some(_), Some(_)) if !previous_matches => {
                // The user edited a file Ferrum previously installed. Keep it
                // as user-owned even though the new pack still ships a version.
                preserved += 1;
            }
            (Some(_), Some(new_entry), existing) => {
                let source = verify_staged_entry(staging_game_dir, new_entry)?;
                ensure_safe_parent(game_dir, &relative)?;
                if existing.is_some() {
                    let backup = backup_path(backup_root, &relative)?;
                    fs::rename(&destination, &backup)
                        .map_err(|error| format!("could not back up previous pack override {path_text}: {error}"))?;
                    backed_up.push((backup, destination.clone()));
                    replaced += 1;
                } else {
                    installed += 1;
                }
                fs::rename(&source, &destination)
                    .map_err(|error| format!("could not publish updated pack override {path_text}: {error}"))?;
                published.push(destination.clone());
                managed.push(new_entry.clone());
            }
            (Some(_), None, Some(_)) if previous_matches => {
                let backup = backup_path(backup_root, &relative)?;
                fs::rename(&destination, &backup)
                    .map_err(|error| format!("could not remove obsolete pack override {path_text}: {error}"))?;
                backed_up.push((backup, destination));
                removed += 1;
            }
            (Some(_), None, Some(_)) => {
                preserved += 1;
            }
            (Some(_), None, None) => {}
            (None, Some(new_entry), None) => {
                let source = verify_staged_entry(staging_game_dir, new_entry)?;
                ensure_safe_parent(game_dir, &relative)?;
                fs::rename(&source, &destination)
                    .map_err(|error| format!("could not install new pack override {path_text}: {error}"))?;
                published.push(destination.clone());
                managed.push(new_entry.clone());
                installed += 1;
            }
            (None, Some(_), Some(_)) => {
                // An untracked destination is user data. Do not overwrite or
                // silently adopt it as pack-managed.
                preserved += 1;
            }
            (None, None, _) => {}
        }
    }

    let registry = OverrideRegistry { schema: REGISTRY_SCHEMA, entries: managed };
    validate_registry(&registry)?;
    let destination = registry_path(game_dir);
    let registry_directory = destination.parent().expect("registry path has a parent");
    ensure_real_directory(registry_directory)?;
    match fs::symlink_metadata(&destination) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() =>
            return Err("existing pack override registry must be a regular file".into()),
        Ok(_) => {
            let backup = backup_root.join("pack-overrides-registry.json");
            fs::rename(&destination, &backup)
                .map_err(|error| format!("could not back up pack override registry: {error}"))?;
            backed_up.push((backup, destination.clone()));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("could not inspect pack override registry: {error}")),
    }
    let temporary = backup_root.join("next-pack-overrides-registry.json");
    let bytes = serde_json::to_vec_pretty(&registry)
        .map_err(|error| format!("could not serialize reconciled pack override registry: {error}"))?;
    let mut file = OpenOptions::new().write(true).create_new(true).open(&temporary)
        .map_err(|error| format!("could not stage reconciled pack override registry: {error}"))?;
    file.write_all(&bytes).and_then(|_| file.sync_all())
        .map_err(|error| format!("could not write reconciled pack override registry: {error}"))?;
    drop(file);
    fs::rename(&temporary, &destination)
        .map_err(|error| format!("could not publish reconciled pack override registry: {error}"))?;
    published.push(destination);

    Ok(serde_json::json!({
        "installed": installed,
        "replaced": replaced,
        "removed": removed,
        "preserved_user_files": preserved,
        "provider_managed_files": provider_managed
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(label: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .unwrap().as_nanos();
        std::env::temp_dir().join(format!("ferrum-pack-overrides-{label}-{}-{nonce}", std::process::id()))
    }

    fn entry(path: &str, bytes: &[u8]) -> OverrideEntry {
        let sha256 = Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect();
        OverrideEntry { path: path.into(), size: bytes.len() as u64, sha256 }
    }

    fn write_fixture_registry(game_dir: &Path, entries: Vec<OverrideEntry>) {
        let directory = game_dir.join(REGISTRY_DIRECTORY);
        fs::create_dir_all(&directory).unwrap();
        fs::write(registry_path(game_dir), serde_json::to_vec(&OverrideRegistry {
            schema: REGISTRY_SCHEMA, entries
        }).unwrap()).unwrap();
    }

    fn write_empty_lock(game_dir: &Path) {
        let lock = crate::fme::Lockfile {
            schema: crate::fme::LOCK_SCHEMA,
            manifest_sha256: "0".repeat(64),
            entries: Vec::new(),
        };
        fs::write(game_dir.join(crate::fme::LOCK_FILE), lock.to_toml().unwrap()).unwrap();
    }

    #[test]
    fn registry_validation_rejects_reserved_paths_and_duplicates() {
        let duplicate = OverrideRegistry { schema: REGISTRY_SCHEMA, entries: vec![
            entry("config/a.toml", b"a"), entry("config/a.toml", b"b")
        ] };
        assert!(validate_registry(&duplicate).is_err());
        assert!(safe_relative("../outside").is_err());
        assert!(safe_relative(".ferrum/pack-overrides.json").is_err());
        for path in ["versions/1.21.1/client.jar", "libraries/com/example/lib.jar", "assets/indexes/1.21.json", "natives/libexample.so"] {
            assert!(safe_relative(path).is_err(), "accepted protected runtime path: {path}");
        }
        assert!(safe_relative(crate::fme::MANIFEST_FILE).is_err());
        assert!(safe_relative(crate::fme::LOCK_FILE).is_err());
        for path in ["config//options.txt", "config/./options.txt", "config/NUL.txt", "config/COM1.jar", "config/trailing."] {
            assert!(safe_relative(path).is_err(), "accepted non-portable path: {path}");
        }
        assert!(safe_relative("config/options.txt").is_ok());
    }

    #[test]
    fn pack_import_flattens_client_overrides_and_records_verified_files() {
        let root = temp("import");
        let project = root.join("project");
        let game = root.join("game");
        fs::create_dir_all(project.join("client-overrides/config")).unwrap();
        fs::create_dir_all(project.join("client-overrides/mods")).unwrap();
        fs::create_dir_all(project.join("server-overrides")).unwrap();
        fs::create_dir_all(game.join("mods")).unwrap();
        fs::write(project.join("client-overrides/config/options.txt"), b"pack options").unwrap();
        fs::write(project.join("client-overrides/mods/local-pack.jar"), b"local mod jar").unwrap();
        fs::write(project.join("client-overrides/mods/provider-managed.jar"), b"pack copy loses to provider").unwrap();
        fs::write(project.join("server-overrides/server.properties"), b"server only").unwrap();
        fs::write(project.join(crate::fme::MANIFEST_FILE), b"manifest").unwrap();

        let provider_bytes = b"provider-managed jar";
        fs::write(game.join("mods/provider-managed.jar"), provider_bytes).unwrap();
        let provider_hash = Sha256::digest(provider_bytes).iter()
            .map(|byte| format!("{byte:02x}")).collect::<String>();
        let lock = crate::fme::Lockfile {
            schema: crate::fme::LOCK_SCHEMA,
            manifest_sha256: "a".repeat(64),
            entries: vec![crate::fme::LockEntry {
                provider: crate::fme::Provider::Modrinth,
                project_id: "provider-project".into(),
                version_id: "provider-version".into(),
                path: "mods/provider-managed.jar".into(),
                url: "https://cdn.example.org/provider-managed.jar".into(),
                sha256: provider_hash,
                size: provider_bytes.len() as u64,
                filename: "provider-managed.jar".into(),
            }],
        };
        fs::write(game.join(crate::fme::LOCK_FILE), lock.to_toml().unwrap()).unwrap();

        copy_from_project(&project, &game).unwrap();

        assert_eq!(fs::read(game.join("config/options.txt")).unwrap(), b"pack options");
        assert_eq!(fs::read(game.join("mods/local-pack.jar")).unwrap(), b"local mod jar");
        assert_eq!(fs::read(game.join("mods/provider-managed.jar")).unwrap(), provider_bytes);
        assert!(!game.join("server.properties").exists());
        assert!(!game.join("server-overrides").exists());
        let registry = read_registry(&game).unwrap();
        assert_eq!(registry.entries.len(), 2);
        assert!(registry.entries.iter().any(|item| item.path == "config/options.txt"));
        assert!(registry.entries.iter().any(|item| item.path == "mods/local-pack.jar"));
        assert!(!registry.entries.iter().any(|item| item.path == "mods/provider-managed.jar"));
        assert_eq!(registry.entries.iter().find(|item| item.path == "config/options.txt").unwrap().size, b"pack options".len() as u64);
        assert_eq!(registry.entries.iter().find(|item| item.path == "config/options.txt").unwrap().sha256, entry("config/options.txt", b"pack options").sha256);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pack_import_copies_bundled_world_once_without_registering_it() {
        let root = temp("world-import");
        let project = root.join("project");
        let game = root.join("game");
        fs::create_dir_all(project.join("client-overrides/saves/ExampleWorld")).unwrap();
        fs::create_dir_all(game.join("saves/ExampleWorld")).unwrap();
        fs::write(project.join("client-overrides/saves/ExampleWorld/level.dat"), b"pack world").unwrap();
        fs::write(game.join("saves/ExampleWorld/level.dat"), b"existing user world").unwrap();
        fs::write(project.join(crate::fme::MANIFEST_FILE), b"manifest").unwrap();
        write_empty_lock(&game);

        copy_from_project(&project, &game).unwrap();

        assert_eq!(fs::read(game.join("saves/ExampleWorld/level.dat")).unwrap(), b"existing user world");
        assert!(read_registry(&game).unwrap().entries.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pack_import_rejects_symlinked_client_override_tree() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let root = temp("import-symlink");
            let project = root.join("project");
            let game = root.join("game");
            fs::create_dir_all(&project).unwrap();
            fs::create_dir_all(&game).unwrap();
            fs::write(root.join("outside.txt"), b"outside").unwrap();
            symlink(root.join("outside.txt"), project.join("evil.txt")).unwrap();
            assert!(copy_from_project(&project, &game).is_err());
            assert!(!game.join("evil.txt").exists());
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn update_replaces_unchanged_files_and_removes_obsolete_overrides() {
        let root = temp("replace");
        let game = root.join("game");
        let stage = root.join("stage");
        let backup = root.join("backup");
        fs::create_dir_all(game.join("config")).unwrap();
        fs::create_dir_all(stage.join("config")).unwrap();
        fs::create_dir_all(&backup).unwrap();
        write_empty_lock(&stage);
        fs::write(game.join("config/common.toml"), b"old").unwrap();
        fs::write(game.join("config/obsolete.toml"), b"obsolete").unwrap();
        fs::write(stage.join("config/common.toml"), b"new").unwrap();
        write_fixture_registry(&game, vec![
            entry("config/common.toml", b"old"),
            entry("config/obsolete.toml", b"obsolete")
        ]);
        write_fixture_registry(&stage, vec![entry("config/common.toml", b"new")]);

        let mut backed_up = Vec::new();
        let mut published = Vec::new();
        let summary = reconcile_update(&game, &stage, &backup, &mut backed_up, &mut published).unwrap();
        assert_eq!(fs::read(game.join("config/common.toml")).unwrap(), b"new");
        assert!(!game.join("config/obsolete.toml").exists());
        assert_eq!(summary["replaced"], 1);
        assert_eq!(summary["removed"], 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn update_does_not_remove_an_override_that_becomes_provider_managed() {
        let root = temp("provider-takeover");
        let game = root.join("game");
        let stage = root.join("stage");
        let backup = root.join("backup");
        fs::create_dir_all(game.join("mods")).unwrap();
        fs::create_dir_all(stage.join("mods")).unwrap();
        fs::create_dir_all(&backup).unwrap();
        let old_bytes = b"old locally bundled jar";
        let provider_bytes = b"new provider managed jar";
        fs::write(game.join("mods/shared.jar"), provider_bytes).unwrap();
        write_fixture_registry(&game, vec![entry("mods/shared.jar", old_bytes)]);

        let provider_hash = Sha256::digest(provider_bytes).iter()
            .map(|byte| format!("{byte:02x}")).collect::<String>();
        let lock = crate::fme::Lockfile {
            schema: crate::fme::LOCK_SCHEMA,
            manifest_sha256: "b".repeat(64),
            entries: vec![crate::fme::LockEntry {
                provider: crate::fme::Provider::Modrinth,
                project_id: "provider-project".into(),
                version_id: "provider-v2".into(),
                path: "mods/shared.jar".into(),
                url: "https://cdn.example.org/shared.jar".into(),
                sha256: provider_hash,
                size: provider_bytes.len() as u64,
                filename: "shared.jar".into(),
            }],
        };
        fs::write(game.join(crate::fme::LOCK_FILE), lock.to_toml().unwrap()).unwrap();
        fs::write(stage.join(crate::fme::LOCK_FILE), lock.to_toml().unwrap()).unwrap();

        let mut backed_up = Vec::new();
        let mut published = Vec::new();
        let summary = reconcile_update(&game, &stage, &backup, &mut backed_up, &mut published).unwrap();

        assert_eq!(fs::read(game.join("mods/shared.jar")).unwrap(), provider_bytes);
        assert!(read_registry(&game).unwrap().entries.is_empty());
        assert_eq!(summary["provider_managed_files"], 1);
        assert_eq!(summary["preserved_user_files"], 0);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn update_never_replaces_or_deletes_saved_worlds() {
        let root = temp("saved-world-preserve");
        let game = root.join("game");
        let stage = root.join("stage");
        let backup = root.join("backup");
        fs::create_dir_all(game.join("saves/ExistingWorld")).unwrap();
        fs::create_dir_all(stage.join("saves/ExistingWorld")).unwrap();
        fs::create_dir_all(stage.join("saves/NewWorld")).unwrap();
        fs::create_dir_all(&backup).unwrap();
        fs::write(game.join("saves/ExistingWorld/level.dat"), b"user world").unwrap();
        fs::write(stage.join("saves/ExistingWorld/level.dat"), b"pack replacement").unwrap();
        fs::write(stage.join("saves/NewWorld/level.dat"), b"new example world").unwrap();
        write_empty_lock(&stage);
        write_fixture_registry(&game, vec![
            entry("saves/ExistingWorld/level.dat", b"user world")
        ]);
        write_fixture_registry(&stage, vec![
            entry("saves/ExistingWorld/level.dat", b"pack replacement"),
            entry("saves/NewWorld/level.dat", b"new example world"),
        ]);

        let mut backed_up = Vec::new();
        let mut published = Vec::new();
        let summary = reconcile_update(&game, &stage, &backup, &mut backed_up, &mut published).unwrap();

        assert_eq!(fs::read(game.join("saves/ExistingWorld/level.dat")).unwrap(), b"user world");
        assert!(!game.join("saves/NewWorld/level.dat").exists());
        assert!(read_registry(&game).unwrap().entries.is_empty());
        assert_eq!(summary["preserved_user_files"], 2);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn update_preserves_locally_modified_and_untracked_config_files() {
        let root = temp("preserve");
        let game = root.join("game");
        let stage = root.join("stage");
        let backup = root.join("backup");
        fs::create_dir_all(game.join("config")).unwrap();
        fs::create_dir_all(stage.join("config")).unwrap();
        fs::create_dir_all(&backup).unwrap();
        write_empty_lock(&stage);
        fs::write(game.join("config/local.toml"), b"user-edited").unwrap();
        fs::write(game.join("config/untracked.toml"), b"user-owned").unwrap();
        fs::write(stage.join("config/local.toml"), b"pack-updated").unwrap();
        fs::write(stage.join("config/untracked.toml"), b"pack-new").unwrap();
        write_fixture_registry(&game, vec![entry("config/local.toml", b"old-pack")]);
        write_fixture_registry(&stage, vec![
            entry("config/local.toml", b"pack-updated"),
            entry("config/untracked.toml", b"pack-new")
        ]);

        let mut backed_up = Vec::new();
        let mut published = Vec::new();
        let summary = reconcile_update(&game, &stage, &backup, &mut backed_up, &mut published).unwrap();
        assert_eq!(fs::read(game.join("config/local.toml")).unwrap(), b"user-edited");
        assert_eq!(fs::read(game.join("config/untracked.toml")).unwrap(), b"user-owned");
        assert_eq!(summary["preserved_user_files"], 2);
        let current = read_registry(&game).unwrap();
        assert!(current.entries.is_empty(), "preserved files must no longer be considered pack-managed");
        fs::remove_dir_all(root).unwrap();
    }
}
