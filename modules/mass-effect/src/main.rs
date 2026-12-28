#![recursion_limit = "256"]

use ferrum_mass_effect_module::archive;
mod lmp_update_chain;
mod me3tweaks_manager;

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


fn resolve_launcher_root(params: &Value) -> Result<std::path::PathBuf, String> {
    if let Some(path) = params.get("launcher_path").and_then(Value::as_str)
        .filter(|path| !path.trim().is_empty()) {
        return Ok(std::path::PathBuf::from(path));
    }
    let lmp_root = resolve_lmp_root(params)?;
    let parent = lmp_root.parent().ok_or("LMP installation has no sibling Launcher directory")?;
    Ok(parent.join("Launcher"))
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
                    "launcher_installation_root": result.launcher_installation_root,
                    "launcher_mod_version": result.launcher_mod_version,
                    "launcher_mod_tracked_paths": result.launcher_mod_tracked_paths,
                    "launcher_mod_backup": result.launcher_mod_backup,
                    "launcher_mod_warning": result.launcher_mod_warning,
                    "launcher_support_files": result.launcher_support_files,
                    "launcher_support_warning": result.launcher_support_warning,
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
                        },
                        {
                            "component_id": "milan-launcher",
                            "installation_root": result.launcher_installation_root,
                            "version": result.launcher_mod_version,
                            "source": "ferrum_project_milan_launcher_mod",
                            "tracked_paths": result.launcher_mod_tracked_paths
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
                    "id": "overview",
                    "title": "Overview",
                    "nodes": [
                        {
                            "type": "text",
                            "id": "overview-intro",
                            "text": "Manage Mass Effect Legendary Edition Multiplayer (Project Milan) from one place. Start with Install LMP or Update LMP. Ferrum can detect existing Steam and LMP installations automatically; discovery is read-only."
                        },
                        {
                            "type": "group",
                            "id": "overview-detection",
                            "label": "Detected installations",
                            "children": [
                                {
                                    "type": "action",
                                    "id": "overview-detect-game",
                                    "label": "Detect Mass Effect installations",
                                    "action": {"method": "mass_effect.install.discover_steam", "params": {}}
                                },
                                {
                                    "type": "status",
                                    "id": "overview-detect-game-result",
                                    "key": "overview-detect-game"
                                },
                                {
                                    "type": "data_list",
                                    "id": "overview-game-installations",
                                    "key": "overview-detect-game",
                                    "collection": "installations",
                                    "primary_field": "game_root",
                                    "secondary_fields": ["source", "prefix_found"]
                                },
                                {
                                    "type": "action",
                                    "id": "overview-detect-lmp",
                                    "label": "Detect existing LMP installations",
                                    "action": {"method": "mass_effect.lmp.discover", "params": {}}
                                },
                                {
                                    "type": "status",
                                    "id": "overview-detect-lmp-result",
                                    "key": "overview-detect-lmp"
                                },
                                {
                                    "type": "data_list",
                                    "id": "overview-lmp-installations",
                                    "key": "overview-detect-lmp",
                                    "collection": "installations",
                                    "primary_field": "lmp_root",
                                    "secondary_fields": ["source"]
                                }
                            ]
                        },
                        {
                            "type": "text",
                            "id": "overview-actions-intro",
                            "text": "Most users only need the two main actions below. Supporting components and specialist recovery tools are in Maintenance and Advanced."
                        },
                        {
                            "type": "dialog",
                            "id": "fresh-lmp-install-dialog",
                            "label": "Install LMP",
                            "children": [
                                {
                                    "type": "text",
                                    "id": "fresh-lmp-install-help",
                                    "text": "Use the complete official Project Milan package archive (.7z or .zip), not a .lmpdelta update. Select the original Mass Effect 3 game directory and a separate LMP destination. Ferrum checks the package and required source files before changing anything. The original LE3 game files are not modified."
                                },
                                {
                                    "type": "file_picker",
                                    "id": "lmp-archive",
                                    "label": "Complete Project Milan package",
                                    "placeholder": "Choose the downloaded .7z or .zip archive"
                                },
                                {
                                    "type": "folder_picker",
                                    "id": "lmp-game-root",
                                    "label": "Original Mass Effect 3 game directory",
                                    "placeholder": "Select Game/ME3 or the directory containing Binaries/Win64"
                                },
                                {
                                    "type": "folder_picker",
                                    "id": "lmp-target-root",
                                    "label": "New LMP installation destination",
                                    "placeholder": "Choose a new or empty folder, for example Game/LMP"
                                },
                                {
                                    "type": "folder_picker",
                                    "id": "lmp-backup-root",
                                    "label": "ME3Tweaks backup (optional)",
                                    "placeholder": "Select a backup only if you have one"
                                },
                                {
                                    "type": "action",
                                    "id": "preflight-lmp-install",
                                    "label": "Check installation requirements",
                                    "action": {
                                        "method": "mass_effect.lmp.install.preflight",
                                        "params": {
                                            "archive_path": {"$input": "lmp-archive"},
                                            "game_root": {"$input": "lmp-game-root"},
                                            "target_root": {"$input": "lmp-target-root"},
                                            "backup_root": {"$input": "lmp-backup-root"}
                                        }
                                    }
                                },
                                {
                                    "type": "status",
                                    "id": "lmp-preflight-result",
                                    "key": "preflight-lmp-install"
                                },
                                {
                                    "type": "action",
                                    "id": "execute-lmp-install",
                                    "label": "Install Project Milan LMP",
                                    "action": {
                                        "method": "mass_effect.lmp.install.execute",
                                        "params": {
                                            "archive_path": {"$input": "lmp-archive"},
                                            "game_root": {"$input": "lmp-game-root"},
                                            "target_root": {"$input": "lmp-target-root"},
                                            "backup_root": {"$input": "lmp-backup-root"}
                                        }
                                    }
                                },
                                {
                                    "type": "status",
                                    "id": "lmp-install-result",
                                    "key": "execute-lmp-install"
                                }
                            ]
                        },
                        {
                            "type": "dialog",
                            "id": "official-lmp-update-dialog",
                            "label": "Update LMP",
                            "children": [
                                {
                                    "type": "text",
                                    "id": "official-lmp-update-help",
                                    "text": "This is the normal update route. Ferrum reads the installed version from LMP metadata, checks the official ME3Tweaks Delta v2 chain, verifies the update and stages the replacement before applying it. Close the game before applying. If no direct Delta is available, use Full-package recovery in Advanced."
                                },
                                {
                                    "type": "folder_picker",
                                    "id": "update-path",
                                    "label": "Installed LMP folder (optional)",
                                    "placeholder": "Leave blank for unique Steam discovery, or select the exact LMP root"
                                },
                                {
                                    "type": "action",
                                    "id": "detect-lmp-delta-version",
                                    "label": "Detect installed LMP version",
                                    "action": {
                                        "method": "mass_effect.update.inspect",
                                        "params": {"path": {"$input": "update-path"}}
                                    }
                                },
                                {
                                    "type": "status",
                                    "id": "detect-lmp-delta-version-result",
                                    "key": "detect-lmp-delta-version"
                                },
                                {
                                    "type": "text_input",
                                    "id": "delta-installed-version",
                                    "label": "Installed LMP version",
                                    "placeholder": "Automatically filled when detection succeeds",
                                    "value_from": "detect-lmp-delta-version",
                                    "value_path": "/installed_version"
                                },
                                {
                                    "type": "action",
                                    "id": "check-official-lmp-delta",
                                    "label": "Check official LMP Delta update",
                                    "action": {
                                        "method": "mass_effect.lmp.update.delta.check",
                                        "params": {
                                            "path": {"$input": "update-path"},
                                            "installed_version": {"$input": "delta-installed-version"}
                                        }
                                    }
                                },
                                {
                                    "type": "status",
                                    "id": "official-lmp-delta-check-result",
                                    "key": "check-official-lmp-delta"
                                },
                                {
                                    "type": "data_list",
                                    "id": "official-lmp-delta-details",
                                    "key": "check-official-lmp-delta",
                                    "collection": "updates",
                                    "primary_field": "to_version",
                                    "secondary_fields": ["from_version", "size", "format_version"]
                                },
                                {
                                    "type": "folder_picker",
                                    "id": "delta-update-game-root",
                                    "label": "Mass Effect 3 game directory",
                                    "placeholder": "Select Game/ME3 from the same Steam installation"
                                },
                                {
                                    "type": "action",
                                    "id": "apply-official-lmp-delta",
                                    "label": "Apply official LMP update",
                                    "action": {
                                        "method": "mass_effect.lmp.update.delta.apply",
                                        "params": {
                                            "path": {"$input": "update-path"},
                                            "installed_version": {"$input": "delta-installed-version"},
                                            "game_root": {"$input": "delta-update-game-root"}
                                        }
                                    }
                                },
                                {
                                    "type": "status",
                                    "id": "official-lmp-delta-apply-result",
                                    "key": "apply-official-lmp-delta"
                                }
                            ]
                        },
                        {
                            "type": "dialog",
                            "id": "lmp-location-dialog",
                            "label": "Find or inspect an installation",
                            "children": [
                                {
                                    "type": "text",
                                    "id": "lmp-location-help",
                                    "text": "Automatic detection searches native and Flatpak Steam libraries. Use the manual folders only when the installation is outside a normal Steam location or more than one candidate exists."
                                },
                                {
                                    "type": "action",
                                    "id": "locate-steam-game",
                                    "label": "Search Steam libraries",
                                    "action": {"method": "mass_effect.install.discover_steam", "params": {}}
                                },
                                {
                                    "type": "status",
                                    "id": "locate-steam-game-result",
                                    "key": "locate-steam-game"
                                },
                                {
                                    "type": "data_list",
                                    "id": "locate-steam-game-list",
                                    "key": "locate-steam-game",
                                    "collection": "installations",
                                    "primary_field": "game_root",
                                    "secondary_fields": ["source", "prefix_found"]
                                },
                                {
                                    "type": "folder_picker",
                                    "id": "manual-game-path",
                                    "label": "Mass Effect Legendary Edition folder",
                                    "placeholder": "Select the game installation directory"
                                },
                                {
                                    "type": "action",
                                    "id": "inspect-game",
                                    "label": "Inspect selected game",
                                    "action": {
                                        "method": "mass_effect.install.inspect_existing",
                                        "params": {"path": {"$input": "manual-game-path"}}
                                    }
                                },
                                {
                                    "type": "status",
                                    "id": "inspect-game-result",
                                    "key": "inspect-game"
                                },
                                {
                                    "type": "action",
                                    "id": "locate-existing-lmp",
                                    "label": "Search Steam libraries for LMP",
                                    "action": {"method": "mass_effect.lmp.discover", "params": {}}
                                },
                                {
                                    "type": "status",
                                    "id": "locate-existing-lmp-result",
                                    "key": "locate-existing-lmp"
                                },
                                {
                                    "type": "data_list",
                                    "id": "locate-existing-lmp-list",
                                    "key": "locate-existing-lmp",
                                    "collection": "installations",
                                    "primary_field": "lmp_root",
                                    "secondary_fields": ["source"]
                                },
                                {
                                    "type": "folder_picker",
                                    "id": "manual-lmp-path",
                                    "label": "LMP installation folder",
                                    "placeholder": "Select the exact LMP root to inspect"
                                },
                                {
                                    "type": "action",
                                    "id": "inspect-lmp",
                                    "label": "Inspect selected LMP installation",
                                    "action": {
                                        "method": "mass_effect.lmp.inspect",
                                        "params": {"path": {"$input": "manual-lmp-path"}}
                                    }
                                },
                                {
                                    "type": "status",
                                    "id": "inspect-lmp-result",
                                    "key": "inspect-lmp"
                                }
                            ]
                        }
                    ]
                },
                {
                    "id": "maintenance",
                    "title": "Maintenance",
                    "nodes": [
                        {
                            "type": "text",
                            "id": "maintenance-intro",
                            "text": "These Project Milan support components update independently from the LMP game files. You normally only need to check or repair them when Ferrum reports a problem."
                        },
                        {
                            "type": "dialog",
                            "id": "milanhost-update-dialog",
                            "label": "Update MilanHost",
                            "children": [
                                {
                                    "type": "text",
                                    "id": "milanhost-update-help",
                                    "text": "MilanHost is installed in the LMP game's ASI folder. Checking or updating it does not reinstall LMP and does not change unrelated ASI plugins. Leave the folder blank for automatic discovery when only one LMP installation is found."
                                },
                                {
                                    "type": "folder_picker",
                                    "id": "milanhost-game-path",
                                    "label": "LMP game folder (optional)",
                                    "placeholder": "Leave blank for automatic discovery, or select the LMP root"
                                },
                                {
                                    "type": "action",
                                    "id": "check-milanhost-updates",
                                    "label": "Check MilanHost version",
                                    "action": {
                                        "method": "mass_effect.milanhost.update.check",
                                        "params": {"path": {"$input": "milanhost-game-path"}}
                                    }
                                },
                                {
                                    "type": "status",
                                    "id": "milanhost-check-result",
                                    "key": "check-milanhost-updates"
                                },
                                {
                                    "type": "action",
                                    "id": "apply-milanhost-update",
                                    "label": "Install or update MilanHost",
                                    "action": {
                                        "method": "mass_effect.milanhost.update.apply",
                                        "params": {"path": {"$input": "milanhost-game-path"}}
                                    }
                                },
                                {
                                    "type": "status",
                                    "id": "milanhost-apply-result",
                                    "key": "apply-milanhost-update"
                                }
                            ]
                        },
                        {
                            "type": "dialog",
                            "id": "milan-launcher-update-dialog",
                            "label": "Update Milan Launcher support",
                            "children": [
                                {
                                    "type": "text",
                                    "id": "milan-launcher-update-help",
                                    "text": "This updates Project Milan support in the separate Legendary Edition Launcher directory. It is independent of both LMP and MilanHost. Ferrum preserves unrelated ASI plugins and backs up managed files during replacement."
                                },
                                {
                                    "type": "action",
                                    "id": "check-milan-launcher-updates",
                                    "label": "Check Launcher support",
                                    "action": {
                                        "method": "mass_effect.milanlauncher.update.check",
                                        "params": {}
                                    }
                                },
                                {
                                    "type": "status",
                                    "id": "milan-launcher-check-result",
                                    "key": "check-milan-launcher-updates"
                                },
                                {
                                    "type": "action",
                                    "id": "apply-milan-launcher-update",
                                    "label": "Install or repair Launcher support",
                                    "action": {
                                        "method": "mass_effect.milanlauncher.update.apply",
                                        "params": {}
                                    }
                                },
                                {
                                    "type": "status",
                                    "id": "milan-launcher-apply-result",
                                    "key": "apply-milan-launcher-update"
                                },
                                {
                                    "type": "folder_picker",
                                    "id": "milan-launcher-path",
                                    "label": "Launcher folder (manual fallback)",
                                    "placeholder": "Select the folder containing MassEffectLauncher.exe"
                                },
                                {
                                    "type": "action",
                                    "id": "check-milan-launcher-updates-manual",
                                    "label": "Check selected Launcher folder",
                                    "action": {
                                        "method": "mass_effect.milanlauncher.update.check",
                                        "params": {"launcher_path": {"$input": "milan-launcher-path"}}
                                    }
                                },
                                {
                                    "type": "status",
                                    "id": "milan-launcher-manual-check-result",
                                    "key": "check-milan-launcher-updates-manual"
                                },
                                {
                                    "type": "action",
                                    "id": "apply-milan-launcher-update-manual",
                                    "label": "Install or repair selected folder",
                                    "action": {
                                        "method": "mass_effect.milanlauncher.update.apply",
                                        "params": {"launcher_path": {"$input": "milan-launcher-path"}}
                                    }
                                },
                                {
                                    "type": "status",
                                    "id": "milan-launcher-manual-apply-result",
                                    "key": "apply-milan-launcher-update-manual"
                                }
                            ]
                        }
                    ]
                },
                {
                    "id": "advanced",
                    "title": "Advanced",
                    "nodes": [
                        {
                            "type": "text",
                            "id": "advanced-intro",
                            "text": "Most users do not need these tools. They are kept here for older installations, manual recovery, package inspection and compatibility troubleshooting."
                        },
                        {
                            "type": "dialog",
                            "id": "full-package-recovery-dialog",
                            "label": "Full-package LMP recovery",
                            "children": [
                                {
                                    "type": "text",
                                    "id": "full-package-recovery-help",
                                    "text": "Use this only when no direct official Delta is available or the current installation cannot be updated with a Delta. Select a complete Project Milan package archive, not a .lmpdelta file. Ferrum builds a replacement beside the current installation and retains a rollback copy."
                                },
                                {
                                    "type": "file_picker",
                                    "id": "full-lmp-update-archive",
                                    "label": "Complete Project Milan package",
                                    "placeholder": "Select the official complete .7z or .zip archive"
                                },
                                {
                                    "type": "folder_picker",
                                    "id": "full-lmp-update-game-root",
                                    "label": "Original Mass Effect 3 game folder",
                                    "placeholder": "Select Game/ME3 from the same Steam installation"
                                },
                                {
                                    "type": "folder_picker",
                                    "id": "full-lmp-update-backup-root",
                                    "label": "ME3Tweaks backup (optional)",
                                    "placeholder": "Select a backup only if you have one"
                                },
                                {
                                    "type": "action",
                                    "id": "preflight-full-lmp-update",
                                    "label": "Check recovery requirements",
                                    "action": {
                                        "method": "mass_effect.lmp.update.full.preflight",
                                        "params": {
                                            "archive_path": {"$input": "full-lmp-update-archive"},
                                            "game_root": {"$input": "full-lmp-update-game-root"},
                                            "target_root": {"$input": "update-path"},
                                            "backup_root": {"$input": "full-lmp-update-backup-root"}
                                        }
                                    }
                                },
                                {
                                    "type": "status",
                                    "id": "full-lmp-update-preflight-result",
                                    "key": "preflight-full-lmp-update"
                                },
                                {
                                    "type": "action",
                                    "id": "apply-full-lmp-update",
                                    "label": "Rebuild and replace LMP installation",
                                    "action": {
                                        "method": "mass_effect.lmp.update.full.apply",
                                        "params": {
                                            "archive_path": {"$input": "full-lmp-update-archive"},
                                            "game_root": {"$input": "full-lmp-update-game-root"},
                                            "target_root": {"$input": "update-path"},
                                            "backup_root": {"$input": "full-lmp-update-backup-root"}
                                        }
                                    }
                                },
                                {
                                    "type": "status",
                                    "id": "full-lmp-update-apply-result",
                                    "key": "apply-full-lmp-update"
                                }
                            ]
                        },
                        {
                            "type": "dialog",
                            "id": "legacy-updater-dialog",
                            "label": "Legacy ME3Tweaks updater",
                            "children": [
                                {
                                    "type": "text",
                                    "id": "legacy-updater-help",
                                    "text": "Compatibility only. Use this for an older LMP package that explicitly has a numeric ME3Tweaks UpdateCode. Normal deployed LMP installations use _metacmm.txt metadata and should use the official Delta v2 updater instead."
                                },
                                {
                                    "type": "folder_picker",
                                    "id": "legacy-lmp-path",
                                    "label": "Legacy LMP installation folder",
                                    "placeholder": "Select the installation that needs the classic update"
                                },
                                {
                                    "type": "text_input",
                                    "id": "classic-update-code",
                                    "label": "Classic ME3Tweaks UpdateCode",
                                    "placeholder": "Numeric UpdateCode from the older ModDesc"
                                },
                                {
                                    "type": "action",
                                    "id": "classic-update-check",
                                    "label": "Check legacy incremental update",
                                    "action": {
                                        "method": "mass_effect.update.classic.check",
                                        "params": {
                                            "path": {"$input": "legacy-lmp-path"},
                                            "classic_update_code": {"$input": "classic-update-code"}
                                        }
                                    }
                                },
                                {
                                    "type": "status",
                                    "id": "classic-update-check-result",
                                    "key": "classic-update-check"
                                },
                                {
                                    "type": "data_list",
                                    "id": "classic-update-file-plan",
                                    "key": "classic-update-check",
                                    "collection": "files",
                                    "primary_field": "path",
                                    "secondary_fields": ["state", "expected_size"]
                                },
                                {
                                    "type": "action",
                                    "id": "classic-update-apply",
                                    "label": "Apply reviewed legacy update",
                                    "action": {
                                        "method": "mass_effect.update.classic.apply",
                                        "params": {"path": {"$input": "legacy-lmp-path"}}
                                    }
                                },
                                {
                                    "type": "status",
                                    "id": "classic-update-apply-result",
                                    "key": "classic-update-apply"
                                }
                            ]
                        },
                        {
                            "type": "dialog",
                            "id": "nexus-recovery-dialog",
                            "label": "Nexus recovery and file history",
                            "children": [
                                {
                                    "type": "text",
                                    "id": "nexus-recovery-help",
                                    "text": "This is a manual recovery/reference route, not the official binary Delta updater. Core uses your connected Nexus account to retrieve published file metadata. Ferrum follows only author-declared old-file to new-file links and never treats a downloaded archive as a binary patch automatically."
                                },
                                {
                                    "type": "action",
                                    "id": "fetch-nexus-lmp-files",
                                    "label": "Fetch Project Milan files from Nexus",
                                    "action": {"method": "mass_effect.nexus.lmp_files", "params": {}}
                                },
                                {
                                    "type": "status",
                                    "id": "fetch-nexus-lmp-files-result",
                                    "key": "fetch-nexus-lmp-files"
                                },
                                {
                                    "type": "data_list",
                                    "id": "nexus-lmp-files",
                                    "key": "fetch-nexus-lmp-files",
                                    "collection": "nexus_files",
                                    "primary_field": "name",
                                    "secondary_fields": ["version", "category_name", "file_id"],
                                    "row_action": {
                                        "method": "mass_effect.nexus.file.download",
                                        "params": {
                                            "game_domain": "masseffectlegendaryedition",
                                            "mod_id": 2009,
                                            "file_id": {"$item": "file_id"},
                                            "file_name": {"$item": "file_name"},
                                            "expected_size": {"$item": "size_in_bytes"},
                                            "nxm_link": {"$input": "nxm-link"}
                                        }
                                    },
                                    "row_action_label": "Download archive with Ferrum"
                                },
                                {
                                    "type": "data_list",
                                    "id": "nexus-lmp-file-updates",
                                    "key": "fetch-nexus-lmp-files",
                                    "collection": "nexus_file_updates",
                                    "primary_field": "new_file_name",
                                    "secondary_fields": ["old_file_name", "new_file_id"]
                                },
                                {
                                    "type": "action",
                                    "id": "inspect-installed-version",
                                    "label": "Detect installed LMP version",
                                    "action": {
                                        "method": "mass_effect.update.inspect",
                                        "params": {"path": {"$input": "update-path"}}
                                    }
                                },
                                {
                                    "type": "action",
                                    "id": "check-updates",
                                    "label": "Check Nexus update history",
                                    "action": {
                                        "method": "mass_effect.update.chain.check",
                                        "params": {"path": {"$input": "update-path"}}
                                    }
                                },
                                {
                                    "type": "text_input",
                                    "id": "nxm-link",
                                    "label": "Nexus Download with Manager link (optional)",
                                    "placeholder": "Paste the complete nxm:// link for a selected file",
                                    "secret": true
                                },
                                {
                                    "type": "status",
                                    "id": "inspect-version-result",
                                    "key": "inspect-installed-version"
                                },
                                {
                                    "type": "status",
                                    "id": "ordered-updates-result",
                                    "key": "check-updates"
                                },
                                {
                                    "type": "data_list",
                                    "id": "lmp-update-steps",
                                    "key": "check-updates",
                                    "collection": "steps",
                                    "primary_field": "version",
                                    "secondary_fields": ["name", "file_id", "category_name"],
                                    "row_action": {
                                        "method": "mass_effect.nexus.file.download",
                                        "params": {
                                            "game_domain": "masseffectlegendaryedition",
                                            "mod_id": 2009,
                                            "file_id": {"$item": "file_id"},
                                            "file_name": {"$item": "file_name"},
                                            "expected_size": {"$item": "size_in_bytes"},
                                            "nxm_link": {"$input": "nxm-link"}
                                        }
                                    },
                                    "row_action_label": "Download archive with Ferrum"
                                }
                            ]
                        },
                        {
                            "type": "dialog",
                            "id": "me3tweaks-manager-dialog",
                            "label": "ME3Tweaks Manager fallback",
                            "children": [
                                {
                                    "type": "text",
                                    "id": "me3tweaks-manager-help",
                                    "text": "Optional last resort only. ME3Tweaks Manager is a Windows application running through Steam Proton. Ferrum's native installer and official LMP Delta updater do not require it."
                                },
                                {
                                    "type": "action",
                                    "id": "install-me3tweaks-manager",
                                    "label": "Download and install ME3Tweaks Manager",
                                    "action": {"method": "mass_effect.me3tweaks.manager.install", "params": {}}
                                },
                                {
                                    "type": "status",
                                    "id": "install-me3tweaks-manager-result",
                                    "key": "install-me3tweaks-manager"
                                },
                                {
                                    "type": "action",
                                    "id": "reopen-me3tweaks-manager",
                                    "label": "Find and open installed Manager",
                                    "action": {"method": "mass_effect.me3tweaks.manager.reopen", "params": {}}
                                },
                                {
                                    "type": "status",
                                    "id": "reopen-me3tweaks-manager-result",
                                    "key": "reopen-me3tweaks-manager"
                                }
                            ]
                        },
                        {
                            "type": "dialog",
                            "id": "lmp-package-tools-dialog",
                            "label": "Inspect or import LMP package",
                            "children": [
                                {
                                    "type": "text",
                                    "id": "lmp-package-tools-help",
                                    "text": "These are diagnostic and library actions. Importing an archive stores an immutable copy in Ferrum's module data; it does not install or apply the package."
                                },
                                {
                                    "type": "file_picker",
                                    "id": "diagnostic-lmp-archive",
                                    "label": "Package archive",
                                    "placeholder": "Select the LMP .7z or .zip archive"
                                },
                                {
                                    "type": "action",
                                    "id": "inspect-lmp-package",
                                    "label": "Inspect archive contents",
                                    "action": {
                                        "method": "mass_effect.lmp.package.inspect",
                                        "params": {"path": {"$input": "diagnostic-lmp-archive"}}
                                    }
                                },
                                {
                                    "type": "status",
                                    "id": "inspect-lmp-package-result",
                                    "key": "inspect-lmp-package"
                                },
                                {
                                    "type": "action",
                                    "id": "import-lmp-package",
                                    "label": "Import archive into Ferrum",
                                    "action": {
                                        "method": "mass_effect.lmp.package.import",
                                        "params": {"path": {"$input": "diagnostic-lmp-archive"}}
                                    }
                                },
                                {
                                    "type": "status",
                                    "id": "import-lmp-package-result",
                                    "key": "import-lmp-package"
                                },
                                {
                                    "type": "action",
                                    "id": "plan-lmp-mod",
                                    "label": "Preview Project Milan file mapping",
                                    "action": {
                                        "method": "mass_effect.lmp.package.plan_mod",
                                        "params": {"path": {"$input": "diagnostic-lmp-archive"}}
                                    }
                                },
                                {
                                    "type": "status",
                                    "id": "plan-lmp-mod-result",
                                    "key": "plan-lmp-mod"
                                },
                                {
                                    "type": "action",
                                    "id": "list-lmp-packages",
                                    "label": "Show imported LMP packages",
                                    "action": {"method": "mass_effect.lmp.package.list", "params": {}}
                                },
                                {
                                    "type": "status",
                                    "id": "list-lmp-packages-result",
                                    "key": "list-lmp-packages"
                                }
                            ]
                        }
                    ]
                }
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
                "explanation": "LMP was searched for automatically in each discovered Steam Legendary Edition installation and its conventional LMP subdirectories. No files were changed."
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
            let installed_version = ferrum_metadata.as_ref().and_then(|value| value.mod_version.clone())
                .or_else(|| metadata.mod_version.clone());
            let metadata_source = if ferrum_metadata.as_ref().and_then(|value| value.mod_version.as_ref()).is_some() {
                "Ferrum install metadata"
            } else if metadata.mod_version.is_some() {
                "Installed LMP metadata"
            } else {
                "Unknown"
            };
            success(request.id, json!({
                "root": root.display().to_string(),
                "mod_name": metadata.mod_name,
                "installed_version": installed_version,
                "metadata_source": metadata_source,
                "fme_installation_queries": [{
                    "component_id": "lmp",
                    "installation_root": root.display().to_string(),
                    "observed_version": installed_version
                }],
                "explanation": "Installed LMP version was read locally. Nexus update-chain lookup does not require a ME3Tweaks classic update code."
            }))
        }
        "mass_effect.lmp.update.delta.check" => {
            let root = match resolve_lmp_root(&request.params) {
                Ok(root) => root,
                Err(error) => return failure(request.id, "lmp_discovery_failed", error),
            };
            let Some(installed_version) = request.params.get("installed_version").and_then(Value::as_str) else {
                return failure(request.id, "invalid_params", "Enter the currently installed LMP version");
            };
            match ferrum_mass_effect_module::install_executor::check_project_milan_delta_update(&root, installed_version) {
                Ok(result) => {
                    let mut value = serde_json::to_value(result.clone()).unwrap_or(Value::Null);
                    if let Some(object) = value.as_object_mut() {
                        object.insert("root".into(), json!(root.display().to_string()));
                        object.insert("update_method".into(), json!("official_me3tweaks_lmp_delta_v2"));
                        object.insert("fme_installation_queries".into(), json!([{
                            "component_id":"lmp",
                            "installation_root":root.display().to_string(),
                            "observed_version":result.installed_version
                        }]));
                        object.insert("updates".into(), if result.delta_available {
                            json!([{
                                "from_version": result.delta_from_version,
                                "to_version": result.delta_to_version,
                                "size": result.delta_archive_size,
                                "bundle_size": result.delta_bundle_size,
                                "format_version": result.delta_format_version
                            }])
                        } else { json!([]) });
                    }
                    success(request.id, value)
                }
                Err(error) => failure(request.id, "lmp_delta_update_check_failed", error),
            }
        }
        "mass_effect.lmp.update.delta.apply" => {
            let root = match resolve_lmp_root(&request.params) {
                Ok(root) => root,
                Err(error) => return failure(request.id, "lmp_discovery_failed", error),
            };
            let Some(installed_version) = request.params.get("installed_version").and_then(Value::as_str) else {
                return failure(request.id, "invalid_params", "Enter the currently installed LMP version");
            };
            let Some(game_root) = request.params.get("game_root").and_then(Value::as_str) else {
                return failure(request.id, "invalid_params", "Select the Mass Effect Legendary Edition game directory first");
            };
            match ferrum_mass_effect_module::install_executor::execute_project_milan_delta_update(
                &root, installed_version, Path::new(game_root),
            ) {
                Ok(mut value) => {
                    if let Some(object) = value.as_object_mut() {
                        let version = object.get("updated_version").cloned().unwrap_or(Value::Null);
                        object.insert("fme_installation_events".into(), json!([{
                            "component_id":"lmp",
                            "installation_root":root.display().to_string(),
                            "version":version,
                            "source":"ferrum_official_lmp_delta_v2",
                            "tracked_paths":[]
                        }]));
                    }
                    success(request.id, value)
                }
                Err(error) => failure(request.id, "lmp_delta_update_apply_failed", error),
            }
        }
        "mass_effect.lmp.update.full.preflight" => {
            let Some(archive) = request.params.get("archive_path").and_then(Value::as_str) else {
                return failure(request.id, "invalid_params", "Select the full official LMP package archive first");
            };
            let Some(game_root) = request.params.get("game_root").and_then(Value::as_str) else {
                return failure(request.id, "invalid_params", "Select the original LE3 source game directory first");
            };
            // The update-path UI field is optional. An empty string must not
            // become Path::new("") (which produces a misleading ENOENT); use
            // the same safe, unique Steam LMP discovery used by other updater
            // operations when the user has not supplied an explicit LMP root.
            let target_root = match resolve_lmp_root(&json!({
                "path": request.params.get("target_root").and_then(Value::as_str).unwrap_or("")
            })) {
                Ok(path) => path,
                Err(error) => return failure(request.id, "lmp_installation_not_found", error),
            };
            let backup_root = request.params.get("backup_root").and_then(Value::as_str)
                .filter(|path| !path.trim().is_empty()).map(Path::new);
            match ferrum_mass_effect_module::install_executor::preflight_project_milan_update(
                Path::new(archive), Path::new(game_root), backup_root, &target_root,
            ) {
                Ok(value) => success(request.id, value),
                Err(error) => failure(request.id, "full_lmp_update_preflight_failed", error),
            }
        }
        "mass_effect.lmp.update.full.apply" => {
            let Some(archive) = request.params.get("archive_path").and_then(Value::as_str) else {
                return failure(request.id, "invalid_params", "Select the full official LMP package archive first");
            };
            let Some(game_root) = request.params.get("game_root").and_then(Value::as_str) else {
                return failure(request.id, "invalid_params", "Select the original LE3 source game directory first");
            };
            // The update-path UI field is optional. An empty string must not
            // become Path::new("") (which produces a misleading ENOENT); use
            // the same safe, unique Steam LMP discovery used by other updater
            // operations when the user has not supplied an explicit LMP root.
            let target_root = match resolve_lmp_root(&json!({
                "path": request.params.get("target_root").and_then(Value::as_str).unwrap_or("")
            })) {
                Ok(path) => path,
                Err(error) => return failure(request.id, "lmp_installation_not_found", error),
            };
            let backup_root = request.params.get("backup_root").and_then(Value::as_str)
                .filter(|path| !path.trim().is_empty()).map(Path::new);
            match ferrum_mass_effect_module::install_executor::execute_project_milan_update(
                Path::new(archive), Path::new(game_root), backup_root, &target_root,
            ) {
                Ok(result) => {
                    let installation_root = result.installation_root.clone();
                    let mod_version = result.mod_version.clone();
                    let launcher_root = result.launcher_installation_root.clone();
                    let lmp_paths = result.lmp_tracked_paths.clone();
                    let milanhost_version = result.milanhost_version.clone();
                    let milanhost_paths = result.milanhost_tracked_paths.clone();
                    let launcher_version = result.launcher_mod_version.clone();
                    let launcher_paths = result.launcher_support_files.clone();
                    success(request.id, json!({
                        "status":result.status,
                        "installation_root":installation_root.clone(),
                        "mod_version":mod_version.clone(),
                        "archive_sha256":result.archive_sha256,
                        "retained_backup":result.retained_backup,
                        "milanhost_version":milanhost_version.clone(),
                        "milanhost_tracked_paths":milanhost_paths.clone(),
                        "lmp_tracked_paths":lmp_paths,
                        "launcher_installation_root":launcher_root.clone(),
                        "launcher_mod_version":launcher_version.clone(),
                        "launcher_mod_warning":result.launcher_mod_warning,
                        "launcher_support_files":launcher_paths.clone(),
                        "launcher_support_warning":result.launcher_support_warning,
                        "fme_installation_events":[
                            {
                                "component_id":"lmp",
                                "installation_root":installation_root,
                                "version":mod_version,
                                "source":"ferrum_full_package_lmp_update",
                                "tracked_paths":lmp_paths
                            },
                            {
                                "component_id":"milanhost",
                                "installation_root":installation_root,
                                "version":milanhost_version,
                                "source":"ferrum_full_package_lmp_update",
                                "tracked_paths":milanhost_paths
                            },
                            {
                                "component_id":"milan-launcher",
                                "installation_root":launcher_root,
                                "version":launcher_version,
                                "source":"ferrum_full_package_lmp_update",
                                "tracked_paths":launcher_paths
                            }
                        ]
                    }))
                },
                Err(error) => failure(request.id, "full_lmp_update_failed", error),
            }
        }
        "mass_effect.update.classic.check" => {
            let root = match resolve_lmp_root(&request.params) {
                Ok(root) => root,
                Err(error) => return failure(request.id, "lmp_discovery_failed", error),
            };
            let manual_update_code = request.params.get("classic_update_code")
                .and_then(|value| value.as_u64().or_else(|| value.as_str()?.trim().parse::<u64>().ok()))
                .and_then(|value| u32::try_from(value).ok());
            match ferrum_mass_effect_module::update::check_classic_lmp_update(&root, manual_update_code) {
                Ok(mut result) => {
                    if let Some(object) = result.as_object_mut() {
                        object.insert("root".into(), json!(root.display().to_string()));
                        object.insert("update_method".into(), json!("me3tweaks_classic_incremental"));
                        if let Some(version) = object.get("installed_version").cloned() {
                            object.insert("fme_installation_queries".into(), json!([{
                                "component_id": "lmp",
                                "installation_root": root.display().to_string(),
                                "observed_version": version
                            }]));
                        }
                    }
                    success(request.id, result)
                }
                Err(error) => failure(request.id, "classic_lmp_update_check_failed", error),
            }
        }
        "mass_effect.update.classic.apply" => {
            let root = match resolve_lmp_root(&request.params) {
                Ok(root) => root,
                Err(error) => return failure(request.id, "lmp_discovery_failed", error),
            };
            match ferrum_mass_effect_module::update::apply_reviewed_classic_lmp_update(&root) {
                Ok(mut result) => {
                    if let Some(object) = result.as_object_mut() {
                        object.insert("root".into(), json!(root.display().to_string()));
                        object.insert("update_method".into(), json!("me3tweaks_classic_incremental"));
                        if let Some(version) = object.get("target_version").cloned() {
                            let tracked_paths = object.get("tracked_paths").cloned().unwrap_or_else(|| json!([]));
                            object.insert("fme_installation_events".into(), json!([{
                                "component_id": "lmp",
                                "installation_root": root.display().to_string(),
                                "version": version,
                                "source": "ferrum_me3tweaks_classic_updater",
                                "tracked_paths": tracked_paths
                            }]));
                        }
                    }
                    success(request.id, result)
                }
                Err(error) => failure(request.id, "classic_lmp_update_apply_failed", error),
            }
        }
        "mass_effect.nexus.lmp_files" => {
            success(request.id, json!({
                "status": "requesting",
                "nexus_requests": [{
                    "id": "lmp-files",
                    "operation": "mod_files",
                    "game_domain": "masseffectlegendaryedition",
                    "mod_id": 2009
                }]
            }))
        }
        "mass_effect.update.chain.check" => {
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
            let installed_version = ferrum_metadata.as_ref().and_then(|value| value.mod_version.clone())
                .or_else(|| metadata.mod_version.clone());
            let Some(installed_version) = installed_version else {
                return failure(request.id, "installed_version_unknown", "Ferrum found the LMP installation but could not read its release version. No update chain can be selected safely.");
            };
            success(request.id, json!({
                "status": "requesting",
                "root": root.display().to_string(),
                "fme_installation_queries": [{
                    "component_id": "lmp",
                    "installation_root": root.display().to_string(),
                    "observed_version": installed_version
                }],
                "nexus_requests": [{
                    "id": "lmp-update-chain",
                    "operation": "mod_files",
                    "game_domain": "masseffectlegendaryedition",
                    "mod_id": 2009,
                    "installed_version": installed_version
                }]
            }))
        }
        "mass_effect.milanlauncher.update.check" => {
            let root = match resolve_launcher_root(&request.params) {
                Ok(root) => root,
                Err(error) => return failure(request.id, "milan_launcher_discovery_failed", error),
            };
            match ferrum_mass_effect_module::native_mods::check_milan_launcher_update(&root) {
                Ok(result) => {
                    let mut response = serde_json::to_value(result.clone()).unwrap_or(Value::Null);
                    if let Some(version) = result.installed_version.as_deref() {
                        response["fme_installation_queries"] = json!([{
                            "component_id": "milan-launcher",
                            "installation_root": root.display().to_string(),
                            "observed_version": version
                        }]);
                    }
                    success(request.id, response)
                }
                Err(error) => failure(request.id, "milan_launcher_update_check_failed", error),
            }
        }
        "mass_effect.milanlauncher.update.apply" => {
            let root = match resolve_launcher_root(&request.params) {
                Ok(root) => root,
                Err(error) => return failure(request.id, "milan_launcher_discovery_failed", error),
            };
            match ferrum_mass_effect_module::native_mods::apply_milan_launcher_update(&root) {
                Ok(result) => {
                    let mut response = serde_json::to_value(result.clone()).unwrap_or(Value::Null);
                    if result.status == "updated" {
                        if let Some(version) = result.installed_version.as_deref() {
                            response["fme_installation_events"] = json!([{
                                "component_id": "milan-launcher",
                                "installation_root": root.display().to_string(),
                                "version": version,
                                "source": "ferrum_milan_launcher_updater",
                                "tracked_paths": [
                                    format!("ASI/{}", result.asset_name),
                                    "bink2w64.dll",
                                    "bink2w64_original.dll",
                                    "vcruntime140.dll",
                                    "vcruntime140_1.dll",
                                    "msvcp140.dll",
                                    "concrt140.dll"
                                ]
                            }]);
                        }
                    }
                    success(request.id, response)
                }
                Err(error) => failure(request.id, "milan_launcher_update_failed", error),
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
        "mass_effect.me3tweaks.manager.install" => {
            match me3tweaks_manager::download_and_launch_installer() {
                Ok(result) => success(request.id, serde_json::to_value(result).unwrap_or(Value::Null)),
                Err(error) => failure(request.id, "me3tweaks_manager_install_failed", error),
            }
        }
        "mass_effect.me3tweaks.manager.launch" => {
            let Some(path) = request.params.get("executable_path").and_then(Value::as_str) else {
                return failure(request.id, "invalid_params", "Select the ME3Tweaks Manager installer or executable first");
            };
            match me3tweaks_manager::launch_executable(Path::new(path)) {
                Ok(result) => success(request.id, serde_json::to_value(result).unwrap_or(Value::Null)),
                Err(error) => failure(request.id, "me3tweaks_manager_launch_failed", error),
            }
        }
        "mass_effect.me3tweaks.manager.reopen" => {
            match me3tweaks_manager::launch_saved_manager() {
                Ok(result) => success(request.id, serde_json::to_value(result).unwrap_or(Value::Null)),
                Err(error) => failure(request.id, "me3tweaks_manager_reopen_failed", error),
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
            "mass_effect.lmp.update.delta.check".into(),
            "mass_effect.lmp.update.delta.apply".into(),
            "mass_effect.lmp.update.full.preflight".into(),
            "mass_effect.lmp.update.full.apply".into(),
            "mass_effect.update.classic.check".into(),
            "mass_effect.update.classic.apply".into(),
            "mass_effect.lmp.package.inspect".into(),
            "mass_effect.lmp.package.plan_mod".into(),
            "mass_effect.lmp.package.import".into(),
            "mass_effect.lmp.package.list".into(),
            "mass_effect.lmp.install.preflight".into(),
            "mass_effect.lmp.install.execute".into(),
            "mass_effect.nexus.lmp_files".into(),
            "mass_effect.nexus.file.download".into(),
            "mass_effect.update.chain.check".into(),
            "mass_effect.milanlauncher.update.check".into(),
            "mass_effect.milanlauncher.update.apply".into(),
            "mass_effect.milanhost.update.check".into(),
            "mass_effect.milanhost.update.apply".into(),
            "mass_effect.me3tweaks.manager.install".into(),
            "mass_effect.me3tweaks.manager.launch".into(),
            "mass_effect.me3tweaks.manager.reopen".into(),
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
            "host_version": "1.0.47"
        });
        let parsed: InitializeRequest = serde_json::from_value(request).unwrap();
        assert_eq!(parsed.module_id, MODULE_ID);
        assert_eq!(parsed.module_version, MODULE_VERSION);
        assert!(parsed.supported_protocols.iter().any(|range| {
            range.major == PROTOCOL.major
                && range.min_minor <= PROTOCOL.minor
                && range.max_minor >= PROTOCOL.minor
        }));
        assert_eq!(parsed.host_version, "1.0.47");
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
        for method in used {
            let core_owned = method.starts_with("core.nexus.");
            assert!(core_owned || declared.contains(&method), "{method} is missing from module.json");
        }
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
        assert!(update_nodes.iter().any(|node| node["type"] == "folder_picker"
            && node["id"] == "update-path"));
        let delta_position = update_nodes.iter().position(|node| node["id"] == "official-lmp-delta-workflow")
            .expect("official Delta updater must be present");
        let legacy_position = update_nodes.iter().position(|node| node["id"] == "classic-lmp-legacy-workflow")
            .expect("legacy classic updater must remain available");
        assert!(delta_position < legacy_position, "official Delta must appear before the classic updater");
        let legacy_nodes = update_nodes.iter()
            .find(|node| node["id"] == "classic-lmp-legacy-workflow")
            .and_then(|node| node["children"].as_array())
            .expect("classic updater must be nested under the legacy fallback");
        assert!(legacy_nodes.iter().any(|node| node["type"] == "text_input"
            && node["id"] == "classic-update-code"));
        let delta_nodes = update_nodes.iter()
            .find(|node| node["id"] == "official-lmp-delta-workflow")
            .and_then(|node| node["children"].as_array())
            .expect("official LMP Delta workflow must contain its actions");
        assert!(delta_nodes.iter().any(|node| node["id"] == "delta-installed-version"
            && node["type"] == "text_input"));
        assert!(delta_nodes.iter().any(|node| node["id"] == "check-official-lmp-delta"
            && node["action"]["method"] == "mass_effect.lmp.update.delta.check"
            && node["action"]["params"]["installed_version"]["$input"] == "delta-installed-version"));
        assert!(delta_nodes.iter().any(|node| node["id"] == "apply-official-lmp-delta"
            && node["action"]["method"] == "mass_effect.lmp.update.delta.apply"));
        let full_package_nodes = update_nodes.iter()
            .find(|node| node["id"] == "full-package-lmp-update-workflow")
            .and_then(|node| node["children"].as_array())
            .expect("full-package LMP update workflow must contain its actions");
        assert!(full_package_nodes.iter().any(|node| node["id"] == "preflight-full-lmp-update"
            && node["action"]["method"] == "mass_effect.lmp.update.full.preflight"));
        assert!(full_package_nodes.iter().any(|node| node["id"] == "apply-full-lmp-update"
            && node["action"]["method"] == "mass_effect.lmp.update.full.apply"));
        assert!(legacy_nodes.iter().any(|node| node["id"] == "classic-update-check"
            && node["action"]["method"] == "mass_effect.update.classic.check"
            && node["action"]["params"]["path"]["$input"] == "update-path"
            && node["action"]["params"]["classic_update_code"]["$input"] == "classic-update-code"));
        assert!(legacy_nodes.iter().any(|node| node["id"] == "classic-update-apply"
            && node["action"]["method"] == "mass_effect.update.classic.apply"
            && node["action"]["params"]["path"]["$input"] == "update-path"));
        assert!(legacy_nodes.iter().any(|node| node["type"] == "status"
            && node["id"] == "classic-update-check-result" && node["key"] == "classic-update-check"));
        assert!(legacy_nodes.iter().any(|node| node["type"] == "status"
            && node["id"] == "classic-update-apply-result" && node["key"] == "classic-update-apply"));
        assert!(update_nodes.iter().any(|node| node["id"] == "inspect-installed-version"
            && node["action"]["method"] == "mass_effect.update.inspect"));
        assert!(update_nodes.iter().any(|node| node["id"] == "check-updates"
            && node["action"]["method"] == "mass_effect.update.chain.check"
            && node["action"]["params"]["path"]["$input"] == "update-path"));
        assert!(update_nodes.iter().any(|node| node["id"] == "fetch-nexus-lmp-files"
            && node["action"]["method"] == "mass_effect.nexus.lmp_files"));
        assert!(update_nodes.iter().any(|node| node["id"] == "nexus-lmp-files"
            && node["row_action"]["method"] == "mass_effect.nexus.file.download"
            && node["row_action"]["params"]["mod_id"] == 2009
            && node["row_action"]["params"]["file_id"]["$item"] == "file_id"
            && node["row_action"]["params"]["file_name"]["$item"] == "file_name"
            && node["row_action"]["params"]["expected_size"]["$item"] == "size_in_bytes"));
        assert!(!update_nodes.iter().any(|node| node["id"] == "lmp-update-steps"
            && node["row_action"]["method"] == "core.nexus.file.download"));
        assert!(update_nodes.iter().any(|node| node["type"] == "data_list"
            && node["id"] == "nexus-lmp-files"
            && node["key"] == "fetch-nexus-lmp-files"
            && node["collection"] == "nexus_files"));
        assert!(update_nodes.iter().any(|node| node["type"] == "data_list"
            && node["id"] == "nexus-lmp-file-updates"
            && node["key"] == "fetch-nexus-lmp-files"
            && node["collection"] == "nexus_file_updates"));
        assert!(update_nodes.iter().any(|node| node["type"] == "status"
            && node["id"] == "ordered-updates-result" && node["key"] == "check-updates"));
        assert!(!update_nodes.iter().any(|node| node["type"] == "text_input"
            && node["id"] == "nexus-api-key"));
        assert!(update_nodes.iter().any(|node| node["type"] == "text_input"
            && node["id"] == "nxm-link" && node["secret"] == true));
        assert!(update_nodes.iter().any(|node| node["type"] == "data_list"
            && node["id"] == "lmp-update-steps"
            && node["key"] == "check-updates"
            && node["collection"] == "steps"
            && node["secondary_fields"][2] == "category_name"
            && node["row_action"]["method"] == "mass_effect.nexus.file.download"
            && node["row_action"]["params"]["file_id"]["$item"] == "file_id"
            && node["row_action"]["params"]["file_name"]["$item"] == "file_name"
            && node["row_action"]["params"]["expected_size"]["$item"] == "size_in_bytes"));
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
        let manager_nodes = contribution["screens"][5]["nodes"][0]["children"].as_array().unwrap();
        assert!(manager_nodes.iter().any(|node| node["id"] == "install-me3tweaks-manager"
            && node["action"]["method"] == "mass_effect.me3tweaks.manager.install"));
        assert!(manager_nodes.iter().any(|node| node["id"] == "reopen-me3tweaks-manager"
            && node["action"]["method"] == "mass_effect.me3tweaks.manager.reopen"));
        assert!(!manager_nodes.iter().any(|node| node["type"] == "file_picker"));
    }
}
