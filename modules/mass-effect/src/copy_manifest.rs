//! Safe expansion and staging for Project Milan CopyManifest entries.
use std::{collections::HashMap, fs::{self, File}, io, path::{Path, PathBuf}, sync::atomic::{AtomicU64, Ordering}};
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
pub struct CopyPlan { pub copies: Vec<PlannedCopy>, pub missing_required: Vec<String> }

impl CopyPlan {
    /// Build the source-to-destination inventory in manifest order. The callback
    /// must check candidate files against the verified LE3 MD5T database.
    pub fn build<F>(root: &Path, manifests: &[CopyManifest], mut is_vanilla: F) -> Result<Self, String>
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
                    if matches.is_empty() { plan.missing_required.push(requested.to_string_lossy().into_owned()); continue; }
                }
                for source in matches {
                    let tail = if manifest.use_relative_pathing { source.strip_prefix(&src).map_err(|e| e.to_string())?.to_path_buf() }
                        else { PathBuf::from(source.file_name().ok_or("source has no filename")?) };
                    insert(&mut plan, &mut indices, dst.join(tail), source);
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
        Ok(plan)
    }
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
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        check_dirs(&staging, parent)?;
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

fn insert(plan: &mut CopyPlan, indices: &mut HashMap<String, usize>, destination: PathBuf, source: PathBuf) {
    let key = destination.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
    let entry = PlannedCopy { destination, source };
    if let Some(index) = indices.get(&key).copied() { plan.copies[index] = entry; }
    else { indices.insert(key, plan.copies.len()); plan.copies.push(entry); }
}
fn valid(value: &str) -> Result<PathBuf, String> {
    if value.is_empty() || value.contains('\\') || value.contains('\0') { return Err("manifest path must be a non-empty relative slash path".into()); }
    let path = Path::new(value);
    if path.is_absolute() || path.components().any(|c| !matches!(c, std::path::Component::Normal(_))) { return Err(format!("unsafe manifest path: {value}")); }
    Ok(path.to_path_buf())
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
fn check_dirs(root: &Path, directory: &Path) -> Result<(), String> {
    let rel = directory.strip_prefix(root).map_err(|_| "destination escaped staging root")?;
    let mut path = root.to_path_buf();
    for c in rel.components() { path.push(c.as_os_str()); let m = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        if m.file_type().is_symlink() || !m.is_dir() { return Err(format!("unsafe staging directory: {}", path.display())); }
    } Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn stages_copy_without_touching_source_and_refuses_overwrite() {
        let root=temp(); let src=root.join("src"); let dst=root.join("dst"); fs::create_dir_all(&src).unwrap(); fs::create_dir_all(&dst).unwrap();
        fs::write(src.join("a"),b"original").unwrap(); let c=PlannedCopy{source:"a".into(),destination:"nested/a".into()};
        stage_unmodified_copies(&src,&dst,&[c.clone()]).unwrap(); assert_eq!(fs::read(dst.join("nested/a")).unwrap(),b"original");
        assert!(stage_unmodified_copies(&src,&dst,&[c]).is_err()); assert_eq!(fs::read(src.join("a")).unwrap(),b"original");
        fs::remove_dir_all(root).unwrap();
    }
}
