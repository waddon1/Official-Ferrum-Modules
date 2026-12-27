//! Microsoft device-code authentication and Minecraft Services session management.
use keyring::Entry;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const CLIENT_ID: &str = match option_env!("FERRUM_MSA_CLIENT_ID") {
    Some(value) if !value.is_empty() => value,
    _ => "4c29a12f-71de-4491-897a-9bccb85094d0",
};
const DEVICE_URL: &str = "https://login.microsoftonline.com/consumers/oauth2/v2.0/devicecode";
const TOKEN_URL: &str = "https://login.microsoftonline.com/consumers/oauth2/v2.0/token";
const SCOPE: &str = "XboxLive.signin offline_access";
const SERVICE: &str = "io.github.waddon1.ferrum.minecraft";
const REFRESH_TOKEN_KEY: &str = "microsoft-refresh-token";
const CURSEFORGE_KEY: &str = "curseforge-api-key";
const USER_AGENT: &str = concat!("Ferrum-Minecraft-Module/", env!("CARGO_PKG_VERSION"));
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
static LOGIN_IN_PROGRESS: AtomicBool = AtomicBool::new(false);
static LOGIN_GENERATION: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Serialize, Deserialize)]
pub struct Account {
    pub username: String,
    pub uuid: String,
}

#[derive(Deserialize)]
struct DeviceCode {
    device_code: String,
    user_code: String,
    verification_uri: String,
    #[serde(default)]
    verification_uri_complete: Option<String>,
    expires_in: u64,
    #[serde(default = "default_interval")]
    interval: u64,
}
fn default_interval() -> u64 { 5 }

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

fn root() -> PathBuf { crate::module_root() }
fn account_path() -> PathBuf { root().join("microsoft-account.json") }
fn pending_path() -> PathBuf { root().join(".microsoft-device-session.json") }
fn login_state_path() -> PathBuf { root().join("microsoft-login-state.json") }

fn write_login_state(value: &Value) -> Result<(), String> {
    let bytes = serde_json::to_vec(value).map_err(|error| format!("could not serialize Microsoft sign-in state: {error}"))?;
    save_private(&login_state_path(), &bytes)
}

fn read_login_state() -> Option<Value> {
    let bytes = fs::read(login_state_path()).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn login_outcome_state(outcome: Result<Value, String>) -> Value {
    match outcome {
        Ok(result) => json!({
            "state":"complete",
            "username":result.get("username").cloned().unwrap_or(Value::Null),
            "message":"Microsoft sign-in completed."
        }),
        Err(message) => json!({"state":"failed","message":message}),
    }
}

fn pending_login_details(state: &Value) -> Result<(String, u64, u64), String> {
    let device_code = state.get("device_code").and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty() && value.len() <= 4096
            && !value.chars().any(char::is_control))
        .ok_or_else(|| "pending Microsoft sign-in has an invalid device code".to_owned())?
        .to_owned();
    let expires_at = state.get("expires_at").and_then(Value::as_u64)
        .filter(|value| *value > 0)
        .ok_or_else(|| "pending Microsoft sign-in has an invalid expiry".to_owned())?;
    let interval = state.get("interval").and_then(Value::as_u64).unwrap_or(5).clamp(5, 300);
    Ok((device_code, expires_at, interval))
}

fn spawn_login_poll(generation: u64) {
    tokio::spawn(async move {
        let outcome = complete_login_for_generation(generation).await;
        if LOGIN_GENERATION.load(Ordering::Acquire) == generation {
            let state = login_outcome_state(outcome);
            if let Err(error) = write_login_state(&state) {
                eprintln!("Minecraft Microsoft sign-in state could not be saved: {error}");
            }
            LOGIN_IN_PROGRESS.store(false, Ordering::Release);
        }
    });
}
fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .https_only(true)
        .user_agent(USER_AGENT)
        .timeout(HTTP_TIMEOUT)
        .build()
        .map_err(|error| format!("could not configure Microsoft authentication client: {error}"))
}

fn credential() -> Result<Entry, String> {
    Entry::new(SERVICE, REFRESH_TOKEN_KEY).map_err(|e| format!("could not open operating-system credential store: {e}"))
}
fn now() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()) }

