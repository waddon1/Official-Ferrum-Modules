#![recursion_limit = "256"]

use sha2::{Digest, Sha256};
use ferrum_mass_effect_module::archive;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, Write},
    path::Path,
    };

const MODULE_ID: &str = "io.github.waddon1.mass-effect";
const MODULE_VERSION: &str = env!("CARGO_PKG_VERSION");
const PROTOCOL: ProtocolVersion = ProtocolVersion { major: 1, minor: 0 };
const MAX_LINE_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Serialize, Deserialize)]
struct ProtocolVersion { major: u16, minor: u16 }
#[derive(Deserialize)]
struct ProtocolRange { major: u16, min_minor: u16, max_minor: u16 }
#[derive(Deserialize)]
struct InitializeRequest {
    module_id: String,
    module_version: String,
    supported_protocols: Vec<ProtocolRange>,
    host_version: String,
}
#[derive(Serialize)]
struct InitializeResponse {
    module_id: String,
    module_version: String,
    protocol: ProtocolVersion,
    capabilities: Vec<String>,
}
#[derive(Deserialize)]
struct Request {
    protocol: ProtocolVersion,
    id: u64,
    method: String,
    #[serde(default)]
    params: Value,
}
#[derive(Serialize)]
struct Response { protocol: ProtocolVersion, id: u64, outcome: Outcome }
#[derive(Serialize)]
#[serde(tag = "status", content = "data", rename_all = "snake_case")]
enum Outcome { Success(Value), Error(ProtocolError) }
#[derive(Serialize)]
struct ProtocolError { code: String, message: String }

fn success(id: u64, value: Value) -> Response {
    Response { protocol: PROTOCOL, id, outcome: Outcome::Success(value) }
}
fn failure(id: u64, code: &str, message: impl Into<String>) -> Response {
    Response { protocol: PROTOCOL, id, outcome: Outcome::Error(ProtocolError { code: code.into(), message: message.into() }) }
}
fn resolve_lmp_root(params: &Value) -> Result<std::path::PathBuf, String> {
    if let Some(path) = params.get("path").and_then(Value::as_str).filter(|path| !path.trim().is_empty()) {
        return Ok(std::path::PathBuf::from(path));
    }
    let candidates = ferrum_mass_effect_module::discover_lmp_installs();
    match candidates.as_slice() {
        [candidate] => Ok(std::path::PathBuf::from(&candidate.lmp_root)),
        [] => Err("Ferrum could not automatically find an LMP installation in the detected Steam libraries. Select the LMP root manually.".into()),
        many => Err(format!("Ferrum found {} LMP installations. Select the intended LMP root manually.", many.len())),
    }
}

/// The plan the user reviewed. Core starts a new process for every action, so
/// it has to be on disk for Apply to find it.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct ReviewedUpdate {
    installed_version: String,
    manifest_xml: String,
    plan_id: String,
}

fn reviewed_update_dir() -> Result<std::path::PathBuf, String> {
    let base = std::env::var_os("XDG_DATA_HOME").map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| Path::new(&home).join(".local/share")))
        .filter(|path| path.is_absolute())
        .ok_or("Ferrum has no data directory for the reviewed update")?;
    Ok(base.join("ferrum/mass-effect/reviewed-updates"))
}

/// One file per installation, named by a hash of its path.
fn reviewed_update_file(dir: &Path, key: &str) -> std::path::PathBuf {
    let digest = Sha256::digest(key.as_bytes());
    let name: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    dir.join(format!("{name}.json"))
}

fn save_reviewed_update(dir: &Path, key: &str, plan: &ReviewedUpdate) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|error| format!("cannot save the reviewed update: {error}"))?;
    let bytes = serde_json::to_vec(plan).map_err(|error| error.to_string())?;
    let path = reviewed_update_file(dir, key);
    let staged = path.with_extension("tmp");
    std::fs::write(&staged, bytes).and_then(|()| std::fs::rename(&staged, &path))
        .map_err(|error| format!("cannot save the reviewed update: {error}"))
}

/// Remove and return the plan, so each approval is used at most once.
fn take_reviewed_update(dir: &Path, key: &str) -> Result<Option<ReviewedUpdate>, String> {
    let path = reviewed_update_file(dir, key);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot read the reviewed update: {error}")),
    };
    std::fs::remove_file(&path).map_err(|error| format!("cannot clear the reviewed update: {error}"))?;
    serde_json::from_slice(&bytes).map(Some).map_err(|error| format!("the reviewed update is damaged: {error}"))
}

/// Core rejects replies over 1 MiB, so leave out the manifest and per-file lists.
fn update_summary(result: &ferrum_mass_effect_module::update::UpdateCheck, applied: bool) -> Value {
    let mut value = serde_json::to_value(result).unwrap_or(Value::Null);
    let deletions = result.files_to_delete.len();
    if let Some(object) = value.as_object_mut() {
        for key in ["manifest_xml", "files", "tracked_paths", "files_to_delete"] { object.remove(key); }
    }
    value["delete_count"] = json!(deletions);
    value["message"] = json!(if applied {
        format!("Updated to {}.", result.target_version)
    } else if result.status == "update_available" {
        let changelog: String = result.changelog.chars().take(1500).collect();
        format!("Update {} is available (installed {}): {} files to download ({} MB), {} reused, {} removed. Press Apply reviewed update to install it.\n{}",
            result.target_version, result.installed_version, result.changed_files,
            result.download_size.div_ceil(1_000_000), result.reused_files, deletions, changelog)
    } else {
        format!("{} (installed version {}). {}", result.status.replace('_', " "), result.installed_version, result.explanation)
    });
    value
}


/// Persist the classic updater code once it has been verified from a trusted
/// source (installed ModDesc, selected source ModDesc, or explicit numeric
/// override). Older ME3Tweaks deployments do not retain this value in
/// _metacmm.txt, so without this sidecar users would have to select it again.
fn persist_lmp_update_code(
    root: &Path,
    metadata: &ferrum_mass_effect_module::update::ClassicModMetadata,
    existing: Option<&ferrum_mass_effect_module::update::FerrumLmpInstallMetadata>,
    update_code: u32,
) -> Option<String> {
    let value = ferrum_mass_effect_module::update::FerrumLmpInstallMetadata {
        schema_version: 1,
        update_code: Some(update_code),
        mod_name: existing.and_then(|value| value.mod_name.clone())
            .or_else(|| metadata.mod_name.clone()),
        mod_version: existing.and_then(|value| value.mod_version.clone())
            .or_else(|| metadata.mod_version.clone()),
        archive_sha256: existing.and_then(|value| value.archive_sha256.clone()),
    };
    ferrum_mass_effect_module::update::write_ferrum_lmp_install_metadata(root, &value).err()
}

