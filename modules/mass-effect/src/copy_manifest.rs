//! Safe expansion and staging for Project Milan CopyManifest entries.
use std::{collections::HashMap, fs::{self, File}, io::{self, Read}, path::{Path, PathBuf}, sync::atomic::{AtomicU64, Ordering}};
use crate::source::{resolve_vanilla_source, VanillaDatabase, VanillaSourceOrigin};
use md5::{Digest, Md5};
static SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyManifest {
    pub source_subfolder: String,
    pub destination_subfolder: String,
    pub files: Vec<String>,
    pub use_relative_pathing: bool,
    pub extra_patterns: Vec<String>,
}
impl CopyManifest {
    pub fn new(source: impl Into<String>, destination: impl Into<String>, files: Vec<String>) -> Self {
        Self { source_subfolder: source.into(), destination_subfolder: destination.into(), files, use_relative_pathing: true, extra_patterns: Vec::new() }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedCopy { pub destination: PathBuf, pub source: PathBuf }
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CopyPlan {
    pub copies: Vec<PlannedCopy>,
    pub missing_required: Vec<String>,
    pub missing_optional_localizations: Vec<String>,
    pub modified_optional_localizations: Vec<String>,
    pub skipped_drm_files: Vec<String>,
    pub unavailable_languages: Vec<String>,
    pub left_in_source: Vec<PlannedCopy>,
}

/// Inputs which affect upstream Project Milan copy planning beyond the raw
/// CopyManifest entries. File lists use installation-relative slash paths.
#[derive(Debug, Clone, Default)]
pub struct CopyPlanOptions {
    /// VO languages selected for the standalone LMP installation (e.g. INT, DEU).
    pub localizations: Vec<String>,
    /// Files installed by the Project Milan mod; these must not be copied from LE3.
    pub mod_outputs: Vec<String>,
    /// MilanDelta destination filenames; patched files cannot be left in LE3 for slash builds.
    pub delta_filenames: Vec<String>,
    /// Slash-generation mode: retain unmodified basegame TFC sources outside staging.
    pub leave_basegame_tfcs_in_source: bool,
}

impl CopyPlan {
    /// Backwards-compatible basic planner. Use build_with_options for full
    /// Project Milan localization/mod-output planning.
    pub fn build<F>(root: &Path, manifests: &[CopyManifest], is_vanilla: F) -> Result<Self, String>
    where F: FnMut(&Path) -> bool {
        Self::build_with_options(root, manifests, &CopyPlanOptions::default(), is_vanilla)
    }

    /// Build the source-to-destination inventory in manifest order. The callback
    /// must check candidate files against the verified LE3 MD5T database.
    pub fn build_with_options<F>(root: &Path, manifests: &[CopyManifest], options: &CopyPlanOptions, mut is_vanilla: F) -> Result<Self, String>
    where F: FnMut(&Path) -> bool {
        let meta = fs::symlink_metadata(root).map_err(|e| e.to_string())?;
        if meta.file_type().is_symlink() || !meta.is_dir() { return Err("LE3 source root must be a real directory".into()); }
        let root = root.canonicalize().map_err(|e| e.to_string())?;
        let files = scan(&root)?;
        let mut names: HashMap<String, Vec<PathBuf>> = HashMap::new();
        for file in &files {
            if let Some(name) = file.file_name().and_then(|x| x.to_str()) { names.entry(name.to_ascii_lowercase()).or_default().push(file.clone()); }
        }
        let mut plan = Self::default();
        let mut indices = HashMap::new();
        let mut unavailable = std::collections::BTreeSet::<String>::new();
        let mod_outputs: std::collections::HashSet<String> = options.mod_outputs.iter().map(|x| key_path(x)).collect();
        let delta_filenames: std::collections::HashSet<String> = options.delta_filenames.iter().map(|x| x.to_ascii_lowercase()).collect();
        for manifest in manifests {
            let src = valid(&manifest.source_subfolder)?;
            let dst = valid(&manifest.destination_subfolder)?;
            let folder = root.join(&src);
            let meta = fs::symlink_metadata(&folder).map_err(|e| format!("missing CopyManifest source folder {}: {e}", folder.display()))?;
            if meta.file_type().is_symlink() || !meta.is_dir() { return Err(format!("CopyManifest source is not a real directory: {}", folder.display())); }

            for requested in &manifest.files {
                let requested = valid(requested)?;
                let name = requested.file_name().and_then(|x| x.to_str()).ok_or("invalid manifest filename")?;
                let mut matches = names.get(&name.to_ascii_lowercase()).cloned().unwrap_or_default();
                matches.retain(|p| p.starts_with(&src));
                if matches.is_empty() {
                    let stem = requested.file_stem().and_then(|x| x.to_str()).unwrap_or_default().to_ascii_lowercase();
                    let ext = requested.extension().and_then(|x| x.to_str()).unwrap_or_default();
                    let prefix = format!("{stem}_");
                    matches = files.iter().filter(|p| {
                        if !p.starts_with(&src) { return false; }
                        let Some(n) = p.file_name().and_then(|x| x.to_str()) else { return false; };
                        let candidate = Path::new(n);
                        candidate.file_stem().and_then(|x| x.to_str()).unwrap_or_default().to_ascii_lowercase().starts_with(&prefix)
                            && candidate.extension().and_then(|x| x.to_str()).is_some_and(|x| x.eq_ignore_ascii_case(ext))
                            && is_vanilla(&root.join(p))
                    }).cloned().collect();
                    if matches.is_empty() {
                        let requested_text = requested.to_string_lossy().into_owned();
                        if is_optional_localization(&requested_text) {
                            plan.missing_optional_localizations.push(requested_text.clone());
                            if let Some(language) = localization_code(&requested_text) { unavailable.insert(language); }
                        } else if is_drm_file(&requested_text) {
                            plan.skipped_drm_files.push(requested_text);
                        } else {
                            plan.missing_required.push(requested_text);
                        }
                        continue;
                    }
                }
                for source in matches {
                    let tail = if manifest.use_relative_pathing { source.strip_prefix(&src).map_err(|e| e.to_string())?.to_path_buf() }
                        else { PathBuf::from(source.file_name().ok_or("source has no filename")?) };
                    let destination = dst.join(tail);
                    let destination_text = destination.to_string_lossy().replace('\\', "/");
                    if mod_outputs.contains(&key_path(&destination_text)) { continue; }
                    insert(&mut plan, &mut indices, destination, source);
                }

                // Explicit PCC/AFC files pull both supported Unreal localization
                // naming styles for every selected VO language, just like upstream.
                let ext = requested.extension().and_then(|x| x.to_str()).unwrap_or_default();
                if ext.eq_ignore_ascii_case("pcc") || ext.eq_ignore_ascii_case("afc") {
                    if let Some(base_source) = names.get(&name.to_ascii_lowercase()).and_then(|xs| xs.iter().find(|p| p.starts_with(&src))) {
                        let parent = root.join(base_source.parent().unwrap_or(Path::new("")));
                        let stem = base_source.file_stem().and_then(|x| x.to_str()).unwrap_or_default();
                        for language in &options.localizations {
                            for localized_name in [format!("{stem}_LOC_{language}.{ext}"), format!("{stem}_{language}.{ext}")] {
                                let candidate = parent.join(&localized_name);
                                if !candidate.is_file() { continue; }
                                let rel = candidate.strip_prefix(&root).map_err(|e| e.to_string())?.to_path_buf();
                                let tail = if manifest.use_relative_pathing { rel.strip_prefix(&src).map_err(|e| e.to_string())?.to_path_buf() }
                                    else { PathBuf::from(candidate.file_name().ok_or("localized source has no filename")?) };
                                let destination = dst.join(tail);
                                let destination_text = destination.to_string_lossy().replace('\\', "/");
                                if mod_outputs.contains(&key_path(&destination_text)) { continue; }
                                // As upstream does, include the candidate here and defer vanilla/backup
                                // resolution to the source-check stage. MD5T absence alone does not prove
                                // that no clean backup copy is available.
                                insert(&mut plan, &mut indices, destination, rel);
                            }
                        }
                    }
                }
            }

            for pattern in &manifest.extra_patterns {
                let ext = pattern.strip_prefix("*.").filter(|x| !x.is_empty()).ok_or_else(|| format!("unsupported CopyManifest pattern: {pattern}"))?;
                for source in &files {
                    if source.starts_with(&src) && source.extension().and_then(|x| x.to_str()).is_some_and(|x| x.eq_ignore_ascii_case(ext)) && is_vanilla(&root.join(source)) {
                        let tail = if manifest.use_relative_pathing { source.strip_prefix(&src).map_err(|e| e.to_string())?.to_path_buf() }
                            else { PathBuf::from(source.file_name().ok_or("source has no filename")?) };
                        insert(&mut plan, &mut indices, dst.join(tail), source.clone());
                    }
                }
            }
        }

        // If any optional localization file is missing or has no vanilla source,
        // upstream drops that entire language rather than producing a partial VO set.
        let unavailable = unavailable.into_iter().filter(|language| {
            plan.copies.iter().any(|copy| {
                localization_code(&copy.destination.to_string_lossy()).as_deref() == Some(language.as_str())
            })
        }).collect::<std::collections::BTreeSet<_>>();
        if !unavailable.is_empty() {
            plan.copies.retain(|copy| {
                localization_code(&copy.destination.to_string_lossy())
                    .is_none_or(|language| !unavailable.contains(&language))
            });
            plan.unavailable_languages = unavailable.into_iter().collect();
        }
        plan.missing_optional_localizations.sort();
        plan.missing_optional_localizations.dedup();

        // Project Milan mod outputs supersede LE3 copies. TFCs can be left in the
        // source tree only in slash-generation mode, never staged into the target.
        let mut retained = Vec::with_capacity(plan.copies.len());
        for copy in plan.copies.drain(..) {
            let key = key_path(&copy.destination.to_string_lossy());
            if mod_outputs.contains(&key) { continue; }
            let filename = copy.destination.file_name().and_then(|name| name.to_str()).unwrap_or_default().to_ascii_lowercase();
            if options.leave_basegame_tfcs_in_source && is_basegame_tfc(&copy.destination) && !delta_filenames.contains(&filename) {
                plan.left_in_source.push(copy);
            } else {
                retained.push(copy);
            }
        }
        plan.copies = retained;
        Ok(plan)
    }
}

impl CopyPlan {
    /// Mirrors the upstream optional-localization source check. The resolver
    /// must search both the installed LE3 files and the verified LE3 backup.
    /// If any optional file in a language has no vanilla source, every copied
    /// localization for that language is removed from the plan.
    pub fn validate_optional_localization_sources<G>(
        &mut self,
        mut try_vanilla_source: G,
    ) -> Result<(), String>
    where
        G: FnMut(&Path) -> Result<(), String>,
    {
        let mut unavailable = std::collections::BTreeMap::<String, Vec<String>>::new();
        for copy in &self.copies {
            let destination = copy.destination.to_string_lossy().into_owned();
            if !is_optional_localization(&destination) { continue; }
            if try_vanilla_source(&copy.source).is_err() {
                let language = localization_code(&destination)
                    .ok_or_else(|| format!("cannot determine localization language for {destination}"))?;
                unavailable.entry(language).or_default().push(destination);
            }
        }

        for (language, mut modified) in unavailable {
            modified.sort();
            modified.dedup();
            self.modified_optional_localizations.extend(modified);
            self.unavailable_languages.push(language);
        }
        self.unavailable_languages.sort();
        self.unavailable_languages.dedup();

        let unavailable = self.unavailable_languages.iter().cloned().collect::<std::collections::HashSet<_>>();
        self.copies.retain(|copy| {
            localization_code(&copy.destination.to_string_lossy())
                .is_none_or(|language| !unavailable.contains(&language))
        });
        self.modified_optional_localizations.sort();
        self.modified_optional_localizations.dedup();
        Ok(())
    }
}

/// A copy whose vanilla bytes have been resolved from either the selected LE3
/// installation or its verified backup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedPlannedCopy {
    pub destination: PathBuf,
    /// Path relative to source_root.
    pub source: PathBuf,
    /// Canonical LE3 or backup root containing source.
    pub source_root: PathBuf,
    /// Effective vanilla byte length. This can be shorter than the file when
    /// the resolver strips a verified trailing MEM marker.
    pub source_length: u64,
    pub source_origin: VanillaSourceOrigin,
    /// Accepted MD5T hashes for the effective source length; empty for TFC/AFC,
    /// unchecked files, or paths absent from the vanilla database.
    pub expected_md5s: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ResolvedCopyPlan {
    /// Files copied into the standalone target.
    pub copies: Vec<ResolvedPlannedCopy>,
    /// TFCs retained in the original LE3 tree for slash generation; never staged.
    pub left_in_source: Vec<ResolvedPlannedCopy>,
    pub unavailable_languages: Vec<String>,
    pub modified_optional_localizations: Vec<String>,
}

/// Resolve every planned source through the official MD5T database and
/// optional LE3 backup. Required-file failures abort planning; optional
/// localization failures remove that entire language, matching upstream.
pub fn resolve_copy_sources(
    plan: &CopyPlan,
    game_root: &Path,
    backup_root: Option<&Path>,
    database: &VanillaDatabase,
    extra_unchecked: &[&str],
    mem_marker: &[u8],
) -> Result<ResolvedCopyPlan, String> {
    real_dir(game_root, "LE3 source root")?;
    if let Some(root) = backup_root { real_dir(root, "LE3 backup root")?; }
    let game_root_canonical = game_root.canonicalize().map_err(|e| format!("cannot resolve LE3 source root: {e}"))?;
    let backup_root_canonical = backup_root.map(|root| root.canonicalize().map_err(|e| format!("cannot resolve LE3 backup root: {e}"))).transpose()?;
    let mut resolved = ResolvedCopyPlan::default();
    let mut unavailable = std::collections::BTreeMap::<String, Vec<String>>::new();
    let mut required_errors = Vec::new();

    for copy in &plan.copies {
        let relative = copy.source.to_string_lossy().replace('\\', "/");
        match resolve_vanilla_source(game_root, backup_root, &relative, database, extra_unchecked, mem_marker) {
            Ok(source) => {
                let source_root = if source.origin == VanillaSourceOrigin::Backup {
                    backup_root_canonical.as_ref().ok_or("resolver returned a backup source without a backup root")?.clone()
                } else {
                    game_root_canonical.clone()
                };
                resolved.copies.push(ResolvedPlannedCopy {
                    destination: copy.destination.clone(),
                    source: copy.source.clone(),
                    source_root,
                    source_length: source.length,
                    source_origin: source.origin,
                    expected_md5s: expected_md5s(database, &relative, source.length, source.origin),
                });
            }
            Err(problem) if is_optional_localization(&copy.destination.to_string_lossy()) => {
                if let Some(language) = localization_code(&copy.destination.to_string_lossy()) {
                    unavailable.entry(language).or_default().push(copy.destination.to_string_lossy().into_owned());
                } else {
                    required_errors.push(format!("cannot identify language for {}: {problem}", copy.destination.display()));
                }
            }
            Err(problem) => required_errors.push(problem),
        }
    }

    for copy in &plan.left_in_source {
        let relative = copy.source.to_string_lossy().replace('\\', "/");
        match resolve_vanilla_source(game_root, backup_root, &relative, database, extra_unchecked, mem_marker) {
            Ok(source) => {
                let source_root = if source.origin == VanillaSourceOrigin::Backup {
                    backup_root_canonical.as_ref().ok_or("resolver returned a backup source without a backup root")?.clone()
                } else {
                    game_root_canonical.clone()
                };
                resolved.left_in_source.push(ResolvedPlannedCopy {
                    destination: copy.destination.clone(),
                    source: copy.source.clone(),
                    source_root,
                    source_length: source.length,
                    source_origin: source.origin,
                    expected_md5s: expected_md5s(database, &relative, source.length, source.origin),
                });
            }
            Err(problem) => required_errors.push(problem),
        }
    }

    if !required_errors.is_empty() {
        return Err(format!("LE3 source preflight failed: {}", required_errors.join("; ")));
    }
    for (language, mut modified) in unavailable {
        modified.sort();
        modified.dedup();
        resolved.modified_optional_localizations.extend(modified);
        resolved.unavailable_languages.push(language);
    }
    resolved.unavailable_languages.extend(plan.unavailable_languages.iter().cloned());
    resolved.modified_optional_localizations.extend(plan.modified_optional_localizations.iter().cloned());
    resolved.unavailable_languages.sort();
    resolved.unavailable_languages.dedup();
    resolved.modified_optional_localizations.sort();
    resolved.modified_optional_localizations.dedup();

    let unavailable = resolved.unavailable_languages.iter().cloned().collect::<std::collections::HashSet<_>>();
    resolved.copies.retain(|copy| {
        localization_code(&copy.destination.to_string_lossy())
            .is_none_or(|language| !unavailable.contains(&language))
    });
    Ok(resolved)
}

/// Stage already-resolved vanilla copies. Sources are accepted only from the
/// selected LE3 root or its explicitly supplied backup; only source_length
/// bytes are copied, so a verified MEM marker is never staged.
pub fn stage_resolved_copies(
    staging: &Path,
    game_root: &Path,
    backup_root: Option<&Path>,
    copies: &[ResolvedPlannedCopy],
) -> Result<(), String> {
    real_dir(staging, "staging root")?;
    real_dir(game_root, "LE3 source root")?;
    if let Some(root) = backup_root { real_dir(root, "LE3 backup root")?; }
    let staging = staging.canonicalize().map_err(|e| e.to_string())?;
    let game_root = game_root.canonicalize().map_err(|e| format!("cannot resolve LE3 source root: {e}"))?;
    let backup_root = backup_root.map(|root| root.canonicalize().map_err(|e| format!("cannot resolve LE3 backup root: {e}"))).transpose()?;

    for copy in copies {
        let source_root = copy.source_root.canonicalize().map_err(|e| format!("cannot resolve planned source root: {e}"))?;
        if source_root != game_root && backup_root.as_ref() != Some(&source_root) {
            return Err(format!("planned source root is neither LE3 nor its backup: {}", source_root.display()));
        }
        let source = checked_file(&source_root, &copy.source)?;
        let actual_size = fs::metadata(&source).map_err(|e| e.to_string())?.len();
        if copy.source_length > actual_size {
            return Err(format!("planned source length exceeds {} bytes for {}", actual_size, source.display()));
        }
        let destination = staging.join(valid(&copy.destination.to_string_lossy())?);
        let parent = destination.parent().ok_or("destination has no parent")?;
        create_dirs_checked(&staging, parent)?;
        if fs::symlink_metadata(&destination).is_ok() {
            return Err(format!("staging destination already exists: {}", destination.display()));
        }
        let temp = parent.join(format!(".ferrum-copy-{}-{}.tmp", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let result = (|| {
            let input = File::open(&source).map_err(|e| e.to_string())?;
            let mut output = File::options().write(true).create_new(true).open(&temp).map_err(|e| e.to_string())?;
            let mut limited = input.take(copy.source_length);
            let copied = io::copy(&mut limited, &mut output).map_err(|e| e.to_string())?;
            if copied != copy.source_length {
                return Err(format!("source changed while staging: expected {} bytes, copied {copied}", copy.source_length));
            }
            output.sync_all().map_err(|e| e.to_string())?;
            drop(output);
            if !copy.expected_md5s.is_empty() {
                let actual_md5 = hash_file_md5(&temp)?;
                if !copy.expected_md5s.iter().any(|expected| expected.eq_ignore_ascii_case(&actual_md5)) {
                    return Err(format!("staged source MD5 mismatch for {}: found {actual_md5}", copy.destination.display()));
                }
            }
            fs::rename(&temp, &destination).map_err(|e| e.to_string())
        })();
        if result.is_err() { let _ = fs::remove_file(&temp); }
        result.map_err(|e| format!("cannot stage {}: {e}", copy.destination.display()))?;
    }
    Ok(())
}

/// Copies plain files into an InstallTransaction staging directory only.
/// Delta/package/TLK/licensee/slash processing must be applied by later stages.
pub fn stage_unmodified_copies(root: &Path, staging: &Path, copies: &[PlannedCopy]) -> Result<(), String> {
    real_dir(root, "LE3 source")?; real_dir(staging, "staging root")?;
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let staging = staging.canonicalize().map_err(|e| e.to_string())?;
    for copy in copies {
        let source = checked_file(&root, &copy.source)?;
        let destination = staging.join(valid(&copy.destination.to_string_lossy())?);
        let parent = destination.parent().ok_or("destination has no parent")?;
        create_dirs_checked(&staging, parent)?;
        if fs::symlink_metadata(&destination).is_ok() { return Err(format!("staging destination already exists: {}", destination.display())); }
        let temp = parent.join(format!(".ferrum-copy-{}-{}.tmp", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let result = (|| {
            let mut input = File::open(&source).map_err(|e| e.to_string())?;
            let mut output = File::options().write(true).create_new(true).open(&temp).map_err(|e| e.to_string())?;
            io::copy(&mut input, &mut output).map_err(|e| e.to_string())?;
            output.sync_all().map_err(|e| e.to_string())?;
            drop(output);
            fs::rename(&temp, &destination).map_err(|e| e.to_string())
        })();
        if result.is_err() { let _ = fs::remove_file(&temp); }
        result.map_err(|e| format!("cannot stage {}: {e}", copy.destination.display()))?;
    }
    Ok(())
}

fn expected_md5s(database: &VanillaDatabase, relative: &str, length: u64, origin: VanillaSourceOrigin) -> Vec<String> {
    if matches!(origin, VanillaSourceOrigin::Unchecked | VanillaSourceOrigin::NotInDatabase) {
        return Vec::new();
    }
    let extension = Path::new(relative).extension().and_then(|value| value.to_str()).unwrap_or_default();
    if extension.eq_ignore_ascii_case("tfc") || extension.eq_ignore_ascii_case("afc") {
        return Vec::new();
    }
    database.records(relative).unwrap_or(&[])
        .iter()
        .filter(|record| record.size == length)
        .map(|record| record.md5.clone())
        .collect()
}

fn hash_file_md5(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|e| format!("cannot open staged source for MD5: {e}"))?;
    let mut hasher = Md5::new();
    let mut buffer = [0u8; 1024 * 1024];
    loop {
        let count = file.read(&mut buffer).map_err(|e| format!("cannot hash staged source: {e}"))?;
        if count == 0 { break; }
        hasher.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn key_path(value: &str) -> String {
    value.replace('\\', "/").trim_start_matches("./").to_ascii_lowercase()
}

pub(crate) fn is_optional_localization(path: &str) -> bool {
    localization_code(path).is_some_and(|language| language != "INT")
}

fn is_drm_file(path: &str) -> bool {
    Path::new(path).file_name().and_then(|name| name.to_str()).is_some_and(|name| {
        name.eq_ignore_ascii_case("Activation.dll") || name.eq_ignore_ascii_case("Activation64.dll")
    })
}

pub(crate) fn localization_code(path: &str) -> Option<String> {
    let name = Path::new(path).file_name()?.to_str()?;
    let stem = Path::new(name).file_stem()?.to_str()?.to_ascii_uppercase();
    let language = if let Some((_, suffix)) = stem.rsplit_once("_LOC_") {
        suffix
    } else {
        stem.rsplit_once('_')?.1
    };
    matches!(language, "DEU" | "ESN" | "FRA" | "INT" | "ITA" | "JPN" | "POL" | "RUS")
        .then(|| language.to_string())
}

fn is_basegame_tfc(path: &Path) -> bool {
    let normalized = path.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    normalized.starts_with("biogame/cookedpcconsole/") && normalized.ends_with(".tfc")
}

fn insert(plan: &mut CopyPlan, indices: &mut HashMap<String, usize>, destination: PathBuf, source: PathBuf) {
    let key = destination.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    let entry = PlannedCopy { destination, source };
    if let Some(index) = indices.get(&key).copied() { plan.copies[index] = entry; }
    else { indices.insert(key, plan.copies.len()); plan.copies.push(entry); }
}
fn valid(value: &str) -> Result<PathBuf, String> {
    crate::validate_relative_path(value).map_err(|error| format!("unsafe manifest path {value:?}: {error}"))
}
fn scan(root: &Path) -> Result<Vec<PathBuf>, String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
        for item in fs::read_dir(dir).map_err(|e| e.to_string())? {
            let path = item.map_err(|e| e.to_string())?.path();
            let m = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
            if m.file_type().is_symlink() { return Err(format!("source tree contains symlink: {}", path.display())); }
            if m.is_dir() { walk(root, &path, out)?; } else if m.is_file() { out.push(path.strip_prefix(root).map_err(|e| e.to_string())?.to_path_buf()); }
        }
        Ok(())
    }
    let mut out = Vec::new(); walk(root, root, &mut out)?;
    out.sort_by_key(|p| p.to_string_lossy().to_ascii_lowercase()); Ok(out)
}
fn real_dir(path: &Path, label: &str) -> Result<(), String> {
    let m = fs::symlink_metadata(path).map_err(|e| format!("cannot inspect {label}: {e}"))?;
    if m.file_type().is_symlink() || !m.is_dir() { return Err(format!("{label} must be a real directory")); } Ok(())
}
fn checked_file(root: &Path, relative: &Path) -> Result<PathBuf, String> {
    let rel = valid(&relative.to_string_lossy())?; let mut path = root.to_path_buf();
    for c in rel.components() {
        path.push(c.as_os_str()); let m = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        if m.file_type().is_symlink() { return Err(format!("source path traverses symlink: {}", path.display())); }
    }
    if !path.is_file() { return Err(format!("source is not a regular file: {}", path.display())); } Ok(path)
}
fn create_dirs_checked(root: &Path, directory: &Path) -> Result<(), String> {
    let rel = directory.strip_prefix(root).map_err(|_| "destination escaped staging root")?;
    let mut current = root.to_path_buf();
    for component in rel.components() {
        current.push(component.as_os_str());
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(format!("unsafe staging directory: {}", current.display()));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match fs::create_dir(&current) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(format!("cannot create staging directory {}: {error}", current.display())),
                }
                let metadata = fs::symlink_metadata(&current).map_err(|e| e.to_string())?;
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(format!("unsafe staging directory: {}", current.display()));
                }
            }
            Err(error) => return Err(format!("cannot inspect staging directory {}: {error}", current.display())),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::VanillaFileRecord;
    use std::time::{SystemTime, UNIX_EPOCH};
    fn temp() -> PathBuf { std::env::temp_dir().join(format!("ferrum-copy-{}-{}", std::process::id(), SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos())) }
    #[test]
    fn expands_explicit_files_and_vanilla_patterns() {
        let root=temp(); fs::create_dir_all(root.join("Cooked/sub")).unwrap();
        fs::write(root.join("Cooked/Core.pcc"), b"core").unwrap(); fs::write(root.join("Cooked/A.tfc"), b"a").unwrap();
        fs::write(root.join("Cooked/sub/B.tfc"), b"b").unwrap(); fs::write(root.join("Cooked/Textures_DLC_MOD.tfc"), b"mod").unwrap();
        let mut m=CopyManifest::new("Cooked","BioGame/CookedPCConsole",vec!["Core.pcc".into()]); m.use_relative_pathing=false; m.extra_patterns=vec!["*.tfc".into()];
        let p=CopyPlan::build(&root,&[m],|p| !p.to_string_lossy().contains("_MOD")).unwrap();
        assert_eq!(p.copies.len(),3); assert!(p.copies.iter().any(|x|x.source.ends_with("sub/B.tfc")));
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn reports_missing_required_files() {
        let root=temp(); fs::create_dir_all(root.join("Binaries")).unwrap();
        let m=CopyManifest::new("Binaries","Binaries",vec!["missing.dll".into()]);
        assert_eq!(CopyPlan::build(&root,&[m], |_| true).unwrap().missing_required,vec!["missing.dll"]);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn adds_selected_localizations_skips_mod_outputs_and_leaves_basegame_tfcs() {
        let root=temp();
        fs::create_dir_all(root.join("Cooked")).unwrap();
        fs::write(root.join("Cooked/Core.pcc"), b"core").unwrap();
        fs::write(root.join("Cooked/Core_LOC_INT.pcc"), b"loc-prefix").unwrap();
        fs::write(root.join("Cooked/Core_INT.pcc"), b"loc-suffix").unwrap();
        fs::write(root.join("Cooked/Textures.tfc"), b"texture").unwrap();
        let mut manifest=CopyManifest::new("Cooked","BioGame/CookedPCConsole",vec!["Core.pcc".into()]);
        manifest.use_relative_pathing=false;
        manifest.extra_patterns=vec!["*.tfc".into()];
        let options=CopyPlanOptions {
            localizations: vec!["INT".into()],
            mod_outputs: vec!["BioGame/CookedPCConsole/Core_LOC_INT.pcc".into()],
            leave_basegame_tfcs_in_source: true,
            ..Default::default()
        };
        let plan=CopyPlan::build_with_options(&root,&[manifest],&options, |_| true).unwrap();
        assert!(plan.copies.iter().any(|x|x.destination.ends_with("Core.pcc")));
        assert!(plan.copies.iter().any(|x|x.destination.ends_with("Core_INT.pcc")));
        assert!(!plan.copies.iter().any(|x|x.destination.ends_with("Core_LOC_INT.pcc")));
        assert_eq!(plan.left_in_source.len(),1);
        assert!(plan.left_in_source[0].source.ends_with("Textures.tfc"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn fresh_install_copy_plan_stages_basegame_tfcs() {
        let root = temp();
        fs::create_dir_all(root.join("Cooked/sub")).unwrap();
        fs::write(root.join("Cooked/Core.pcc"), b"core").unwrap();
        fs::write(root.join("Cooked/Textures.tfc"), b"texture").unwrap();
        fs::write(root.join("Cooked/sub/Textures2.tfc"), b"texture2").unwrap();
        let mut manifest = CopyManifest::new("Cooked", "BioGame/CookedPCConsole", vec!["Core.pcc".into()]);
        manifest.use_relative_pathing = false;
        manifest.extra_patterns = vec!["*.tfc".into()];
        let options = CopyPlanOptions {
            localizations: vec!["INT".into()],
            leave_basegame_tfcs_in_source: false,
            ..Default::default()
        };
        let plan = CopyPlan::build_with_options(&root, &[manifest], &options, |_| true).unwrap();
        assert_eq!(plan.left_in_source.len(), 0);
        assert!(plan.copies.iter().any(|copy| copy.destination.ends_with("Textures.tfc")));
        assert!(plan.copies.iter().any(|copy| copy.destination.ends_with("sub/Textures2.tfc")));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_optional_localization_drops_the_entire_language() {
        let root=temp();
        fs::create_dir_all(root.join("Cooked")).unwrap();
        fs::write(root.join("Cooked/Core.pcc"), b"core").unwrap();
        fs::write(root.join("Cooked/Core_FRA.pcc"), b"french-core").unwrap();
        let manifest=CopyManifest::new("Cooked","BioGame/CookedPCConsole",vec!["Core.pcc".into(),"Voice_FRA.pcc".into()]);
        let options=CopyPlanOptions {
            localizations: vec!["FRA".into()],
            ..Default::default()
        };
        let plan=CopyPlan::build_with_options(&root,&[manifest],&options, |_| true).unwrap();
        assert_eq!(plan.unavailable_languages,vec!["FRA"]);
        assert_eq!(plan.missing_optional_localizations,vec!["Voice_FRA.pcc"]);
        assert!(!plan.copies.iter().any(|x|x.destination.to_string_lossy().contains("_FRA.")));
        assert!(plan.copies.iter().any(|x|x.destination.ends_with("Core.pcc")));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unavailable_vanilla_localization_removes_the_whole_language() {
        let root=temp();
        fs::create_dir_all(root.join("Cooked")).unwrap();
        fs::write(root.join("Cooked/Core.pcc"), b"core").unwrap();
        fs::write(root.join("Cooked/Core_FRA.pcc"), b"localized-core").unwrap();
        fs::write(root.join("Cooked/Voice_FRA.pcc"), b"modified-voice").unwrap();
        let manifest=CopyManifest::new("Cooked","BioGame/CookedPCConsole",vec!["Core.pcc".into(),"Voice_FRA.pcc".into()]);
        let options=CopyPlanOptions { localizations: vec!["FRA".into()], ..Default::default() };
        let mut plan=CopyPlan::build_with_options(&root,&[manifest],&options, |_| true).unwrap();
        plan.validate_optional_localization_sources(
            |path| if path.ends_with("Voice_FRA.pcc") { Err("no backup".into()) } else { Ok(()) },
        ).unwrap();
        assert!(plan.copies.iter().any(|x|x.destination.ends_with("Core.pcc")));
        assert!(!plan.copies.iter().any(|x|x.destination.to_string_lossy().contains("_FRA.")));
        assert_eq!(plan.unavailable_languages,vec!["FRA"]);
        assert_eq!(plan.modified_optional_localizations,vec!["BioGame/CookedPCConsole/Voice_FRA.pcc"]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn optional_localizations_and_drm_exceptions_match_upstream_rules() {
        let root=temp();
        fs::create_dir_all(root.join("Binaries")).unwrap();
        fs::write(root.join("Binaries/Core.pcc"),b"core").unwrap();
        fs::write(root.join("Binaries/Core_FRA.pcc"),b"french-core").unwrap();
        let manifest=CopyManifest::new(
            "Binaries",
            "Binaries",
            vec!["missing.dll".into(),"Activation.dll".into(),"Core.pcc".into(),"Voice_FRA.pcc".into(),"Voice_INT.pcc".into()],
        );
        let options=CopyPlanOptions { localizations: vec!["FRA".into()], ..Default::default() };
        let plan=CopyPlan::build_with_options(&root,&[manifest],&options, |_| true).unwrap();
        assert_eq!(plan.missing_required,vec!["missing.dll","Voice_INT.pcc"]);
        assert_eq!(plan.skipped_drm_files,vec!["Activation.dll"]);
        assert_eq!(plan.missing_optional_localizations,vec!["Voice_FRA.pcc"]);
        assert_eq!(plan.unavailable_languages,vec!["FRA"]);
        fs::remove_dir_all(root).unwrap();
    }

    fn vanilla_record(bytes: &[u8]) -> VanillaFileRecord {
        use md5::{Digest, Md5};
        VanillaFileRecord { size: bytes.len() as u64, md5: format!("{:x}", Md5::digest(bytes)) }
    }

    #[test]
    fn resolves_backup_sources_and_stages_the_verified_backup_bytes() {
        let root=temp();
        let game=root.join("game");
        let backup=root.join("backup");
        let staging=root.join("staging");
        fs::create_dir_all(game.join("Cooked")).unwrap();
        fs::create_dir_all(backup.join("Cooked")).unwrap();
        fs::create_dir_all(&staging).unwrap();
        fs::write(game.join("Cooked/Core.pcc"),b"modified").unwrap();
        fs::write(backup.join("Cooked/Core.pcc"),b"vanilla").unwrap();
        let manifest=CopyManifest::new("Cooked","BioGame/CookedPCConsole",vec!["Core.pcc".into()]);
        let plan=CopyPlan::build(&game,&[manifest], |_| true).unwrap();
        let mut database=VanillaDatabase::default();
        database.insert("Cooked/Core.pcc",vanilla_record(b"vanilla")).unwrap();
        let resolved=resolve_copy_sources(&plan,&game,Some(&backup),&database,&[],b"").unwrap();
        assert_eq!(resolved.copies.len(),1);
        assert_eq!(resolved.copies[0].source_origin,VanillaSourceOrigin::Backup);
        stage_resolved_copies(&staging,&game,Some(&backup),&resolved.copies).unwrap();
        assert_eq!(fs::read(staging.join("BioGame/CookedPCConsole/Core.pcc")).unwrap(),b"vanilla");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn resolved_staging_strips_verified_mem_marker() {
        let root=temp();
        let game=root.join("game");
        let staging=root.join("staging");
        fs::create_dir_all(game.join("Cooked")).unwrap();
        fs::create_dir_all(&staging).unwrap();
        fs::write(game.join("Cooked/Core.pcc"),b"vanillaMEM!").unwrap();
        let manifest=CopyManifest::new("Cooked","BioGame/CookedPCConsole",vec!["Core.pcc".into()]);
        let plan=CopyPlan::build(&game,&[manifest], |_| true).unwrap();
        let mut database=VanillaDatabase::default();
        database.insert("Cooked/Core.pcc",vanilla_record(b"vanilla")).unwrap();
        let resolved=resolve_copy_sources(&plan,&game,None,&database,&[],b"MEM!").unwrap();
        assert_eq!(resolved.copies[0].source_origin,VanillaSourceOrigin::GameWithoutMemMarker);
        assert_eq!(resolved.copies[0].source_length,7);
        stage_resolved_copies(&staging,&game,None,&resolved.copies).unwrap();
        assert_eq!(fs::read(staging.join("BioGame/CookedPCConsole/Core.pcc")).unwrap(),b"vanilla");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn resolved_staging_rechecks_md5_after_preflight() {
        let root=temp();
        let game=root.join("game");
        let staging=root.join("staging");
        fs::create_dir_all(game.join("Cooked")).unwrap();
        fs::create_dir_all(&staging).unwrap();
        fs::write(game.join("Cooked/Core.pcc"),b"vanilla").unwrap();
        let manifest=CopyManifest::new("Cooked","BioGame/CookedPCConsole",vec!["Core.pcc".into()]);
        let plan=CopyPlan::build(&game,&[manifest], |_| true).unwrap();
        let mut database=VanillaDatabase::default();
        database.insert("Cooked/Core.pcc",vanilla_record(b"vanilla")).unwrap();
        let resolved=resolve_copy_sources(&plan,&game,None,&database,&[],b"").unwrap();
        fs::write(game.join("Cooked/Core.pcc"),b"changed").unwrap();
        assert!(stage_resolved_copies(&staging,&game,None,&resolved.copies).is_err());
        assert!(!staging.join("BioGame/CookedPCConsole/Core.pcc").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn resolves_retained_slash_tfcs_and_keeps_delta_tfcs_in_copy_plan() {
        let root=temp();
        let game=root.join("game");
        fs::create_dir_all(game.join("Cooked")).unwrap();
        fs::write(game.join("Cooked/Used.tfc"),b"texture").unwrap();
        fs::write(game.join("Cooked/Patched.tfc"),b"patchme").unwrap();
        let mut manifest=CopyManifest::new("Cooked","BioGame/CookedPCConsole",vec![]);
        manifest.use_relative_pathing=false;
        manifest.extra_patterns=vec!["*.tfc".into()];
        let options=CopyPlanOptions {
            delta_filenames: vec!["Patched.tfc".into()],
            leave_basegame_tfcs_in_source: true,
            ..Default::default()
        };
        let plan=CopyPlan::build_with_options(&game,&[manifest],&options, |_| true).unwrap();
        assert_eq!(plan.copies.len(),1);
        assert!(plan.copies[0].source.ends_with("Patched.tfc"));
        assert_eq!(plan.left_in_source.len(),1);
        assert!(plan.left_in_source[0].source.ends_with("Used.tfc"));
        let mut database=VanillaDatabase::default();
        database.insert("Cooked/Used.tfc",VanillaFileRecord{size:7,md5:String::new()}).unwrap();
        database.insert("Cooked/Patched.tfc",VanillaFileRecord{size:7,md5:String::new()}).unwrap();
        let resolved=resolve_copy_sources(&plan,&game,None,&database,&[],b"").unwrap();
        assert_eq!(resolved.copies.len(),1);
        assert_eq!(resolved.left_in_source.len(),1);
        assert!(resolved.left_in_source[0].source.ends_with("Used.tfc"));
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn resolved_staging_rejects_symlinked_destination_parent() {
        use std::os::unix::fs::symlink;
        let root=temp();
        let game=root.join("game");
        let staging=root.join("staging");
        let outside=root.join("outside");
        fs::create_dir_all(&game).unwrap();
        fs::create_dir_all(&staging).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(game.join("Core.pcc"),b"data").unwrap();
        symlink(&outside,staging.join("BioGame")).unwrap();
        let copy=ResolvedPlannedCopy {
            destination: PathBuf::from("BioGame/CookedPCConsole/Core.pcc"),
            source: PathBuf::from("Core.pcc"),
            source_root: game.canonicalize().unwrap(),
            source_length: 4,
            source_origin: VanillaSourceOrigin::Game,
            expected_md5s: Vec::new(),
        };
        assert!(stage_resolved_copies(&staging,&game,None,&[copy]).is_err());
        assert!(!outside.join("CookedPCConsole/Core.pcc").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stages_copy_without_touching_source_and_refuses_overwrite() {
        let root=temp(); let src=root.join("src"); let dst=root.join("dst"); fs::create_dir_all(&src).unwrap(); fs::create_dir_all(&dst).unwrap();
        fs::write(src.join("a"),b"original").unwrap(); let c=PlannedCopy{source:"a".into(),destination:"nested/a".into()};
        stage_unmodified_copies(&src,&dst,&[c.clone()]).unwrap(); assert_eq!(fs::read(dst.join("nested/a")).unwrap(),b"original");
        assert!(stage_unmodified_copies(&src,&dst,&[c]).is_err()); assert_eq!(fs::read(src.join("a")).unwrap(),b"original");
        fs::remove_dir_all(root).unwrap();
    }
}