fn save_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    fs::create_dir_all(root()).map_err(|e| format!("could not create Minecraft module data directory: {e}"))?;
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)
            .map_err(|e| format!("could not create private authentication file: {e}"))?;
        use std::io::Write;
        file.write_all(bytes).map_err(|e| e.to_string())?;
        file.sync_all().map_err(|e| e.to_string())?;
    }
    #[cfg(not(unix))]
    fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| format!("could not publish authentication file: {e}"))
}

pub fn status() -> Result<Value, String> {
    let signed_in = if account_path().is_file() {
        let bytes = fs::read(account_path()).map_err(|e| format!("could not read account profile: {e}"))?;
        let account: Account = serde_json::from_slice(&bytes).map_err(|e| format!("account profile is invalid: {e}"))?;
        match credential()?.get_password() {
            Ok(_) => return Ok(json!({
                "signed_in":true,
                "username":account.username,
                "uuid":account.uuid,
                "login_state":"complete"
            })),
            Err(keyring::Error::NoEntry) => false,
            Err(error) => return Err(format!("could not check Microsoft credentials in the operating-system credential store: {error}")),
        }
    } else {
        false
    };

    let mut result = json!({"signed_in":signed_in});
    if let Some(state) = read_login_state() {
        if let Some(state_name) = state.get("state").and_then(Value::as_str) {
            result["login_state"] = json!(state_name);
        }
        if let Some(message) = state.get("message").and_then(Value::as_str) {
            result["message"] = json!(message);
        }
        if let Some(expires_at) = state.get("expires_at").and_then(Value::as_u64) {
            result["expires_at"] = json!(expires_at);
        }
    }
    if !signed_in && result.get("message").is_none() && account_path().exists() {
        result["message"] = json!("Microsoft refresh token is missing; sign in again.");
    }
    Ok(result)
}

pub async fn begin_login() -> Result<Value, String> {
    if CLIENT_ID.trim().is_empty() {
        return Err("Microsoft sign-in is not configured in this build. Set FERRUM_MSA_CLIENT_ID to an approved Microsoft application ID and rebuild the Minecraft module.".into());
    }
    let client = http_client()?;
    let response = client.post(DEVICE_URL).form(&[("client_id", CLIENT_ID), ("scope", SCOPE)]).send().await
        .map_err(|e| format!("could not start Microsoft sign-in: {e}"))?.error_for_status()
        .map_err(|e| format!("Microsoft rejected sign-in: {e}"))?;
    let device: DeviceCode = response.json().await.map_err(|e| format!("invalid Microsoft device-code response: {e}"))?;
    if device.device_code.trim().is_empty() || device.user_code.trim().is_empty()
        || device.verification_uri.trim().is_empty() || device.expires_in == 0
    {
        return Err("Microsoft returned an incomplete or expired device-code response.".into());
    }
    if LOGIN_IN_PROGRESS.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return Err("A Microsoft sign-in is already in progress. Finish it or sign out before starting another.".into());
    }
    let expires_at = now().saturating_add(device.expires_in);
    let state = json!({"device_code":device.device_code,"expires_at":expires_at,"interval":device.interval.max(5)});
    if let Err(error) = save_private(&pending_path(), &serde_json::to_vec(&state).map_err(|e| e.to_string())?) {
        LOGIN_IN_PROGRESS.store(false, Ordering::Release);
        return Err(error);
    }
    if let Err(error) = write_login_state(&json!({
        "state":"pending",
        "expires_at":expires_at,
        "message":"Waiting for Microsoft approval. Ferrum is polling automatically."
    })) {
        LOGIN_IN_PROGRESS.store(false, Ordering::Release);
        let _ = fs::remove_file(pending_path());
        return Err(error);
    }

    // The RPC returns the device code immediately. Polling continues on this
    // module's long-lived Tokio runtime while the launcher remains responsive.
    let generation = LOGIN_GENERATION.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
    spawn_login_poll(generation);

    Ok(json!({
        "verification_uri":device.verification_uri,
        "verification_uri_complete":device.verification_uri_complete,
        "qr_url":device.verification_uri_complete.as_deref().unwrap_or(&device.verification_uri),
        "user_code":device.user_code,
        "expires_in":device.expires_in,
        "interval":device.interval.max(5),
        "polling":true,
        "instructions":"Scan the QR code or open the verification link and approve the request. Ferrum will complete sign-in automatically; refresh account status to see the result."
    }))
}