fn lmp_cache_key(root: &Path) -> Result<String, String> {
    root.canonicalize()
        .map(|path| path.to_string_lossy().into_owned())
        .map_err(|error| format!("cannot resolve LMP installation for update approval: {error}"))
}

fn dispatch(request: Request) -> Response {
    if request.protocol.major != PROTOCOL.major {
        return failure(request.id, "protocol_mismatch", "Unsupported protocol major version");
    }
    match request.method.as_str() {
        "mass_effect.lmp.install.preflight" => {
            let Some(archive_path) = request.params.get("archive_path").and_then(Value::as_str) else {
                return failure(request.id, "invalid_params", "Select the full LMP package archive first");
            };
            let Some(game_root) = request.params.get("game_root").and_then(Value::as_str) else {
                return failure(request.id, "invalid_params", "Select the original LE3 game directory first");
            };
            let Some(target_root) = request.params.get("target_root").and_then(Value::as_str) else {
                return failure(request.id, "invalid_params", "Select a separate LMP installation destination first");
            };
            let backup_root = request.params.get("backup_root").and_then(Value::as_str)
                .filter(|path| !path.trim().is_empty()).map(Path::new);
            match ferrum_mass_effect_module::install_preflight::preflight_project_milan_install(
                Path::new(archive_path), Path::new(game_root), backup_root, Path::new(target_root),
            ) {
                Ok(result) => success(request.id, serde_json::to_value(result).unwrap_or(Value::Null)),
                Err(error) => failure(request.id, "lmp_install_preflight_failed", error),
            }
        }
        "mass_effect.lmp.install.execute" => {
            let Some(archive_path) = request.params.get("archive_path").and_then(Value::as_str) else {
                return failure(request.id, "invalid_params", "Select the full LMP package archive first");
            };
            let Some(game_root) = request.params.get("game_root").and_then(Value::as_str) else {
                return failure(request.id, "invalid_params", "Select the original LE3 game directory first");
            };
            let Some(target_root) = request.params.get("target_root").and_then(Value::as_str) else {
                return failure(request.id, "invalid_params", "Select a separate LMP installation destination first");
            };
            let backup_root = request.params.get("backup_root").and_then(Value::as_str)
                .filter(|path| !path.trim().is_empty()).map(Path::new);
            match ferrum_mass_effect_module::install_executor::execute_project_milan_install(
                Path::new(archive_path), Path::new(game_root), backup_root, Path::new(target_root),
            ) {
                Ok(result) => success(request.id, json!({
                    "status": result.status,
                    "installation_root": result.installation_root,
                    "archive_sha256": result.archive_sha256,
                    "update_code": result.update_code,
                    "update_metadata_warning": result.update_metadata_warning,
                    "mod_name": result.mod_name,
                    "mod_version": result.mod_version,
                    "project_milan_file_count": result.project_milan_file_count,
                    "mod_output_count": result.mod_output_count,
                    "proton_tool": result.proton_tool,
                    "proton_selection_source": result.proton_selection_source,
                    "ferrum_compat_data_path": result.ferrum_compat_data_path,
                    "retained_backup": result.retained_backup,
                    "fme_installation_events": [
                        {
                            "component_id": "lmp",
                            "installation_root": result.installation_root,
                            "version": result.mod_version,
                            "source": "ferrum_project_milan_fresh_installer",
                            "tracked_paths": result.lmp_tracked_paths
                        },
                        {
                            "component_id": "milanhost",
                            "installation_root": result.installation_root,
                            "version": result.milanhost_version,
                            "source": "ferrum_project_milan_fresh_installer",
                            "tracked_paths": result.milanhost_tracked_paths
                        }
                    ]
                })),
                Err(error) => failure(request.id, "lmp_install_execution_failed", error),
            }
        }
        "module.ui.describe" => success(request.id, json!({
            "schema_version": 1,
            "module_id": MODULE_ID,
            "screens": [
                {
                    "id": "installations",
                    "title": "Installations",
                    "nodes": [
                        {"type":"group","id":"game-installation-workflow","label":"Game installations","children":[
                        {"type":"text","id":"intro","text":"Find Mass Effect Legendary Edition and existing LMP installations automatically through Steam. If automatic detection misses an installation, use the manual folder picker below. Discovery is read-only."},
                        {"type":"group","id":"game-discovery-group","label":"Mass Effect installation","children":[
                        {"type":"action","id":"discover-steam","label":"Find Steam installations","action":{"method":"mass_effect.install.discover_steam","params":{}}},
                        {"type":"folder_picker","id":"game-path","label":"Mass Effect Legendary Edition folder","placeholder":"Select the game installation directory"},
                        {"type":"action","id":"inspect-game","label":"Inspect selected game","action":{"method":"mass_effect.install.inspect_existing","params":{"path":{"$input":"game-path"}}}},
                        ]},
                        {"type":"group","id":"lmp-discovery-group","label":"LMP installation","children":[
                        {"type":"action","id":"discover-lmp","label":"Scan Steam libraries for LMP","action":{"method":"mass_effect.lmp.discover","params":{}}},
                        {"type":"folder_picker","id":"lmp-scan-root","label":"Search another folder for LMP","placeholder":"Choose a parent folder such as Games or a custom mod location"},
                        {"type":"action","id":"scan-lmp-root","label":"Search selected folder for LMP","action":{"method":"mass_effect.lmp.scan","params":{"path":{"$input":"lmp-scan-root"}}}},
                        {"type":"status","id":"scan-lmp-result","key":"scan-lmp-root"},
                        {"type":"folder_picker","id":"lmp-path","label":"LMP installation folder (manual fallback)","placeholder":"Select the exact LMP root if you already know it"},
                        {"type":"action","id":"inspect-lmp","label":"Inspect manually selected LMP folder","action":{"method":"mass_effect.lmp.inspect","params":{"path":{"$input":"lmp-path"}}}}
                        ]}
                    
                        ]}
                    ]
                },
                {
                    "id": "lmp-install",
                    "title": "Install LMP",
                    "nodes": [
                        {"type":"group","id":"lmp-installation-workflow","label":"LMP package installation","children":[
                        {"type":"text","id":"lmp-install-intro","text":"Select the full main LMP archive (not a delta update), your original LE3 game directory, and a separate empty LMP destination. Ferrum can inspect and import the archive, then run a read-only install preflight that verifies upstream manifests, vanilla source files, ModInstaller mappings and slash dependencies. Preflight does not modify the game. Choose Install LMP to repeat all checks and run the transactional installer. The original LE3 source is never modified; the optional Project Milan Launcher is separate from the LMP base package."},
                        {"type":"file_picker","id":"lmp-archive","label":"LMP package archive","placeholder":"Select the downloaded .7z or .zip package"},
                        {"type":"folder_picker","id":"lmp-game-root","label":"Original LE3 game directory","placeholder":"Select Game/ME3 or the directory containing Binaries/Win64"},
                        {"type":"folder_picker","id":"lmp-target-root","label":"New LMP installation destination","placeholder":"Select a new or empty sibling directory, e.g. Game/LMP"},
                        {"type":"folder_picker","id":"lmp-backup-root","label":"Optional LE3 backup directory","placeholder":"Select your ME3Tweaks backup if available"},
                        {"type":"action","id":"preflight-lmp-install","label":"Prepare installation and check requirements","action":{"method":"mass_effect.lmp.install.preflight","params":{"archive_path":{"$input":"lmp-archive"},"game_root":{"$input":"lmp-game-root"},"target_root":{"$input":"lmp-target-root"},"backup_root":{"$input":"lmp-backup-root"}}}},
                        {"type":"status","id":"lmp-preflight-result","key":"preflight-lmp-install"},
                        {"type":"action","id":"execute-lmp-install","label":"Install LMP","action":{"method":"mass_effect.lmp.install.execute","params":{"archive_path":{"$input":"lmp-archive"},"game_root":{"$input":"lmp-game-root"},"target_root":{"$input":"lmp-target-root"},"backup_root":{"$input":"lmp-backup-root"}}}},
                        {"type":"status","id":"lmp-install-result","key":"execute-lmp-install"},
                        {"type":"action","id":"inspect-lmp-package","label":"Inspect LMP archive","action":{"method":"mass_effect.lmp.package.inspect","params":{"path":{"$input":"lmp-archive"}}}},
                        {"type":"action","id":"import-lmp-package","label":"Import archive into Ferrum","action":{"method":"mass_effect.lmp.package.import","params":{"path":{"$input":"lmp-archive"}}}},
                        {"type":"action","id":"plan-lmp-mod","label":"Preview Project Milan file mapping","action":{"method":"mass_effect.lmp.package.plan_mod","params":{"path":{"$input":"lmp-archive"}}}},
                        {"type":"action","id":"list-lmp-packages","label":"Show imported LMP packages","action":{"method":"mass_effect.lmp.package.list","params":{}}}
                    
                        ]}
                    ]
                },
                {
                    "id": "updates",
                    "title": "LMP Updates",
                    "nodes": [
                        {"type":"group","id":"lmp-update-workflow","label":"LMP updates","children":[
                        {"type":"text","id":"update-intro","text":"Ferrum uses the selected manual LMP folder when one is supplied; otherwise it searches detected Steam libraries. Detect the installed version first, then check for incremental updates. Use Browse to select the actual LMP root containing Binaries/Win64 and BioGame/DLC. For an older ME3Tweaks installation, select the original source ModDesc.ini from your ME3Tweaks mod library below; the deployed _metacmm.txt records its relative source path but does not contain the classic update code. You can enter the numeric classic code manually if you already know it. Never use the MetaCMM [NEXUSUPDATECODE] value: that is a Nexus mod ID."},
                        {"type":"file_picker","id":"lmp-source-moddesc","label":"Original LMP source ModDesc.ini (optional)","placeholder":"Select the source moddesc.ini from the ME3Tweaks mod library"},
                        {"type":"text_input","id":"lmp-update-code","label":"Classic ME3Tweaks update code override (optional)","placeholder":"Enter only if you already know the numeric classic code"},
                        {"type":"group","id":"lmp-update-auto-group","label":"Automatic update workflow","children":[
                        {"type":"action","id":"inspect-installed-version-auto","label":"Detect installed LMP version automatically","action":{"method":"mass_effect.update.inspect","params":{"path":{"$input":"update-path"},"source_moddesc_path":{"$input":"lmp-source-moddesc"}}}},
                        {"type":"action","id":"check-updates-auto","label":"Check for updates automatically","action":{"method":"mass_effect.update.check","params":{"path":{"$input":"update-path"},"update_code":{"$input":"lmp-update-code"},"source_moddesc_path":{"$input":"lmp-source-moddesc"},"force":false}}},
                        {"type":"action","id":"verify-repair-lmp-auto","label":"Verify all LMP files and check for repairs","action":{"method":"mass_effect.update.check","params":{"path":{"$input":"update-path"},"update_code":{"$input":"lmp-update-code"},"source_moddesc_path":{"$input":"lmp-source-moddesc"},"force":true}}},
                        {"type":"action","id":"apply-updates-auto","label":"Apply reviewed update","action":{"method":"mass_effect.update.apply","params":{"path":{"$input":"update-path"},"approved":true}}},
                        {"type":"status","id":"auto-inspect-result","key":"inspect-installed-version-auto"},
                        {"type":"status","id":"auto-check-result","key":"check-updates-auto"},
                        {"type":"status","id":"auto-repair-check-result","key":"verify-repair-lmp-auto"},
                        {"type":"status","id":"auto-apply-result","key":"apply-updates-auto"},
                        ]},
                        {"type":"group","id":"lmp-update-manual-group","label":"Manual installation fallback","children":[
                        {"type":"folder_picker","id":"update-path","label":"Manual LMP directory fallback","placeholder":"Select the installed LMP root containing Binaries/Win64 and BioGame/DLC"},
                        {"type":"action","id":"inspect-installed-version-manual","label":"Inspect selected LMP version","action":{"method":"mass_effect.update.inspect","params":{"path":{"$input":"update-path"},"source_moddesc_path":{"$input":"lmp-source-moddesc"}}}},
                        {"type":"action","id":"check-updates-manual","label":"Check selected installation for updates","action":{"method":"mass_effect.update.check","params":{"path":{"$input":"update-path"},"update_code":{"$input":"lmp-update-code"},"source_moddesc_path":{"$input":"lmp-source-moddesc"},"force":false}}},
                        {"type":"action","id":"verify-repair-lmp-manual","label":"Verify all LMP files and check for repairs","action":{"method":"mass_effect.update.check","params":{"path":{"$input":"update-path"},"update_code":{"$input":"lmp-update-code"},"source_moddesc_path":{"$input":"lmp-source-moddesc"},"force":true}}},
                        {"type":"action","id":"apply-updates-manual","label":"Apply reviewed update to selected installation","action":{"method":"mass_effect.update.apply","params":{"path":{"$input":"update-path"},"approved":true}}},
                        {"type":"status","id":"manual-inspect-result","key":"inspect-installed-version-manual"},
                        {"type":"status","id":"manual-check-result","key":"check-updates-manual"},
                        {"type":"status","id":"manual-repair-check-result","key":"verify-repair-lmp-manual"},
                        {"type":"status","id":"manual-apply-result","key":"apply-updates-manual"}
                        ]}
                    
                        ]}
                    ]
                },
                {
                    "id": "milanhost-updates",
                    "title": "MilanHost Updates",
                    "nodes": [
                        {"type":"group","id":"milanhost-update-workflow","label":"MilanHost updates","children":[
                            {"type":"text","id":"milanhost-update-intro","text":"MilanHost has its own independent update cycle. Automatic discovery is used when one LMP installation is available. Use the manual folder picker when automatic discovery cannot resolve a unique installation. This does not update LMP or change other ASI plugins."},
                            {"type":"group","id":"milanhost-auto-update-group","label":"Automatic update","children":[
                                {"type":"action","id":"check-milanhost-updates-auto","label":"Check MilanHost updates automatically","action":{"method":"mass_effect.milanhost.update.check","params":{"path":{"$input":"milanhost-game-path"}}}},
                                {"type":"action","id":"apply-milanhost-update-auto","label":"Install latest MilanHost automatically","action":{"method":"mass_effect.milanhost.update.apply","params":{"path":{"$input":"milanhost-game-path"}}}},
                                {"type":"status","id":"milanhost-auto-check-result","key":"check-milanhost-updates-auto"},
                                {"type":"status","id":"milanhost-auto-apply-result","key":"apply-milanhost-update-auto"}
                            ]},
                            {"type":"group","id":"milanhost-manual-update-group","label":"Manual installation fallback","children":[
                                {"type":"folder_picker","id":"milanhost-game-path","label":"Manual LMP game directory fallback","placeholder":"Select the LMP root containing Binaries/Win64/ASI"},
                                {"type":"action","id":"check-milanhost-updates-manual","label":"Check selected installation for MilanHost updates","action":{"method":"mass_effect.milanhost.update.check","params":{"path":{"$input":"milanhost-game-path"}}}},
                                {"type":"action","id":"apply-milanhost-update-manual","label":"Install latest MilanHost in selected installation","action":{"method":"mass_effect.milanhost.update.apply","params":{"path":{"$input":"milanhost-game-path"}}}},
                                {"type":"status","id":"milanhost-manual-check-result","key":"check-milanhost-updates-manual"},
                                {"type":"status","id":"milanhost-manual-apply-result","key":"apply-milanhost-update-manual"}
                            ]}
                        ]}
                    ]
                },
            ]
        })),
        "mass_effect.lmp.package.inspect" => {
            let Some(path) = request.params.get("path").and_then(Value::as_str) else {
                return failure(request.id, "invalid_params", "Select an LMP package archive first");
            };
            match archive::inspect(Path::new(path)) {
                Ok(result) => success(request.id, serde_json::to_value(result).unwrap_or(Value::Null)),
                Err(error) => failure(request.id, "lmp_package_inspection_failed", error),
            }
        }
        "mass_effect.lmp.package.plan_mod" => {
            let Some(path) = request.params.get("path").and_then(Value::as_str) else {
                return failure(request.id, "invalid_params", "Select an LMP package archive first");
            };
            match archive::inspect_project_milan_mod_archive(Path::new(path)) {
                Ok(result) => success(request.id, serde_json::to_value(result).unwrap_or(Value::Null)),
                Err(error) => failure(request.id, "lmp_mod_plan_failed", error),
            }
        }
        "mass_effect.lmp.package.list" => {
            match archive::list_imports() {
                Ok(result) => success(request.id, serde_json::to_value(result).unwrap_or(Value::Null)),
                Err(error) => failure(request.id, "lmp_package_list_failed", error),
            }
        }
        "mass_effect.lmp.package.import" => {
            let Some(path) = request.params.get("path").and_then(Value::as_str) else {
                return failure(request.id, "invalid_params", "Select an LMP package archive first");
            };
            match archive::import(Path::new(path)) {
                Ok(result) => success(request.id, serde_json::to_value(result).unwrap_or(Value::Null)),
                Err(error) => failure(request.id, "lmp_package_import_failed", error),
            }
        }
        "mass_effect.install.discover_steam" => {
            let results = ferrum_mass_effect_module::discover_steam_installs();
            success(request.id, json!({
                "platform":"linux", "steam_app_id":ferrum_mass_effect_module::STEAM_APP_ID,
                "installations":results,
                "explanation":"Steam libraries were scanned read-only. A discovered game directory is not proof that LMP is installed."
            }))
        }
        "mass_effect.lmp.discover" => {
            let results = ferrum_mass_effect_module::discover_lmp_installs();
            success(request.id, json!({
                "installations": results,
                "explanation": "Steam libraries were searched read-only, including non-standard LMP folders up to five directory levels below each common directory. No files were changed."
            }))
        }
        "mass_effect.lmp.scan" => {
            let Some(root) = request.params.get("path").and_then(Value::as_str) else {
                return failure(request.id, "invalid_params", "Select a parent folder to search for LMP installations");
            };
            match ferrum_mass_effect_module::scan_lmp_installs(Path::new(root)) {
                Ok(installations) => {
                    let count = installations.len();
                    success(request.id, json!({
                        "installations": installations,
                        "explanation": format!("Scanned the selected folder for LMP installations. Found {count} candidate(s); no files were changed.")
                    }))
                }
                Err(error) => failure(request.id, "lmp_scan_failed", error),
            }
        }
        "mass_effect.lmp.inspect" => {
            let Some(root) = request.params.get("path").and_then(Value::as_str) else {
                return failure(request.id, "invalid_params", "A selected LMP installation path is required");
            };
            match ferrum_mass_effect_module::inspect_lmp_install(Path::new(root)) {
                Ok(result) => success(request.id, serde_json::to_value(result).unwrap_or(Value::Null)),
                Err(error) => failure(request.id, "inspection_failed", error),
            }
        }
        "mass_effect.install.inspect_existing" => {
            let Some(root) = request.params.get("path").and_then(Value::as_str) else {
                return failure(request.id, "invalid_params", "A selected installation path is required");
            };
            match ferrum_mass_effect_module::inspect_existing_install(Path::new(root)) {
                Ok(result) => success(request.id, serde_json::to_value(result).unwrap_or(Value::Null)),
                Err(error) => failure(request.id, "inspection_failed", error),
            }
        }
        "mass_effect.update.inspect" => {
            let root = match resolve_lmp_root(&request.params) {
                Ok(root) => root,
                Err(error) => return failure(request.id, "lmp_discovery_failed", error),
            };
            let metadata = match ferrum_mass_effect_module::update::read_classic_mod_metadata(&root) {
                Ok(metadata) => metadata,
                Err(error) => return failure(request.id, "installed_metadata_read_failed", format!("Could not read installed LMP version from {}: {error}", root.display())),
            };
            let ferrum_metadata = match ferrum_mass_effect_module::update::read_ferrum_lmp_install_metadata(&root) {
                Ok(metadata) => metadata,
                Err(error) => return failure(request.id, "ferrum_lmp_metadata_read_failed", error),
            };
            let stored_update_code = ferrum_metadata.as_ref().and_then(|value| value.update_code)
                .or(metadata.update_code);
            let source_moddesc_code = if stored_update_code.is_none() {
                match request.params.get("source_moddesc_path")
                    .and_then(Value::as_str).filter(|path| !path.trim().is_empty()) {
                    Some(path) => match ferrum_mass_effect_module::update::read_classic_update_code_from_moddesc(Path::new(path)) {
                        Ok(code) => Some(code),
                        Err(error) => return failure(request.id, "source_moddesc_read_failed", error),
                    },
                    None => None,
                }
            } else {
                None
            };
            let update_code = stored_update_code.or(source_moddesc_code);
            let metadata_source = if ferrum_metadata.as_ref().is_some_and(|value| value.update_code.is_some()) {
                "Ferrum install metadata"
            } else if metadata.update_code.is_some() {
                "Installed ModDesc.ini"
            } else if source_moddesc_code.is_some() {
                "Selected source ModDesc.ini"
            } else if metadata.moddesc_path.eq_ignore_ascii_case("ModDesc.ini") {
                "ModDesc.ini"
            } else {
                "ME3Tweaks _metacmm.txt"
            };
            let installed_version = ferrum_metadata.as_ref().and_then(|value| value.mod_version.clone())
                .or_else(|| metadata.mod_version.clone());
            success(request.id, json!({
                "root": root.display().to_string(),
                "mod_name": metadata.mod_name,
                "installed_version": installed_version,
                "update_code": update_code,
                "metadata_source": metadata_source,
                "fme_installation_queries": [{
                    "component_id": "lmp",
                    "installation_root": root.display().to_string(),
                    "observed_version": installed_version
                }],
                "explanation": if update_code.is_some() {
                    "Installed LMP metadata was inspected locally. The classic ME3Tweaks update code was read from the source ModDesc or Ferrum's install metadata."
                } else {
                    "Installed LMP version was detected, but no classic updater code was found. Select the original LMP ModDesc.ini from the ME3Tweaks mod library, or enter its numeric UpdateCode manually. MetaCMM NEXUSUPDATECODE is a Nexus ID and is not valid here."
                }
            }))
        }
        "mass_effect.update.check" => {
            let root = match resolve_lmp_root(&request.params) {
                Ok(root) => root,
                Err(error) => return failure(request.id, "lmp_discovery_failed", error),
            };
            let metadata = match ferrum_mass_effect_module::update::read_classic_mod_metadata(&root) {
                Ok(metadata) => metadata,
                Err(error) => return failure(request.id, "installed_metadata_read_failed", format!("Could not read installed LMP metadata from {}: {error}", root.display())),
            };
            let ferrum_metadata = match ferrum_mass_effect_module::update::read_ferrum_lmp_install_metadata(&root) {
                Ok(metadata) => metadata,
                Err(error) => return failure(request.id, "ferrum_lmp_metadata_read_failed", error),
            };
            let version = request.params.get("installed_version").and_then(Value::as_str).map(str::to_owned)
                .or_else(|| ferrum_metadata.as_ref().and_then(|value| value.mod_version.clone()))
                .or_else(|| metadata.mod_version.clone());
            let Some(version) = version else {
                return failure(request.id, "invalid_params", "Installed LMP metadata was found, but it contains no release version");
            };
            // Accept both the numeric JSON form and the string supplied by the
            // module UI TextInput. Never use MetaCMM NEXUSUPDATECODE here: that
            // value is a Nexus mod ID, not a classic updater-service code.
            let requested_update_code = request.params.get("update_code").and_then(Value::as_u64)
                .or_else(|| request.params.get("update_code").and_then(Value::as_str)
                    .and_then(|value| value.trim().parse::<u64>().ok()));
            let stored_update_code = metadata.update_code
                .or_else(|| ferrum_metadata.as_ref().and_then(|value| value.update_code));
            let source_moddesc_code = if requested_update_code.is_none() && stored_update_code.is_none() {
                match request.params.get("source_moddesc_path")
                    .and_then(Value::as_str).filter(|path| !path.trim().is_empty()) {
                    Some(path) => match ferrum_mass_effect_module::update::read_classic_update_code_from_moddesc(Path::new(path)) {
                        Ok(code) => Some(code),
                        Err(error) => return failure(request.id, "source_moddesc_read_failed", error),
                    },
                    None => None,
                }
            } else {
                None
            };
            let update_code = requested_update_code
                .or_else(|| stored_update_code.map(u64::from))
                .or_else(|| source_moddesc_code.map(u64::from));
            let Some(update_code) = update_code else {
                return failure(request.id, "classic_update_code_required",
                    "The classic ME3Tweaks update code is missing. Select the original LMP ModDesc.ini from your ME3Tweaks mod library, or enter its numeric [Updates] UpdateCode (legacy [ModInfo] UpdateCode is accepted). MetaCMM [NEXUSUPDATECODE] is only a Nexus mod ID.");
            };
            let Ok(update_code) = u32::try_from(update_code) else {
                return failure(request.id, "invalid_params", "The ME3Tweaks update code is out of range");
            };
            if update_code == 0 {
                return failure(request.id, "invalid_params", "The ME3Tweaks update code must be greater than zero");
            }
            // Save the code before contacting the update service. This also
            // repairs metadata for an older install even if the remote check
            // later fails or reports that the installation is already current.
            let update_metadata_warning = persist_lmp_update_code(
                &root, &metadata, ferrum_metadata.as_ref(), update_code,
            );
            let force = request.params.get("force").and_then(Value::as_bool).unwrap_or(false);
            let key = match lmp_cache_key(&root) {
                Ok(key) => key,
                Err(error) => return failure(request.id, "update_plan_state_failed", error),
            };
            // A new check invalidates any previous approval first. This prevents
            // an old reviewed plan remaining applicable after an up-to-date or
            // failed check, or after the server has changed its published plan.
            let plan_dir = match reviewed_update_dir() {
                Ok(dir) => dir,
                Err(error) => return failure(request.id, "update_plan_state_failed", error),
            };
            if let Err(error) = take_reviewed_update(&plan_dir, &key) {
                return failure(request.id, "update_plan_state_failed", error);
            }
            match ferrum_mass_effect_module::update::check_update(&root, &version, update_code, force) {
                Ok(result) => {
                    if result.status == "update_available" {
                        let reviewed = ReviewedUpdate {
                            installed_version: result.installed_version.clone(),
                            manifest_xml: result.manifest_xml.clone(),
                            plan_id: result.plan_id.clone(),
                        };
                        if let Err(error) = save_reviewed_update(&plan_dir, &key, &reviewed) {
                            return failure(request.id, "update_plan_state_failed", error);
                        }
                    }
                    let mut response = update_summary(&result, false);
                    response["update_metadata_warning"] = json!(update_metadata_warning);
                    response["fme_installation_queries"] = json!([{
                        "component_id": "lmp",
                        "installation_root": root.display().to_string(),
                        "observed_version": result.installed_version
                    }]);
                    success(request.id, response)
                }
                Err(error) => failure(request.id, "update_check_failed", error),
            }
        }
        "mass_effect.milanhost.update.check" => {
            let root = match resolve_lmp_root(&request.params) {
                Ok(root) => root,
                Err(error) => return failure(request.id, "lmp_discovery_failed", error),
            };
            match ferrum_mass_effect_module::native_mods::check_milan_host_update(&root) {
                Ok(result) => {
                    let mut response = serde_json::to_value(result.clone()).unwrap_or(Value::Null);
                    if let Some(version) = result.installed_version.as_deref() {
                        response["fme_installation_queries"] = json!([{
                            "component_id": "milanhost",
                            "installation_root": root.display().to_string(),
                            "observed_version": version
                        }]);
                    }
                    success(request.id, response)
                }
                Err(error) => failure(request.id, "milanhost_update_check_failed", error),
            }
        }
        "mass_effect.milanhost.update.apply" => {
            let root = match resolve_lmp_root(&request.params) {
                Ok(root) => root,
                Err(error) => return failure(request.id, "lmp_discovery_failed", error),
            };
            match ferrum_mass_effect_module::native_mods::apply_milan_host_update(&root) {
                Ok(result) => {
                    let mut response = serde_json::to_value(result.clone()).unwrap_or(Value::Null);
                    if result.status == "updated" {
                        if let Some(version) = result.installed_version.as_deref() {
                            response["fme_installation_events"] = json!([{
                                "component_id": "milanhost",
                                "installation_root": root.display().to_string(),
                                "version": version,
                                "source": "ferrum_milanhost_updater",
                                "tracked_paths": [format!("Binaries/Win64/ASI/LMPMilanHost-v{version}.asi")]
                            }]);
                        }
                    }
                    success(request.id, response)
                }
                Err(error) => failure(request.id, "milanhost_update_failed", error),
            }
        }
        "mass_effect.update.apply" => {
            let root = match resolve_lmp_root(&request.params) {
                Ok(root) => root,
                Err(error) => return failure(request.id, "lmp_discovery_failed", error),
            };
            let approved = request.params.get("approved").and_then(Value::as_bool).unwrap_or(false);
            if !approved {
                return failure(request.id, "approval_required", "Press Apply reviewed update to explicitly approve the currently reviewed plan");
            }
            let key = match lmp_cache_key(&root) {
                Ok(key) => key,
                Err(error) => return failure(request.id, "lmp_discovery_failed", error),
            };
            let reviewed = match reviewed_update_dir().and_then(|dir| take_reviewed_update(&dir, &key)) {
                Ok(plan) => plan,
                Err(error) => return failure(request.id, "update_plan_state_failed", error),
            };
            let Some(reviewed) = reviewed else {
                return failure(request.id, "no_reviewed_update", "Check for updates and review the proposed file changes before applying an update");
            };
            match ferrum_mass_effect_module::update::apply_update(
                &root,
                &reviewed.installed_version,
                &reviewed.manifest_xml,
                &reviewed.plan_id,
                true,
            ) {
                Ok(result) => {
                    // Keep Ferrum's version/code record in sync with the
                    // deployed LMP metadata after a successful classic update.
                    // External installs acquire a sidecar on their first
                    // successful Ferrum update; their unrelated game files stay
                    // outside the updater's ownership set.
                    let sidecar_read = ferrum_mass_effect_module::update::read_ferrum_lmp_install_metadata(&root);
                    let existing_sidecar = sidecar_read.as_ref().ok().and_then(|value| value.clone());
                    let source_mod = ferrum_mass_effect_module::update::read_classic_mod_metadata(&root).ok();
                    let update_metadata_warning = match sidecar_read {
                        Err(error) => Some(format!("LMP files were updated, but Ferrum could not refresh its version metadata: {error}")),
                        Ok(_) => {
                            let update_metadata = ferrum_mass_effect_module::update::FerrumLmpInstallMetadata {
                                schema_version: 1,
                                update_code: Some(result.update_code),
                                mod_name: existing_sidecar.as_ref().and_then(|value| value.mod_name.clone())
                                    .or_else(|| source_mod.as_ref().and_then(|value| value.mod_name.clone())),
                                mod_version: Some(result.target_version.clone()),
                                archive_sha256: existing_sidecar.as_ref().and_then(|value| value.archive_sha256.clone()),
                            };
                            ferrum_mass_effect_module::update::write_ferrum_lmp_install_metadata(&root, &update_metadata).err()
                        }
                    };
                    let mut response = update_summary(&result, true);
                    response["update_metadata_warning"] = json!(update_metadata_warning);
                    response["fme_installation_events"] = json!([{
                        "component_id": "lmp",
                        "installation_root": root.display().to_string(),
                        "version": result.target_version.clone(),
                        "source": "ferrum_me3tweaks_classic_incremental_updater",
                        "tracked_paths": result.tracked_paths.clone()
                    }]);
                    success(request.id, response)
                }
                Err(error) => failure(request.id, "update_apply_failed", error),
            }
        }
        _ => failure(request.id, "method_not_found", format!("Unknown method: {}", request.method)),
    }
}

