//! Typed, deterministic execution plan for a verified Project Milan install.
//!
//! This module converts the already-preflighted upstream manifests into an
//! explicit plan. It deliberately does not execute unsupported package/TLK
//! transformations or guess ordering: the executor can dispatch each typed
//! operation to the corresponding codec and staging primitive.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::{HashMap, HashSet}, path::{Path, PathBuf}};

use crate::installer::{preflight_milan_delta, DeltaVerification, ManifestPreflight};

/// Slash operations partitioned according to the upstream Milan install lifecycle.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SlashExecutionSchedule {
    /// Builds whose sources are available from LE3 or slash payloads.
    pub inline_builds: Vec<SlashBuildOperation>,
    /// Patches applied to vanilla LE3 files after their MilanDelta/licensee stages.
    pub base_file_patches: Vec<SlashPatchOperation>,
    /// Patches invoked by the ModInstaller post-file-installed callback.
    pub mod_file_patches: Vec<SlashPatchOperation>,
    /// Builds that depend on one or more files produced by Project Milan.
    pub post_install_builds: Vec<SlashBuildOperation>,
    /// Vanilla files omitted from the base copy because slash deletes/replaces them.
    pub base_files_to_skip: HashSet<String>,
    /// Normalized paths of files produced by Project Milan's ModInstaller.
    /// Post-install slash builds read these from the staging tree.
    pub mod_output_paths: HashSet<String>,
    /// Deletions of files produced by Project Milan, applied after ModInstaller.
    pub post_install_deletions: Vec<SlashDeleteOperation>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MilanInstallPlan {
    pub preflight: ManifestPreflight,
    pub delta_operations: Vec<DeltaOperation>,
    pub slash_operations: Vec<SlashOperation>,
    pub final_files: Vec<FinalFileExpectation>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeltaOperation {
    pub filename: String,
    pub patch_path: PathBuf,
    pub verification: DeltaVerification,
    pub preprocessing: Option<DeltaPreprocessing>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeltaPreprocessing {
    TlkXmlV1,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashOperation {
    Build(SlashBuildOperation),
    Patch(SlashPatchOperation),
    Delete(SlashDeleteOperation),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashBuildOperation {
    pub filename: String,
    pub sources: Vec<SlashBuildSource>,
    pub segments: Vec<SlashBuildSegment>,
    pub destination_size: u64,
    pub destination_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashBuildSource {
    pub filename: String,
    pub is_payload: bool,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashBuildSegment {
    pub source_index: usize,
    pub offset: u64,
    pub length: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashPatchOperation {
    pub filename: String,
    pub patch_path: PathBuf,
    pub mode: SlashPatchMode,
    pub compressed: bool,
    pub source_file_size: u64,
    pub source_file_sha256: String,
    pub verification: DeltaVerification,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashPatchMode {
    Raw,
    Package,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashDeleteOperation {
    pub filename: String,
    pub expected_size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalFileExpectation {
    pub filename: String,
    pub size: u64,
    pub sha256: String,
    pub md5: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct DeltaManifest {
    milan: bool,
    version: f64,
    deltas: Vec<DeltaEntry>,
    signature: String,
}

#[derive(Deserialize, Serialize)]
struct DeltaEntry {
    comment: Option<String>,
    filename: String,
    delta: String,
    sourcesize: u64,
    sourcehash: String,
    destsize: u64,
    desthash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    format: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct SlashManifest {
    milanslash: bool,
    version: f64,
    builds: Vec<BuildEntry>,
    patches: Vec<PatchEntry>,
    deletions: Vec<DeleteEntry>,
    finalfiles: Vec<FinalEntry>,
    signature: String,
}

#[derive(Deserialize, Serialize)]
struct BuildEntry {
    filename: String,
    sources: Vec<SourceEntry>,
    segments: Vec<[i64; 3]>,
    destsize: u64,
    desthash: String,
}

#[derive(Deserialize, Serialize)]
struct SourceEntry {
    filename: String,
    #[serde(default)]
    payload: bool,
    size: u64,
}

#[derive(Deserialize, Serialize)]
struct PatchEntry {
    comment: Option<String>,
    filename: String,
    delta: String,
    mode: String,
    #[serde(default)]
    compressed: bool,
    sourcefilesize: u64,
    sourcefilehash: String,
    sourcesize: u64,
    sourcehash: String,
    destsize: u64,
    desthash: String,
}

#[derive(Deserialize, Serialize)]
struct DeleteEntry {
    comment: Option<String>,
    filename: String,
    size: u64,
}

#[derive(Deserialize, Serialize)]
struct FinalEntry {
    filename: String,
    size: u64,
    hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    md5: Option<String>,
}
#[derive(Serialize)]
struct DeltaSignable<'a> {
    milan: bool,
    version: f64,
    deltas: &'a [DeltaEntry],
}

#[derive(Serialize)]
struct SlashSignable<'a> {
    milanslash: bool,
    version: f64,
    builds: &'a [BuildEntry],
    patches: &'a [PatchEntry],
    deletions: &'a [DeleteEntry],
    finalfiles: &'a [FinalEntry],
}

fn verify_manifest_signature<T: Serialize>(body: &T, signature: &str, label: &str) -> Result<(), String> {
    let bytes = serde_json::to_vec(body).map_err(|e| format!("cannot serialize {label} manifest body: {e}"))?;
    let actual = format!("{:x}", Sha256::digest(bytes));
    if !actual.eq_ignore_ascii_case(signature) {
        return Err(format!("{label} signature changed after preflight"));
    }
    Ok(())
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExecutionCapabilities {
    /// True only when the production LEC package codec is available.
    pub package_codec: bool,
    /// True only when the complete TLK XML decode/patch/re-encode delta path
    /// is wired and fixture-validated; native codec primitives alone do not qualify.
    pub tlk_xml_v1_codec: bool,
    pub lmp_licensee_conversion: bool,
    pub project_milan_mod_installer: bool,
    /// Optional capability: upstream Project Milan V1 currently has no linker-patch outputs.
    pub linker_patch_merge: bool,
    pub autotoc: bool,
    /// Required for a functional LMP install: the Bink ASI loader, MilanHost ASI and Wine VC runtime.
    pub lmp_native_support: bool,
}

impl MilanInstallPlan {
    /// Fail closed before staging if any operation/finalization dependency is absent.
    pub fn validate_capabilities(&self, capabilities: ExecutionCapabilities) -> Result<(), String> {
        if self.delta_operations.iter().any(|op| op.preprocessing == Some(DeltaPreprocessing::TlkXmlV1)) && !capabilities.tlk_xml_v1_codec {
            return Err("install plan requires the TLK XML v1 codec".into());
        }
        let has_delta_packages = self.delta_operations.iter().any(|op| {
            Path::new(&op.filename).extension().is_some_and(|extension| extension.eq_ignore_ascii_case("pcc"))
        });
        let has_slash_packages = self.slash_operations.iter().any(|op| {
            matches!(op, SlashOperation::Patch(p) if p.mode == SlashPatchMode::Package)
        });
        if (has_delta_packages || has_slash_packages) && !capabilities.package_codec {
            return Err("install plan requires an Unreal package codec for package-mode delta or slash patches".into());
        }
        if !capabilities.lmp_licensee_conversion { return Err("install plan requires LMP licensee conversion".into()); }
        if !capabilities.project_milan_mod_installer { return Err("install plan requires the Project Milan mod installer".into()); }
        if !capabilities.autotoc { return Err("install plan requires AutoTOC support".into()); }
        if !capabilities.lmp_native_support { return Err("install plan requires the verified Bink/MilanHost native support bundle".into()); }
        Ok(())
    }
}
/// Load a plan only after the upstream signature, metadata, path and payload
/// checks have succeeded. All payload paths remain relative to `manifest_root`.
pub fn load_milan_install_plan(manifest_root: &Path) -> Result<MilanInstallPlan, String> {
    let preflight = preflight_milan_delta(manifest_root)?;
    let delta_bytes = std::fs::read(manifest_root.join("manifest.json"))
        .map_err(|e| format!("cannot read verified MilanDelta manifest: {e}"))?;
    let slash_bytes = std::fs::read(manifest_root.join("slash.json"))
        .map_err(|e| format!("cannot read verified Milan slash manifest: {e}"))?;
    let delta: DeltaManifest = serde_json::from_slice(&delta_bytes)
        .map_err(|e| format!("cannot decode verified MilanDelta manifest: {e}"))?;
    let slash: SlashManifest = serde_json::from_slice(&slash_bytes)
        .map_err(|e| format!("cannot decode verified Milan slash manifest: {e}"))?;

    // Keep these checks here as defence in depth if manifest parsing changes.
    if !delta.milan || (delta.version != 0.1 && delta.version != 0.2) || delta.signature.is_empty() {
        return Err("MilanDelta manifest changed after preflight".into());
    }
    if !slash.milanslash || slash.version != 0.3 || slash.signature.is_empty() {
        return Err("Milan slash manifest changed after preflight".into());
    }    verify_manifest_signature(
        &DeltaSignable { milan: delta.milan, version: delta.version, deltas: &delta.deltas },
        &delta.signature,
        "MilanDelta manifest",
    )?;
    verify_manifest_signature(
        &SlashSignable {
            milanslash: slash.milanslash, version: slash.version, builds: &slash.builds,
            patches: &slash.patches, deletions: &slash.deletions, finalfiles: &slash.finalfiles,
        },
        &slash.signature,
        "Milan slash manifest",
    )?;

    let mut delta_operations = Vec::with_capacity(delta.deltas.len());
    for entry in delta.deltas {
        let preprocessing = match entry.format.as_deref() {
            None => None,
            Some("tlk-xml-v1") => Some(DeltaPreprocessing::TlkXmlV1),
            Some(other) => return Err(format!("unsupported MilanDelta preprocessing format: {other}")),
        };
        delta_operations.push(DeltaOperation {
            filename: entry.filename,
            patch_path: PathBuf::from(entry.delta),
            verification: DeltaVerification {
                source_size: entry.sourcesize,
                source_sha256: entry.sourcehash,
                destination_size: entry.destsize,
                destination_sha256: entry.desthash,
            },
            preprocessing,
        });
    }

    let mut slash_operations = Vec::with_capacity(
        slash.builds.len() + slash.patches.len() + slash.deletions.len()
    );
    for build in slash.builds {
        let mut segments = Vec::with_capacity(build.segments.len());
        for [source_index, offset, length] in build.segments {
            if source_index < 0 || offset < 0 || length <= 0 {
                return Err(format!("invalid segment in verified slash build {}", build.filename));
            }
            segments.push(SlashBuildSegment {
                source_index: source_index as usize,
                offset: offset as u64,
                length: length as u64,
            });
        }
        slash_operations.push(SlashOperation::Build(SlashBuildOperation {
            filename: build.filename,
            sources: build.sources.into_iter().map(|source| SlashBuildSource {
                filename: source.filename,
                is_payload: source.payload,
                size: source.size,
            }).collect(),
            segments,
            destination_size: build.destsize,
            destination_sha256: build.desthash,
        }));
    }
    for patch in slash.patches {
        let mode = match patch.mode.as_str() {
            "raw" => SlashPatchMode::Raw,
            "package" => SlashPatchMode::Package,
            other => return Err(format!("unsupported slash patch mode: {other}")),
        };
        slash_operations.push(SlashOperation::Patch(SlashPatchOperation {
            filename: patch.filename,
            patch_path: PathBuf::from(patch.delta),
            mode,
            compressed: patch.compressed,
            source_file_size: patch.sourcefilesize,
            source_file_sha256: patch.sourcefilehash,
            verification: DeltaVerification {
                source_size: patch.sourcesize,
                source_sha256: patch.sourcehash,
                destination_size: patch.destsize,
                destination_sha256: patch.desthash,
            },
        }));
    }
    for deletion in slash.deletions {
        slash_operations.push(SlashOperation::Delete(SlashDeleteOperation {
            filename: deletion.filename,
            expected_size: deletion.size,
        }));
    }

    let final_files = slash.finalfiles.into_iter().map(|file| FinalFileExpectation {
        filename: file.filename,
        size: file.size,
        sha256: file.hash,
        md5: file.md5,
    }).collect();

    Ok(MilanInstallPlan { preflight, delta_operations, slash_operations, final_files })
}

/// Partition manifest-declared slash operations using the resolved vanilla-file inventory
/// and the files Project Milan's ModInstaller will produce.
///
/// This mirrors MilanInstallPlan.PlanSlash: vanilla deletions and inline-build
/// destinations are omitted from CopyManifest staging; base-file patches run
/// after the per-file MilanDelta/licensee transformation; ModInstaller outputs
/// are patched through its post-file-installed callback; and builds/deletions
/// that depend on ModInstaller outputs are deferred until installation ends.
pub fn schedule_slash_operations(
    operations: &[SlashOperation],
    base_file_paths: &HashSet<String>,
    mod_output_paths: &HashSet<String>,
) -> Result<SlashExecutionSchedule, String> {
    fn key(path: &str) -> String {
        path.replace('\\', "/").to_ascii_lowercase()
    }

    let base: HashSet<String> = base_file_paths.iter().map(|path| key(path)).collect();
    let mod_outputs: HashSet<String> = mod_output_paths.iter().map(|path| key(path)).collect();
    let mut schedule = SlashExecutionSchedule::default();
    schedule.mod_output_paths = mod_outputs.clone();
    let mut write_targets = HashSet::new();
    let mut deleted_targets = HashSet::new();

    for operation in operations {
        match operation {
            SlashOperation::Build(build) => {
                let target = key(&build.filename);
                if deleted_targets.contains(&target) {
                    return Err(format!("slash build {} conflicts with a deletion", build.filename));
                }
                if !write_targets.insert(target.clone()) {
                    return Err(format!("multiple slash operations write {}", build.filename));
                }
                let mut needs_mod_files = mod_outputs.contains(&target);
                for source in build.sources.iter().filter(|source| !source.is_payload) {
                    let source_key = key(&source.filename);
                    if mod_outputs.contains(&source_key) {
                        needs_mod_files = true;
                    } else if !base.contains(&source_key) {
                        return Err(format!(
                            "slash build {} references source {} that is neither a vanilla copy nor a Project Milan output",
                            build.filename, source.filename
                        ));
                    }
                }
                if needs_mod_files {
                    schedule.post_install_builds.push(build.clone());
                } else {
                    if base.contains(&target) {
                        schedule.base_files_to_skip.insert(build.filename.clone());
                    }
                    schedule.inline_builds.push(build.clone());
                }
            }
            SlashOperation::Patch(patch) => {
                let target = key(&patch.filename);
                if deleted_targets.contains(&target) {
                    return Err(format!("slash patch {} conflicts with a deletion", patch.filename));
                }
                if !write_targets.insert(target) {
                    return Err(format!("multiple slash operations write {}", patch.filename));
                }
                if mod_outputs.contains(&key(&patch.filename)) {
                    schedule.mod_file_patches.push(patch.clone());
                } else if base.contains(&key(&patch.filename)) {
                    schedule.base_file_patches.push(patch.clone());
                } else {
                    return Err(format!(
                        "slash patch {} targets a file that is neither a vanilla copy nor a Project Milan output",
                        patch.filename
                    ));
                }
            }
            SlashOperation::Delete(deletion) => {
                let target = key(&deletion.filename);
                if write_targets.contains(&target) || !deleted_targets.insert(target.clone()) {
                    return Err(format!("slash deletion {} conflicts with another operation", deletion.filename));
                }
                if base.contains(&target) {
                    schedule.base_files_to_skip.insert(deletion.filename.clone());
                } else if mod_outputs.contains(&target) {
                    schedule.post_install_deletions.push(deletion.clone());
                }
                // Upstream ignores deletion entries for files that are not
                // part of either the vanilla copy set or the mod's outputs.
            }
        }
    }

    Ok(schedule)
}

/// Build the upstream slash schedule using the resolved CopyManifest
/// inventory. Unlike the path-only classifier, this validates build-source
/// sizes and refuses to build from files modified by MilanDelta.
pub fn schedule_slash_operations_for_install(
    plan: &MilanInstallPlan,
    resolved_copies: &crate::copy_manifest::ResolvedCopyPlan,
    mod_output_paths: &HashSet<String>,
) -> Result<SlashExecutionSchedule, String> {
    fn key(path: &str) -> String {
        path.replace('\\', "/").to_ascii_lowercase()
    }

    let copies: HashMap<String, &crate::copy_manifest::ResolvedPlannedCopy> =
        resolved_copies.copies.iter().map(|copy| {
            (key(&copy.destination.to_string_lossy()), copy)
        }).collect();
    let mut source_sizes = HashMap::<String, u64>::new();
    for copy in resolved_copies.copies.iter().chain(resolved_copies.left_in_source.iter()) {
        source_sizes.insert(key(&copy.destination.to_string_lossy()), copy.source_length);
    }
    let modified: HashSet<String> = plan.delta_operations.iter()
        .map(|operation| key(&operation.filename)).collect();
    let mod_outputs: HashSet<String> = mod_output_paths.iter().map(|path| key(path)).collect();
    let unavailable: HashSet<String> = resolved_copies.unavailable_languages.iter()
        .map(|language| language.to_ascii_uppercase()).collect();

    let mut schedule = SlashExecutionSchedule::default();
    schedule.mod_output_paths = mod_outputs.clone();
    let mut write_targets = HashSet::new();
    let mut deleted_targets = HashSet::new();

    for operation in &plan.slash_operations {
        match operation {
            SlashOperation::Build(build) => {
                if crate::copy_manifest::localization_code(&build.filename)
                    .is_some_and(|language| unavailable.contains(&language))
                {
                    continue;
                }
                let target = key(&build.filename);
                if deleted_targets.contains(&target) {
                    return Err(format!("slash build {} conflicts with a deletion", build.filename));
                }
                if !write_targets.insert(target.clone()) {
                    return Err(format!("multiple slash operations write {}", build.filename));
                }

                let mut needs_mod_files = mod_outputs.contains(&target);
                for source in build.sources.iter().filter(|source| !source.is_payload) {
                    let source_key = key(&source.filename);
                    if mod_outputs.contains(&source_key) {
                        needs_mod_files = true;
                        continue;
                    }
                    let Some(actual_size) = source_sizes.get(&source_key) else {
                        return Err(format!(
                            "slash build {} references source {} that is not in the resolved vanilla inventory",
                            build.filename, source.filename
                        ));
                    };
                    if modified.contains(&source_key) {
                        return Err(format!(
                            "slash build {} reads {}, which is modified by MilanDelta; upstream only builds from unmodified LE3 sources",
                            build.filename, source.filename
                        ));
                    }
                    if *actual_size != source.size {
                        return Err(format!(
                            "slash build source {} is {} bytes, but the manifest expects {}",
                            source.filename, actual_size, source.size
                        ));
                    }
                }

                if needs_mod_files {
                    schedule.post_install_builds.push(build.clone());
                } else {
                    if copies.contains_key(&target) {
                        schedule.base_files_to_skip.insert(build.filename.clone());
                    }
                    schedule.inline_builds.push(build.clone());
                }
            }
            SlashOperation::Patch(patch) => {
                let target = key(&patch.filename);
                if deleted_targets.contains(&target) {
                    return Err(format!("slash patch {} conflicts with a deletion", patch.filename));
                }
                if !write_targets.insert(target.clone()) {
                    return Err(format!("multiple slash operations write {}", patch.filename));
                }
                if mod_outputs.contains(&target) {
                    schedule.mod_file_patches.push(patch.clone());
                } else if let Some(copy) = copies.get(&target) {
                    if !modified.contains(&target) && copy.source_length != patch.source_file_size {
                        return Err(format!(
                            "slash patch target {} is {} bytes, but the manifest expects {}",
                            patch.filename, copy.source_length, patch.source_file_size
                        ));
                    }
                    schedule.base_file_patches.push(patch.clone());
                } else if crate::copy_manifest::localization_code(&patch.filename)
                    .is_some_and(|language| language != "INT")
                {
                    // Upstream skips a non-INT localization patch when that
                    // localization is not present in the source installation.
                } else {
                    return Err(format!(
                        "slash patch {} targets a file that is neither a resolved vanilla copy nor a Project Milan output",
                        patch.filename
                    ));
                }
            }
            SlashOperation::Delete(deletion) => {
                let target = key(&deletion.filename);
                if write_targets.contains(&target) || !deleted_targets.insert(target.clone()) {
                    return Err(format!("slash deletion {} conflicts with another operation", deletion.filename));
                }
                if let Some(copy) = copies.get(&target) {
                    if !modified.contains(&target) && copy.source_length != deletion.expected_size {
                        return Err(format!(
                            "slash deletion target {} is {} bytes, but the manifest expects {}",
                            deletion.filename, copy.source_length, deletion.expected_size
                        ));
                    }
                    schedule.base_files_to_skip.insert(deletion.filename.clone());
                } else if mod_outputs.contains(&target) {
                    schedule.post_install_deletions.push(deletion.clone());
                }
                // Otherwise the file is not part of this installation.
            }
        }
    }
    Ok(schedule)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_manifest_preflight() -> ManifestPreflight {
        ManifestPreflight {
            delta_version: 0.2,
            delta_count: 0,
            slash_version: 0.3,
            slash_build_count: 1,
            slash_patch_count: 0,
            slash_deletion_count: 0,
            final_file_count: 0,
            verified_delta_files: 0,
            verified_slash_payloads: 0,
            verified_slash_deltas: 0,
        }
    }

    fn resolved_copy(path: &str, source: &str, size: u64) -> crate::copy_manifest::ResolvedPlannedCopy {
        crate::copy_manifest::ResolvedPlannedCopy {
            destination: PathBuf::from(path),
            source: PathBuf::from(source),
            source_root: PathBuf::from("/backup/le3"),
            source_length: size,
            source_origin: crate::source::VanillaSourceOrigin::Backup,
            expected_md5s: Vec::new(),
        }
    }

    #[test]
    fn detailed_slash_schedule_checks_backup_source_sizes_and_delta_changes() {
        let build = SlashBuildOperation {
            filename: "BioGame/generated.bin".into(),
            sources: vec![SlashBuildSource {
                filename: "BioGame/source.bin".into(),
                is_payload: false,
                size: 4,
            }],
            segments: vec![SlashBuildSegment { source_index: 0, offset: 0, length: 4 }],
            destination_size: 4,
            destination_sha256: "a".repeat(64),
        };
        let plan = MilanInstallPlan {
            preflight: empty_manifest_preflight(),
            delta_operations: Vec::new(),
            slash_operations: vec![SlashOperation::Build(build.clone())],
            final_files: Vec::new(),
        };
        let resolved = crate::copy_manifest::ResolvedCopyPlan {
            copies: vec![resolved_copy("BioGame/source.bin", "resolved/source.bin", 4)],
            left_in_source: Vec::new(),
            unavailable_languages: Vec::new(),
            modified_optional_localizations: Vec::new(),
        };
        let schedule = schedule_slash_operations_for_install(&plan, &resolved, &HashSet::new()).unwrap();
        assert_eq!(schedule.inline_builds, vec![build.clone()]);

        let wrong_size = crate::copy_manifest::ResolvedCopyPlan {
            copies: vec![resolved_copy("BioGame/source.bin", "resolved/source.bin", 5)],
            ..resolved.clone()
        };
        assert!(schedule_slash_operations_for_install(&plan, &wrong_size, &HashSet::new())
            .unwrap_err().contains("manifest expects 4"));

        let modified = MilanInstallPlan {
            delta_operations: vec![DeltaOperation {
                filename: "BioGame/source.bin".into(),
                patch_path: PathBuf::from("delta.jpd"),
                verification: DeltaVerification {
                    source_size: 4,
                    source_sha256: "a".repeat(64),
                    destination_size: 4,
                    destination_sha256: "b".repeat(64),
                },
                preprocessing: None,
            }],
            ..plan
        };
        assert!(schedule_slash_operations_for_install(&modified, &resolved, &HashSet::new())
            .unwrap_err().contains("modified by MilanDelta"));
    }

    #[test]
    fn schedules_slash_operations_by_vanilla_and_modinstaller_outputs() {
        let build = |filename: &str, source: &str, payload: bool| SlashBuildOperation {
            filename: filename.into(),
            sources: vec![SlashBuildSource { filename: source.into(), is_payload: payload, size: 4 }],
            segments: vec![SlashBuildSegment { source_index: 0, offset: 0, length: 4 }],
            destination_size: 4,
            destination_sha256: "a".repeat(64),
        };
        let patch = |filename: &str| SlashPatchOperation {
            filename: filename.into(),
            patch_path: PathBuf::from("patches/test.jpd"),
            mode: SlashPatchMode::Raw,
            compressed: false,
            source_file_size: 4,
            source_file_sha256: "b".repeat(64),
            verification: DeltaVerification {
                source_size: 4, source_sha256: "b".repeat(64),
                destination_size: 4, destination_sha256: "c".repeat(64),
            },
        };
        let operations = vec![
            SlashOperation::Build(build("BioGame/rebuilt.tfc", "BioGame/base.tfc", false)),
            SlashOperation::Build(build("BioGame/mod-built.bin", "DLC_MOD/ModSource.bin", false)),
            SlashOperation::Patch(patch("BioGame/base.pcc")),
            SlashOperation::Patch(patch("DLC_MOD/ModFile.pcc")),
            SlashOperation::Delete(SlashDeleteOperation { filename: "BioGame/obsolete.bin".into(), expected_size: 4 }),
            SlashOperation::Delete(SlashDeleteOperation { filename: "DLC_MOD/old.bin".into(), expected_size: 4 }),
            SlashOperation::Delete(SlashDeleteOperation { filename: "BioGame/replaced-by-mod.bin".into(), expected_size: 4 }),
        ];
        let base = ["BioGame/base.tfc", "BioGame/base.pcc", "BioGame/obsolete.bin", "BioGame/replaced-by-mod.bin"]
            .into_iter().map(str::to_string).collect();
        let mod_outputs = ["DLC_MOD/ModSource.bin", "DLC_MOD/ModFile.pcc", "DLC_MOD/old.bin", "BioGame/replaced-by-mod.bin"]
            .into_iter().map(str::to_string).collect();

        let schedule = schedule_slash_operations(&operations, &base, &mod_outputs).unwrap();
        assert_eq!(schedule.inline_builds.len(), 1);
        assert_eq!(schedule.post_install_builds.len(), 1);
        assert_eq!(schedule.base_file_patches.len(), 1);
        assert_eq!(schedule.mod_file_patches.len(), 1);
        assert_eq!(schedule.post_install_deletions.len(), 1);
        assert!(!schedule.post_install_deletions.iter().any(|item| item.filename == "BioGame/replaced-by-mod.bin"));
        assert!(schedule.base_files_to_skip.contains("BioGame/replaced-by-mod.bin"));
        assert!(schedule.base_files_to_skip.contains("BioGame/obsolete.bin"));
    }

    #[test]
    fn rejects_slash_builds_with_unavailable_non_payload_sources() {
        let operation = SlashOperation::Build(SlashBuildOperation {
            filename: "BioGame/output.bin".into(),
            sources: vec![SlashBuildSource { filename: "BioGame/missing.bin".into(), is_payload: false, size: 1 }],
            segments: vec![SlashBuildSegment { source_index: 0, offset: 0, length: 1 }],
            destination_size: 1,
            destination_sha256: "a".repeat(64),
        });
        assert!(schedule_slash_operations(&[operation], &HashSet::new(), &HashSet::new()).is_err());
    }

    #[test]
    fn loads_verified_empty_milan_manifests_into_plan() {
        use std::time::{SystemTime, UNIX_EPOCH};
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("ferrum-plan-test-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let delta = DeltaManifest { milan: true, version: 0.2, deltas: vec![], signature: String::new() };
        let delta_sig = format!("{:x}", Sha256::digest(serde_json::to_vec(&DeltaSignable { milan: true, version: 0.2, deltas: &delta.deltas }).unwrap()));
        let delta_json = serde_json::json!({"milan":true,"version":0.2,"deltas":[],"signature":delta_sig});
        std::fs::write(root.join("manifest.json"), serde_json::to_vec(&delta_json).unwrap()).unwrap();
        let slash = SlashManifest { milanslash: true, version: 0.3, builds: vec![], patches: vec![], deletions: vec![], finalfiles: vec![], signature: String::new() };
        let slash_sig = format!("{:x}", Sha256::digest(serde_json::to_vec(&SlashSignable { milanslash: true, version: 0.3, builds: &slash.builds, patches: &slash.patches, deletions: &slash.deletions, finalfiles: &slash.finalfiles }).unwrap()));
        let slash_json = serde_json::json!({"milanslash":true,"version":0.3,"builds":[],"patches":[],"deletions":[],"finalfiles":[],"signature":slash_sig});
        std::fs::write(root.join("slash.json"), serde_json::to_vec(&slash_json).unwrap()).unwrap();
        let plan = load_milan_install_plan(&root).unwrap();
        assert!(plan.delta_operations.is_empty());
        assert!(plan.slash_operations.is_empty());
        assert!(plan.final_files.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_manifest_changed_after_preflight_signature() {
        let signable = DeltaSignable { milan: true, version: 0.2, deltas: &[] };
        let bytes = serde_json::to_vec(&signable).unwrap();
        let signature = format!("{:x}", Sha256::digest(bytes));
        assert!(verify_manifest_signature(&signable, &"0".repeat(64), "test").is_err());
        assert_eq!(signature.len(), 64);
    }
    #[test]
    fn requires_package_codec_for_milan_delta_pcc_operations() {
        let plan = MilanInstallPlan {
            preflight: ManifestPreflight {
                delta_version: 0.2, delta_count: 1, slash_version: 0.3,
                slash_build_count: 0, slash_patch_count: 0, slash_deletion_count: 0,
                final_file_count: 0, verified_delta_files: 1,
                verified_slash_payloads: 0, verified_slash_deltas: 0,
            },
            delta_operations: vec![DeltaOperation {
                filename: "BioGame/test.pcc".into(),
                patch_path: PathBuf::from("patches/test.jpd"),
                verification: DeltaVerification {
                    source_size: 1, source_sha256: "a".repeat(64),
                    destination_size: 1, destination_sha256: "b".repeat(64),
                },
                preprocessing: None,
            }],
            slash_operations: vec![],
            final_files: vec![],
        };
        let capabilities = ExecutionCapabilities {
            package_codec: false,
            tlk_xml_v1_codec: true,
            lmp_licensee_conversion: true,
            project_milan_mod_installer: true,
            linker_patch_merge: true,
            autotoc: true,
            lmp_native_support: true,
        };
        assert!(plan.validate_capabilities(capabilities).unwrap_err().contains("package codec"));
    }

    #[test]
    fn linker_merge_is_optional_for_milan_v1_when_native_support_is_available() {
        let plan = MilanInstallPlan {
            preflight: ManifestPreflight {
                delta_version: 0.2, delta_count: 0, slash_version: 0.3,
                slash_build_count: 0, slash_patch_count: 0, slash_deletion_count: 0,
                final_file_count: 0, verified_delta_files: 0,
                verified_slash_payloads: 0, verified_slash_deltas: 0,
            },
            delta_operations: vec![],
            slash_operations: vec![],
            final_files: vec![],
        };
        let capabilities = ExecutionCapabilities {
            package_codec: true,
            tlk_xml_v1_codec: true,
            lmp_licensee_conversion: true,
            project_milan_mod_installer: true,
            linker_patch_merge: false,
            autotoc: true,
            lmp_native_support: true,
        };
        assert!(plan.validate_capabilities(capabilities).is_ok());
    }

    #[test]
    fn refuses_install_without_required_milan_host_native_support() {
        let plan = MilanInstallPlan {
            preflight: ManifestPreflight {
                delta_version: 0.2, delta_count: 0, slash_version: 0.3,
                slash_build_count: 0, slash_patch_count: 0, slash_deletion_count: 0,
                final_file_count: 0, verified_delta_files: 0,
                verified_slash_payloads: 0, verified_slash_deltas: 0,
            },
            delta_operations: vec![],
            slash_operations: vec![],
            final_files: vec![],
        };
        let capabilities = ExecutionCapabilities {
            package_codec: true,
            tlk_xml_v1_codec: true,
            lmp_licensee_conversion: true,
            project_milan_mod_installer: true,
            linker_patch_merge: false,
            autotoc: true,
            lmp_native_support: false,
        };
        assert!(plan.validate_capabilities(capabilities).unwrap_err().contains("Bink/MilanHost"));
    }

    #[test]
    fn delta_preprocessing_is_explicit() {
        assert_eq!(Some(DeltaPreprocessing::TlkXmlV1), Some(DeltaPreprocessing::TlkXmlV1));
        assert_eq!(None::<DeltaPreprocessing>, None);
    }

    #[test]
    fn plan_types_preserve_package_patch_flags() {
        let operation = SlashPatchOperation {
            filename: "BioGame/test.pcc".into(),
            patch_path: PathBuf::from("patches/test.jpd"),
            mode: SlashPatchMode::Package,
            compressed: true,
            source_file_size: 123,
            source_file_sha256: "a".repeat(64),
            verification: DeltaVerification {
                source_size: 100,
                source_sha256: "b".repeat(64),
                destination_size: 120,
                destination_sha256: "c".repeat(64),
            },
        };
        assert_eq!(operation.mode, SlashPatchMode::Package);
        assert!(operation.compressed);
        assert_eq!(operation.source_file_size, 123);
    }
}