/// Resume a persisted device-code flow after the module process restarts.
/// The raw device code stays inside the module's private data directory.
pub async fn resume_pending_login() -> Result<Value, String> {
    if status()?.get("signed_in").and_then(Value::as_bool) == Some(true) {
        match fs::remove_file(pending_path()) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("could not clear stale pending Microsoft sign-in: {error}")),
        }
        return Ok(json!({"resumed":false,"signed_in":true}));
    }

    let path = pending_path();
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if read_login_state().and_then(|state| state.get("state").and_then(Value::as_str).map(str::to_owned))
                .as_deref() == Some("pending")
            {
                write_login_state(&json!({
                    "state":"failed",
                    "message":"The previous Microsoft sign-in request could not be resumed. Start sign-in again."
                }))?;
            }
            return Ok(json!({"resumed":false}));
        }
        Err(error) => return Err(format!("could not inspect pending Microsoft sign-in: {error}")),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() || metadata.len() > 65536 {
        return Err("pending Microsoft sign-in must be a regular file no larger than 64 KiB".into());
    }

    let bytes = fs::read(&path)
        .map_err(|error| format!("could not read pending Microsoft sign-in: {error}"))?;
    let state: Value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("pending Microsoft sign-in is invalid JSON: {error}"))?;
    let (_device_code, expires_at, _interval) = pending_login_details(&state)?;
    if expires_at <= now() {
        let _ = fs::remove_file(&path);
        write_login_state(&json!({
            "state":"failed",
            "expires_at":expires_at,
            "message":"The previous Microsoft sign-in request expired while Ferrum was closed. Start sign-in again."
        }))?;
        return Ok(json!({"resumed":false,"expired":true}));
    }

    if LOGIN_IN_PROGRESS.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return Ok(json!({"resumed":false,"already_running":true}));
    }
    let generation = LOGIN_GENERATION.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
    if let Err(error) = write_login_state(&json!({
        "state":"pending",
        "expires_at":expires_at,
        "message":"Resuming Microsoft sign-in and waiting for approval."
    })) {
        LOGIN_IN_PROGRESS.store(false, Ordering::Release);
        return Err(error);
    }
    spawn_login_poll(generation);
    Ok(json!({"resumed":true,"expires_at":expires_at}))
}