/// Core treats a reply over 1 MiB as a failure, which after a long install would
/// report failure for work that succeeded. Drop the file lists in that case.
fn fit_to_line_limit(mut reply: Value) -> Value {
    if serde_json::to_vec(&reply).is_ok_and(|bytes| bytes.len() < 1024 * 1024) { return reply; }
    let mut trimmed = false;
    if let Some(events) = reply.pointer_mut("/outcome/data/fme_installation_events").and_then(Value::as_array_mut) {
        for event in events {
            event["tracked_paths"] = json!([]);
            trimmed = true;
        }
    }
    if trimmed {
        reply["outcome"]["data"]["tracking_warning"] = json!("The file list was too large to send to Ferrum, so file tracking is incomplete.");
    }
    reply
}

fn main() {
    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();
    let mut stdout = io::BufWriter::new(io::stdout().lock());

    let Some(first_line) = lines.next() else { return; };
    let Ok(first_line) = first_line else { return; };
    if first_line.len() > MAX_LINE_BYTES { return; }
    let Ok(init) = serde_json::from_str::<InitializeRequest>(&first_line) else {
        eprintln!("Ferrum Core sent an invalid module initialization request");
        return;
    };
    let compatible = init.supported_protocols.iter().any(|range| {
        range.major == PROTOCOL.major
            && range.min_minor <= PROTOCOL.minor
            && range.max_minor >= PROTOCOL.minor
    });
    if init.module_id != MODULE_ID
        || init.module_version != MODULE_VERSION
        || init.host_version.trim().is_empty()
        || !compatible
    {
        eprintln!("Ferrum Core is incompatible with this Mass Effect module build");
        return;
    }
    let initialize_response = InitializeResponse {
        module_id: MODULE_ID.to_owned(),
        module_version: MODULE_VERSION.to_owned(),
        protocol: PROTOCOL,
        capabilities: vec![
            "module.ui.describe".into(),
            "mass_effect.install.inspect_existing".into(),
            "mass_effect.install.discover_steam".into(),
            "mass_effect.lmp.inspect".into(),
            "mass_effect.lmp.discover".into(),
            "mass_effect.lmp.scan".into(),
            "mass_effect.update.inspect".into(),
            "mass_effect.lmp.package.inspect".into(),
            "mass_effect.lmp.package.plan_mod".into(),
            "mass_effect.lmp.package.import".into(),
            "mass_effect.lmp.package.list".into(),
            "mass_effect.lmp.install.preflight".into(),
            "mass_effect.lmp.install.execute".into(),
            "mass_effect.update.check".into(),
            "mass_effect.update.apply".into(),
            "mass_effect.milanhost.update.check".into(),
            "mass_effect.milanhost.update.apply".into(),
        ],
    };
    if serde_json::to_writer(&mut stdout, &initialize_response).is_err()
        || writeln!(&mut stdout).is_err()
        || stdout.flush().is_err()
    {
        return;
    }

    for line in lines {
        let line = match line { Ok(line) => line, Err(_) => break };
        if line.len() > MAX_LINE_BYTES { break; }
        let response = match serde_json::from_str::<Request>(&line) {
            Ok(request) => dispatch(request),
            Err(error) => failure(0, "invalid_request", error.to_string()),
        };
        let reply = fit_to_line_limit(serde_json::to_value(&response).unwrap_or(Value::Null));
        if serde_json::to_writer(&mut stdout, &reply).is_err()
            || writeln!(&mut stdout).is_err()
            || stdout.flush().is_err()
        {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_the_ferrum_core_initialization_message() {
        let request = json!({
            "module_id": MODULE_ID,
            "module_version": MODULE_VERSION,
            "supported_protocols": [{"major": 1, "min_minor": 0, "max_minor": 0}],
            "host_version": "1.0.39"
        });
        let parsed: InitializeRequest = serde_json::from_value(request).unwrap();
        assert_eq!(parsed.module_id, MODULE_ID);
        assert_eq!(parsed.module_version, MODULE_VERSION);
        assert!(parsed.supported_protocols.iter().any(|range| {
            range.major == PROTOCOL.major
                && range.min_minor <= PROTOCOL.minor
                && range.max_minor >= PROTOCOL.minor
        }));
        assert_eq!(parsed.host_version, "1.0.39");
    }

    #[test]
    fn every_button_calls_a_method_declared_in_module_json() {
        let response = dispatch(Request {
            protocol: PROTOCOL, id: 1, method: "module.ui.describe".into(), params: Value::Null,
        });
        let ui = serde_json::to_value(response).unwrap();
        let manifest: Value = serde_json::from_str(include_str!("../module.json")).unwrap();
        let declared: Vec<&str> = manifest["rpc_permissions"].as_array().unwrap().iter()
            .filter_map(|rule| rule["method"].as_str()).collect();
        fn methods<'a>(value: &'a Value, out: &mut Vec<&'a str>) {
            match value {
                Value::Array(items) => items.iter().for_each(|item| methods(item, out)),
                Value::Object(object) => {
                    if let Some(method) = object.get("method").and_then(Value::as_str) { out.push(method); }
                    object.values().for_each(|item| methods(item, out));
                }
                _ => {}
            }
        }
        let mut used = Vec::new();
        methods(&ui, &mut used);
        assert!(!used.is_empty());
        for method in used { assert!(declared.contains(&method), "{method} is missing from module.json"); }
    }

    #[test]
    fn oversized_replies_lose_only_the_file_lists() {
        let paths = vec!["BioGame/DLC/DLC_MOD/CookedPCConsole/File.pcc"; 30_000];
        let reply = json!({"outcome": {"data": {"status": "installed",
            "fme_installation_events": [{"component_id": "lmp", "tracked_paths": paths}]}}});
        let fitted = fit_to_line_limit(reply);
        assert!(serde_json::to_vec(&fitted).unwrap().len() < 1024 * 1024);
        assert_eq!(fitted["outcome"]["data"]["status"], "installed");
    }

    #[test]
    fn a_reviewed_update_survives_to_the_next_process_and_is_used_once() {
        let dir = std::env::temp_dir().join(format!("ferrum-review-test-{}", std::process::id()));
        let plan = ReviewedUpdate { installed_version: "1".into(), manifest_xml: "<x/>".into(), plan_id: "p".into() };
        save_reviewed_update(&dir, "/games/lmp", &plan).unwrap();
        assert!(take_reviewed_update(&dir, "/games/other").unwrap().is_none());
        assert_eq!(take_reviewed_update(&dir, "/games/lmp").unwrap().unwrap().plan_id, "p");
        assert!(take_reviewed_update(&dir, "/games/lmp").unwrap().is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn recovered_classic_update_code_is_persisted_for_future_checks() {
        let root = std::env::temp_dir().join(format!("ferrum-lmp-code-test-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let metadata = ferrum_mass_effect_module::update::ClassicModMetadata {
            mod_name: Some("Legendary Edition Multiplayer".into()),
            mod_version: Some("1.0.36".into()),
            update_code: None,
            moddesc_path: "ME3Tweaks _metacmm.txt".into(),
            referenced_files: None,
            referenced_directories: None,
        };
        assert!(persist_lmp_update_code(&root, &metadata, None, 42001).is_none());
        let stored = ferrum_mass_effect_module::update::read_ferrum_lmp_install_metadata(&root)
            .unwrap().unwrap();
        assert_eq!(stored.update_code, Some(42001));
        assert_eq!(stored.mod_version.as_deref(), Some("1.0.36"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn module_ui_description_uses_core_declarative_ui_schema() {
        let response = dispatch(Request {
            protocol: PROTOCOL,
            id: 7,
            method: "module.ui.describe".into(),
            params: Value::Null,
        });
        let encoded = serde_json::to_value(response).unwrap();
        let contribution: Value = encoded
            .pointer("/outcome/data")
            .cloned()
            .expect("successful UI response must include data");
        assert_eq!(contribution["schema_version"], 1);
        assert_eq!(contribution["module_id"], MODULE_ID);
        assert!(contribution["screens"].as_array().is_some_and(|screens| !screens.is_empty()));
        let nodes = contribution["screens"][0]["nodes"][0]["children"].as_array().unwrap();
        assert_eq!(contribution["screens"][0]["nodes"][0]["type"], "group");
        let game_nodes = nodes.iter()
            .find(|node| node["id"] == "game-discovery-group")
            .and_then(|node| node["children"].as_array())
            .expect("game discovery group must contain its workflow");
        let lmp_nodes = nodes.iter()
            .find(|node| node["id"] == "lmp-discovery-group")
            .and_then(|node| node["children"].as_array())
            .expect("LMP discovery group must contain its workflow");
        assert!(game_nodes.iter().any(|node| node["id"] == "discover-steam"
            && node["action"]["method"] == "mass_effect.install.discover_steam"));
        assert!(lmp_nodes.iter().any(|node| node["id"] == "discover-lmp"
            && node["action"]["method"] == "mass_effect.lmp.discover"));
        assert!(lmp_nodes.iter().any(|node| node["type"] == "folder_picker" && node["id"] == "lmp-path"));
        assert!(lmp_nodes.iter().any(|node| node["id"] == "inspect-lmp"
            && node["action"]["method"] == "mass_effect.lmp.inspect"
            && node["action"]["params"]["path"]["$input"] == "lmp-path"));
        let update_nodes = contribution["screens"][2]["nodes"][0]["children"].as_array().unwrap();
        assert!(update_nodes.iter().any(|node| node["type"] == "file_picker"
            && node["id"] == "lmp-source-moddesc"));
        let update_group = update_nodes.iter()
            .find(|node| node["id"] == "lmp-update-auto-group")
            .and_then(|node| node["children"].as_array())
            .expect("automatic LMP update actions must be present");
        assert!(update_group.iter().any(|node| node["id"] == "check-updates-auto"
            && node["action"]["params"]["source_moddesc_path"]["$input"] == "lmp-source-moddesc"));
        let install_nodes = contribution["screens"][1]["nodes"][0]["children"].as_array().unwrap();
        assert_eq!(contribution["screens"][1]["nodes"][0]["type"], "group");
        assert!(install_nodes.iter().any(|node| node["type"] == "file_picker" && node["id"] == "lmp-archive"));
        assert!(install_nodes.iter().any(|node| node["id"] == "preflight-lmp-install"
            && node["action"]["method"] == "mass_effect.lmp.install.preflight"));
        assert!(install_nodes.iter().any(|node| node["id"] == "execute-lmp-install"
            && node["action"]["method"] == "mass_effect.lmp.install.execute"
            && node["action"]["params"]["archive_path"]["$input"] == "lmp-archive"
            && node["action"]["params"]["game_root"]["$input"] == "lmp-game-root"
            && node["action"]["params"]["target_root"]["$input"] == "lmp-target-root"));
        assert!(install_nodes.iter().any(|node| node["type"] == "status"
            && node["id"] == "lmp-preflight-result" && node["key"] == "preflight-lmp-install"));
        assert!(install_nodes.iter().any(|node| node["type"] == "status"
            && node["id"] == "lmp-install-result" && node["key"] == "execute-lmp-install"));
        assert!(install_nodes.iter().any(|node| node["id"] == "inspect-lmp-package"
            && node["action"]["method"] == "mass_effect.lmp.package.inspect"));
        assert!(install_nodes.iter().any(|node| node["id"] == "import-lmp-package"
            && node["action"]["method"] == "mass_effect.lmp.package.import"));
        assert!(install_nodes.iter().any(|node| node["id"] == "list-lmp-packages"
            && node["action"]["method"] == "mass_effect.lmp.package.list"));
    }
}
