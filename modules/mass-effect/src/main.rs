use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::path::Path;

const MODULE_ID: &str = "io.github.waddon1.mass-effect";
const MODULE_VERSION: &str = env!("CARGO_PKG_VERSION");
const PROTOCOL: ProtocolVersion = ProtocolVersion { major: 1, minor: 0 };
const MAX_LINE_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Serialize, Deserialize)]
struct ProtocolVersion { major: u16, minor: u16 }
#[derive(Deserialize)]
struct ProtocolRange { major: u16, min_minor: u16, max_minor: u16 }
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
fn dispatch(request: Request) -> Response {
    if request.protocol.major != PROTOCOL.major {
        return failure(request.id, "protocol_mismatch", "Unsupported protocol major version");
    }
    match request.method.as_str() {
        "initialize" => {
            let init: Result<InitializeParams, _> = serde_json::from_value(request.params);
            let Ok(init) = init else { return failure(request.id, "invalid_params", "Invalid initialize parameters"); };
            let compatible = init.supported_protocols.iter().any(|range| range.major == PROTOCOL.major && range.min_minor <= PROTOCOL.minor && range.max_minor >= PROTOCOL.minor);
            if init.module_id != MODULE_ID || !compatible {
                return failure(request.id, "incompatible_host", "Host does not support this module identity or protocol version");
            }
            success(request.id, json!({
                "module_id": MODULE_ID, "module_version": MODULE_VERSION, "protocol": PROTOCOL,
                "capabilities": [
                    "module.ui.describe", "mass_effect.install.inspect_existing",
                    "mass_effect.install.discover_steam", "mass_effect.lmp.inspect",
                    "mass_effect.update.check", "mass_effect.update.apply"
                ]
            }))
        }
        "module.ui.describe" => success(request.id, json!({
            "title": "Mass Effect Legendary Edition",
            "platform": "linux",
            "sections": [
                {"id":"multiplayer","title":"Legendary Edition Multiplayer","description":"Install, inspect, repair and launch the LMP environment."},
                {"id":"updates","title":"Updates","description":"Check for verified incremental updates and review changes before applying."},
                {"id":"downloads","title":"Downloads","description":"Import LMP packages, Launcher Mod files and individual mod archives."},
                {"id":"installed_mods","title":"Installed mods","description":"Review imported mods and their installation state."}
            ],
            "actions": [
                {"id":"discover_steam","method":"mass_effect.install.discover_steam","label":"Find Steam installations"},
                {"id":"inspect_existing","method":"mass_effect.install.inspect_existing","label":"Inspect existing installation"},
                {"id":"inspect_lmp","method":"mass_effect.lmp.inspect","label":"Identify LMP installation and version"},
                {"id":"check_updates","method":"mass_effect.update.check","label":"Check for updates"}
            ]
        })),
        "mass_effect.install.discover_steam" => {
            let results = ferrum_mass_effect_module::discover_steam_installs();
            success(request.id, json!({
                "platform":"linux", "steam_app_id":ferrum_mass_effect_module::STEAM_APP_ID,
                "installations":results,
                "explanation":"Steam libraries were scanned read-only. A discovered game directory is not proof that LMP is installed."
            }))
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
        "mass_effect.update.check" => {
            let Some(root) = request.params.get("path").and_then(Value::as_str) else {
                return failure(request.id, "invalid_params", "An LMP mod installation path is required");
            };
            let metadata = ferrum_mass_effect_module::update::read_classic_mod_metadata(Path::new(root)).ok();
            let version = request.params.get("installed_version").and_then(Value::as_str).map(str::to_owned)
                .or_else(|| metadata.as_ref().and_then(|value| value.mod_version.clone()));
            let Some(version) = version else {
                return failure(request.id, "invalid_params", "The installed mod version is required; supply it or provide ModDesc.ini with modver");
            };
            let update_code = request.params.get("update_code").and_then(Value::as_u64)
                .or_else(|| metadata.as_ref().and_then(|value| value.update_code).map(u64::from));
            let Some(update_code) = update_code else {
                return failure(request.id, "invalid_params", "The ME3Tweaks classic update code is required; supply it or provide ModDesc.ini with updatecode");
            };
            let Ok(update_code) = u32::try_from(update_code) else {
                return failure(request.id, "invalid_params", "The ME3Tweaks update code is out of range");
            };
            if update_code == 0 {
                return failure(request.id, "invalid_params", "The ME3Tweaks update code must be greater than zero");
            }
            let force = request.params.get("force").and_then(Value::as_bool).unwrap_or(false);
            match ferrum_mass_effect_module::update::check_update(Path::new(root), &version, update_code, force) {
                Ok(result) => success(request.id, serde_json::to_value(result).unwrap_or(Value::Null)),
                Err(error) => failure(request.id, "update_check_failed", error),
            }
        }
        "mass_effect.update.apply" => {
            let Some(root) = request.params.get("path").and_then(Value::as_str) else {
                return failure(request.id, "invalid_params", "An LMP mod installation path is required");
            };
            let Some(version) = request.params.get("installed_version").and_then(Value::as_str) else {
                return failure(request.id, "invalid_params", "The installed mod version is required");
            };
            let Some(manifest) = request.params.get("manifest_xml").and_then(Value::as_str) else {
                return failure(request.id, "invalid_params", "The reviewed ME3Tweaks XML manifest is required");
            };
            let Some(plan_id) = request.params.get("plan_id").and_then(Value::as_str) else {
                return failure(request.id, "invalid_params", "The reviewed update plan identifier is required");
            };
            let approved = request.params.get("approved").and_then(Value::as_bool).unwrap_or(false);
            match ferrum_mass_effect_module::update::apply_update(Path::new(root), version, manifest, plan_id, approved) {
                Ok(result) => success(request.id, serde_json::to_value(result).unwrap_or(Value::Null)),
                Err(error) => failure(request.id, "update_apply_failed", error),
            }
        }
        _ => failure(request.id, "method_not_found", format!("Unknown method: {}", request.method)),
    }
}

#[derive(Deserialize)]
struct InitializeParams { module_id: String, supported_protocols: Vec<ProtocolRange> }

fn main() {
    let stdin = io::stdin();
    let mut stdout = io::BufWriter::new(io::stdout().lock());
    for line in stdin.lock().lines() {
        let line = match line { Ok(line) => line, Err(_) => break };
        if line.len() > MAX_LINE_BYTES { break; }
        let response = match serde_json::from_str::<Request>(&line) {
            Ok(request) => dispatch(request),
            Err(error) => failure(0, "invalid_request", error.to_string()),
        };
        if serde_json::to_writer(&mut stdout, &response).is_err() || writeln!(&mut stdout).is_err() { break; }
        if stdout.flush().is_err() { break; }
    }
}