async fn xbox_to_minecraft(access: &str, expected_generation: Option<u64>) -> Result<(String, String), String> {
    let client = http_client()?;
    let xbl = client.post("https://user.auth.xboxlive.com/user/authenticate")
        .header("x-xbl-contract-version","1")
        .json(&json!({"Properties":{"AuthMethod":"RPS","SiteName":"user.auth.xboxlive.com","RpsTicket":format!("d={access}")},"RelyingParty":"http://auth.xboxlive.com","TokenType":"JWT"}))
        .send().await.map_err(|e| format!("Xbox Live authentication request failed: {e}"))?;
    let xbl_status=xbl.status(); let xbl_body:Value=xbl.json().await.unwrap_or(Value::Null);
    if !xbl_status.is_success() { return Err(format!("Xbox Live authentication failed (HTTP {}): {}",xbl_status.as_u16(),brief(&xbl_body))); }
    let xbl_token=xbl_body["Token"].as_str().ok_or("Xbox Live did not return a token")?;
    let xsts=client.post("https://xsts.auth.xboxlive.com/xsts/authorize")
        .header("x-xbl-contract-version","1")
        .json(&json!({"Properties":{"SandboxId":"RETAIL","UserTokens":[xbl_token]},"RelyingParty":"rp://api.minecraftservices.com/","TokenType":"JWT"}))
        .send().await.map_err(|e| format!("Xbox security-token request failed: {e}"))?;
    let xsts_status=xsts.status(); let xsts_body:Value=xsts.json().await.unwrap_or(Value::Null);
    if !xsts_status.is_success() {
        if let Some(code)=xsts_body["XErr"].as_u64() {
            let explanation=match code {2148916233=>"This Microsoft account has no Xbox profile.",2148916235=>"Xbox Live is not available in this region.",2148916236|2148916237=>"This account requires adult verification.",2148916238=>"This child account must be added to a Microsoft Family.",_=>"Xbox Live rejected the sign-in."};
            return Err(format!("{explanation} (XErr {code})"));
        }
        return Err(format!("Xbox security-token request failed (HTTP {}): {}",xsts_status.as_u16(),brief(&xsts_body)));
    }
    let xsts_token=xsts_body["Token"].as_str().ok_or("Xbox security service did not return a token")?;
    let uhs=xsts_body["DisplayClaims"]["xui"][0]["uhs"].as_str().ok_or("Xbox security service did not return a user hash")?;
    let mc=client.post("https://api.minecraftservices.com/authentication/login_with_xbox")
        .json(&json!({"identityToken":format!("XBL3.0 x={uhs};{xsts_token}")}))
        .send().await.map_err(|e| format!("Minecraft authentication request failed: {e}"))?;
    let mc_status=mc.status(); let mc_body:Value=mc.json().await.unwrap_or(Value::Null);
    if !mc_status.is_success() { return Err(format!("Minecraft authentication failed (HTTP {}): {}",mc_status.as_u16(),brief(&mc_body))); }
    let mc_token=mc_body["access_token"].as_str().ok_or("Minecraft Services did not return an access token")?;

    // Verify Java entitlement separately: a missing profile is not proof of missing ownership.
    let entitlements=client.get("https://api.minecraftservices.com/entitlements/mcstore")
        .bearer_auth(mc_token).send().await
        .map_err(|e|format!("Minecraft ownership verification request failed: {e}"))?;
    let entitlement_status=entitlements.status();
    let entitlement_body:Value=entitlements.json().await.unwrap_or(Value::Null);
    if entitlement_status.as_u16()==403 {
        return Err("Minecraft Services denied ownership verification. This Microsoft application may not yet be approved for Minecraft Services access.".into());
    }
    if !entitlement_status.is_success() {
        return Err(format!("Minecraft ownership verification failed (HTTP {}): {}",entitlement_status.as_u16(),brief(&entitlement_body)));
    }
    let owns_java=entitlement_body["items"].as_array().into_iter().flatten().any(|item| {
        matches!(item["name"].as_str(),Some("game_minecraft"|"product_minecraft"))
    });
    if !owns_java {
        return Err("This Microsoft account does not have a Minecraft: Java Edition entitlement. Check the account or Game Pass subscription.".into());
    }
    let profile=client.get("https://api.minecraftservices.com/minecraft/profile").bearer_auth(mc_token).send().await
        .map_err(|e| format!("Minecraft profile request failed: {e}"))?;
    let status=profile.status(); let body:Value=profile.json().await.unwrap_or(Value::Null);
    if status.as_u16()==404 { return Err("Minecraft: Java Edition is owned, but this account has not created a Java profile yet. Create the profile at minecraft.net and try again.".into()); }
    if !status.is_success() { return Err(format!("Minecraft profile request failed (HTTP {}): {}",status.as_u16(),brief(&body))); }
    let account=Account {
        username:body["name"].as_str().ok_or("Minecraft profile has no username")?.to_owned(),
        uuid:body["id"].as_str().ok_or("Minecraft profile has no UUID")?.to_owned()
    };
    if expected_generation.is_some_and(|generation|
        LOGIN_GENERATION.load(Ordering::Acquire) != generation)
    {
        return Err("Microsoft sign-in was cancelled.".into());
    }
    save_private(&account_path(),&serde_json::to_vec(&account).map_err(|e|e.to_string())?)?;
    Ok((mc_token.to_owned(),account.username))
}

fn brief(v:&Value)->String {
    for key in ["errorMessage","error_description","message","Message","error"] {
        if let Some(s)=v[key].as_str().filter(|s|!s.trim().is_empty()) { return s.lines().next().unwrap_or(s).chars().take(240).collect(); }
    }
    v.to_string().chars().take(240).collect()
}

async fn complete_login_for_generation(generation: u64) -> Result<Value,String> {
    complete_login_inner(Some(generation)).await
}

async fn complete_login_inner(expected_generation: Option<u64>) -> Result<Value,String> {
    let bytes=fs::read(pending_path()).map_err(|_|"No pending Microsoft sign-in. Start sign-in first.".to_owned())?;
    let state:Value=serde_json::from_slice(&bytes).map_err(|e|format!("pending sign-in data is invalid: {e}"))?;
    let (device, deadline, mut interval)=pending_login_details(&state)?;
    let client = http_client()?;

    // Microsoft device-code authentication is a polling protocol. Keep polling at
    // the server-provided interval until approval, denial, expiry or cancellation.
    loop {
        if expected_generation.is_some_and(|generation|
            LOGIN_GENERATION.load(Ordering::Acquire) != generation)
        {
            return Err("Microsoft sign-in was cancelled.".into());
        }
        if now() >= deadline {
            let _=fs::remove_file(pending_path());
            return Err("Microsoft sign-in code expired. Start sign-in again.".into());
        }
        tokio::time::sleep(Duration::from_secs(interval)).await;
        if now() >= deadline {
            let _=fs::remove_file(pending_path());
            return Err("Microsoft sign-in code expired. Start sign-in again.".into());
        }
        let response=client.post(TOKEN_URL)
            .form(&[("grant_type","urn:ietf:params:oauth:grant-type:device_code"),("client_id",CLIENT_ID),("device_code",device.as_str())])
            .send().await.map_err(|e|format!("Microsoft token request failed: {e}"))?;
        let http_status=response.status();
        let body:TokenResponse=response.json().await.map_err(|e|format!("invalid Microsoft token response (HTTP {}): {e}",http_status.as_u16()))?;

        match body.error.as_deref() {
            Some("authorization_pending") => continue,
            Some("slow_down") => {
                interval=interval.saturating_add(5).min(300);
                continue;
            }
            Some("authorization_declined") => {
                let _=fs::remove_file(pending_path());
                return Err("Microsoft sign-in was declined. Start again if you want to authorize Ferrum.".into());
            }
            Some("expired_token") => {
                let _=fs::remove_file(pending_path());
                return Err("Microsoft sign-in code expired. Start sign-in again.".into());
            }
            Some("bad_verification_code") => {
                let _=fs::remove_file(pending_path());
                return Err("Microsoft rejected the device code. Start sign-in again.".into());
            }
            Some(error) => {
                let _=fs::remove_file(pending_path());
                return Err(format!("Microsoft sign-in failed ({error}): {}",body.error_description.unwrap_or_default()));
            }
            None => {
                if !http_status.is_success() {
                    return Err(format!("Microsoft token request failed (HTTP {}).",http_status.as_u16()));
                }
                let access=body.access_token.ok_or("Microsoft did not return an access token")?;
                let refresh=body.refresh_token.ok_or("Microsoft did not return a refresh token")?;
                let (mc_token,username)=xbox_to_minecraft(&access, expected_generation).await?;
                if expected_generation.is_some_and(|generation|
                    LOGIN_GENERATION.load(Ordering::Acquire) != generation)
                {
                    let _ = fs::remove_file(account_path());
                    return Err("Microsoft sign-in was cancelled.".into());
                }
                credential()?.set_password(&refresh).map_err(|e|format!("could not save Microsoft refresh token to the operating-system credential store: {e}"))?;
                if expected_generation.is_some_and(|generation|
                    LOGIN_GENERATION.load(Ordering::Acquire) != generation)
                {
                    let _ = credential()?.delete_credential();
                    let _ = fs::remove_file(account_path());
                    return Err("Microsoft sign-in was cancelled.".into());
                }
                let _=fs::remove_file(pending_path());
                let profile=status()?;
                return Ok(json!({"signed_in":true,"username":username,"profile":profile,"minecraft_token_valid":!mc_token.is_empty()}));
            }
        }
    }
}

pub async fn session_token() -> Result<String,String> {
    let account=status()?;
    if account["signed_in"]!=true { return Err("Sign in with Microsoft before using Minecraft Services.".into()); }
    let refresh=credential()?.get_password().map_err(|e|format!("Microsoft refresh token is unavailable in the operating-system credential store: {e}"))?;
    let client = http_client()?;
    let response=client.post(TOKEN_URL).form(&[("grant_type","refresh_token"),("client_id",CLIENT_ID),("refresh_token",refresh.as_str()),("scope",SCOPE)]).send().await
        .map_err(|e|format!("Microsoft session refresh failed: {e}"))?;
    let body:TokenResponse=response.json().await.map_err(|e|format!("invalid Microsoft refresh response: {e}"))?;
    if let Some(error)=body.error { return Err(format!("Microsoft session expired ({error}); sign in again.")); }
    if let Some(rotated)=body.refresh_token { credential()?.set_password(&rotated).map_err(|e|format!("could not update Microsoft refresh token: {e}"))?; }
    let access=body.access_token.ok_or("Microsoft did not return an access token")?;
    let (token,_)=xbox_to_minecraft(&access, None).await?;
    Ok(token)
}

pub fn logout()->Result<Value,String> {
    // Invalidate a background poller before touching the credential store.
    // This closes the race where a nearly completed login could save a
    // refresh token after sign-out had already deleted the previous token.
    LOGIN_GENERATION.fetch_add(1, Ordering::AcqRel);
    LOGIN_IN_PROGRESS.store(false, Ordering::Release);
    match credential()?.delete_credential() {
        Ok(())|Err(keyring::Error::NoEntry)=>{},
        Err(e)=>return Err(format!("could not remove Microsoft refresh token: {e}")),
    }
    match fs::remove_file(account_path()) { Ok(())=>{},Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{},Err(e)=>return Err(e.to_string()) }
    let _=fs::remove_file(pending_path());
    let _=fs::remove_file(login_state_path());
    Ok(json!({"signed_out":true}))
}

/// Store the CurseForge API key in the operating-system credential manager.
pub fn set_curseforge_api_key(value: &str) -> Result<Value, String> {
    let value = value.trim();
    if value.is_empty() || value.len() > 4096 { return Err("Enter a valid CurseForge API key.".into()); }
    Entry::new(SERVICE, CURSEFORGE_KEY).map_err(|e| format!("could not open operating-system credential store: {e}"))?
        .set_password(value).map_err(|e| format!("could not save CurseForge API key securely: {e}"))?;
    Ok(json!({"saved":true,"message":"CurseForge API key saved securely by the Minecraft module."}))
}

pub fn curseforge_api_key() -> Result<String, String> {
    Entry::new(SERVICE, CURSEFORGE_KEY).map_err(|e| format!("could not open operating-system credential store: {e}"))?
        .get_password().map_err(|e| format!("CurseForge API key is not configured in Minecraft Settings: {e}"))
}

pub fn delete_curseforge_api_key() -> Result<Value, String> {
    let entry = Entry::new(SERVICE, CURSEFORGE_KEY).map_err(|e| format!("could not open operating-system credential store: {e}"))?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(json!({"removed":true})),
        Err(e) => Err(format!("could not remove CurseForge API key: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_outcome_persists_only_public_account_state() {
        let successful = login_outcome_state(Ok(json!({
            "username":"FerrumPlayer",
            "access_token":"short-lived-secret",
            "refresh_token":"long-lived-secret"
        })));
        assert_eq!(successful["state"], "complete");
        assert_eq!(successful["username"], "FerrumPlayer");
        assert!(successful.get("access_token").is_none());
        assert!(successful.get("refresh_token").is_none());

        let failed = login_outcome_state(Err("approval declined".into()));
        assert_eq!(failed["state"], "failed");
        assert_eq!(failed["message"], "approval declined");
    }

    #[test]
    fn pending_device_code_state_validates_and_bounds_poll_interval() {
        let (code, expires_at, interval) = pending_login_details(&json!({
            "device_code":"opaque-device-code",
            "expires_at":123456u64,
            "interval":1u64
        })).unwrap();
        assert_eq!(code, "opaque-device-code");
        assert_eq!(expires_at, 123456);
        assert_eq!(interval, 5);

        let (_, _, capped) = pending_login_details(&json!({
            "device_code":"opaque-device-code",
            "expires_at":123456u64,
            "interval":900u64
        })).unwrap();
        assert_eq!(capped, 300);
        assert!(pending_login_details(&json!({"device_code":"","expires_at":1})).is_err());
        assert!(pending_login_details(&json!({"device_code":"bad\ncode","expires_at":1})).is_err());
        assert!(pending_login_details(&json!({"device_code":"code","expires_at":0})).is_err());
    }

    #[test]
    fn login_generation_changes_when_a_pending_session_is_cancelled() {
        let generation = LOGIN_GENERATION.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        assert_eq!(LOGIN_GENERATION.load(Ordering::Acquire), generation);
        LOGIN_GENERATION.fetch_add(1, Ordering::AcqRel);
        assert_ne!(LOGIN_GENERATION.load(Ordering::Acquire), generation);
    }
}

/// Return a short-lived Minecraft launch session without exposing the refresh token to the host.
pub async fn launch_session() -> Result<Value, String> {
    let token = session_token().await?;
    let account = status()?;
    if account["signed_in"] != true { return Err("Sign in with Microsoft in Minecraft Settings before launching.".into()); }
    Ok(json!({"access_token":token,"username":account["username"],"uuid":account["uuid"]}))
}
