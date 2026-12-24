//! Microsoft device-code authentication and Minecraft Services session management.
use keyring::Entry;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{fs, path::{Path, PathBuf}, time::{Duration, SystemTime, UNIX_EPOCH}};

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
    if !account_path().is_file() { return Ok(json!({"signed_in":false})); }
    let bytes = fs::read(account_path()).map_err(|e| format!("could not read account profile: {e}"))?;
    let account: Account = serde_json::from_slice(&bytes).map_err(|e| format!("account profile is invalid: {e}"))?;
    match credential()?.get_password() {
        Ok(_) => Ok(json!({"signed_in":true,"username":account.username,"uuid":account.uuid})),
        Err(keyring::Error::NoEntry) => Ok(json!({"signed_in":false,"message":"Microsoft refresh token is missing; sign in again."})),
        Err(error) => Err(format!("could not check Microsoft credentials in the operating-system credential store: {error}")),
    }
}

pub async fn begin_login() -> Result<Value, String> {
    if CLIENT_ID.trim().is_empty() {
        return Err("Microsoft sign-in is not configured in this build. Set FERRUM_MSA_CLIENT_ID to an approved Microsoft application ID and rebuild the Minecraft module.".into());
    }
    let client = reqwest::Client::builder().https_only(true).user_agent("Ferrum-Minecraft-Module/0.1.5").build().map_err(|e| e.to_string())?;
    let response = client.post(DEVICE_URL).form(&[("client_id", CLIENT_ID), ("scope", SCOPE)]).send().await
        .map_err(|e| format!("could not start Microsoft sign-in: {e}"))?.error_for_status()
        .map_err(|e| format!("Microsoft rejected sign-in: {e}"))?;
    let device: DeviceCode = response.json().await.map_err(|e| format!("invalid Microsoft device-code response: {e}"))?;
    let state = json!({"device_code":device.device_code,"expires_at":now()+device.expires_in,"interval":device.interval.max(5)});
    save_private(&pending_path(), &serde_json::to_vec(&state).map_err(|e| e.to_string())?)?;
    Ok(json!({"verification_uri":device.verification_uri,"verification_uri_complete":device.verification_uri_complete,"qr_url":device.verification_uri_complete.as_deref().unwrap_or(&device.verification_uri),"user_code":device.user_code,"expires_in":device.expires_in,"interval":device.interval.max(5),"instructions":"Scan the QR code or open the verification link, enter the code if requested, and leave Ferrum open. Sign-in will finish automatically after Microsoft approves it."}))
}

async fn xbox_to_minecraft(access: &str) -> Result<(String, String), String> {
    let client = reqwest::Client::builder().https_only(true).user_agent("Ferrum-Minecraft-Module/0.1.5").build().map_err(|e| e.to_string())?;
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
    save_private(&account_path(),&serde_json::to_vec(&account).map_err(|e|e.to_string())?)?;
    Ok((mc_token.to_owned(),account.username))
}

fn brief(v:&Value)->String {
    for key in ["errorMessage","error_description","message","Message","error"] {
        if let Some(s)=v[key].as_str().filter(|s|!s.trim().is_empty()) { return s.lines().next().unwrap_or(s).chars().take(240).collect(); }
    }
    v.to_string().chars().take(240).collect()
}

pub async fn complete_login() -> Result<Value,String> {
    let bytes=fs::read(pending_path()).map_err(|_|"No pending Microsoft sign-in. Start sign-in first.".to_owned())?;
    let state:Value=serde_json::from_slice(&bytes).map_err(|e|format!("pending sign-in data is invalid: {e}"))?;
    let device=state["device_code"].as_str().ok_or("pending sign-in has no device code")?.to_owned();
    let deadline=state["expires_at"].as_u64().ok_or("pending sign-in has no expiry")?;
    let mut interval=state["interval"].as_u64().unwrap_or(5).max(5);
    let client=reqwest::Client::builder().https_only(true).user_agent("Ferrum-Minecraft-Module/0.1.32").build().map_err(|e|e.to_string())?;

    // Microsoft device-code authentication is a polling protocol. Keep polling at
    // the server-provided interval until approval, denial, or code expiry.
    loop {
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
                interval=interval.saturating_add(5);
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
                let (mc_token,username)=xbox_to_minecraft(&access).await?;
                credential()?.set_password(&refresh).map_err(|e|format!("could not save Microsoft refresh token to the operating-system credential store: {e}"))?;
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
    let client=reqwest::Client::builder().https_only(true).user_agent("Ferrum-Minecraft-Module/0.1.5").build().map_err(|e|e.to_string())?;
    let response=client.post(TOKEN_URL).form(&[("grant_type","refresh_token"),("client_id",CLIENT_ID),("refresh_token",refresh.as_str()),("scope",SCOPE)]).send().await
        .map_err(|e|format!("Microsoft session refresh failed: {e}"))?;
    let body:TokenResponse=response.json().await.map_err(|e|format!("invalid Microsoft refresh response: {e}"))?;
    if let Some(error)=body.error { return Err(format!("Microsoft session expired ({error}); sign in again.")); }
    if let Some(rotated)=body.refresh_token { credential()?.set_password(&rotated).map_err(|e|format!("could not update Microsoft refresh token: {e}"))?; }
    let access=body.access_token.ok_or("Microsoft did not return an access token")?;
    let (token,_)=xbox_to_minecraft(&access).await?;
    Ok(token)
}

pub fn logout()->Result<Value,String> {
    match credential()?.delete_credential() {
        Ok(())|Err(keyring::Error::NoEntry)=>{},
        Err(e)=>return Err(format!("could not remove Microsoft refresh token: {e}")),
    }
    match fs::remove_file(account_path()) { Ok(())=>{},Err(e) if e.kind()==std::io::ErrorKind::NotFound=>{},Err(e)=>return Err(e.to_string()) }
    let _=fs::remove_file(pending_path());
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

/// Return a short-lived Minecraft launch session without exposing the refresh token to the host.
pub async fn launch_session() -> Result<Value, String> {
    let token = session_token().await?;
    let account = status()?;
    if account["signed_in"] != true { return Err("Sign in with Microsoft in Minecraft Settings before launching.".into()); }
    Ok(json!({"access_token":token,"username":account["username"],"uuid":account["uuid"]}))
}


// The Minecraft module exposes a single account flow backed by Theseus. This is
// the same credential database used when Theseus launches installed modpacks.
fn theseus_pending_path() -> PathBuf {
    root().join(".theseus-microsoft-login.json")
}

fn trusted_microsoft_url(value: &str) -> bool {
    reqwest::Url::parse(value)
        .ok()
        .filter(|url| url.scheme() == "https")
        .and_then(|url| url.host_str().map(str::to_owned))
        .is_some_and(|host| {
            ["microsoft.com", "microsoftonline.com", "live.com"]
                .iter()
                .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
        })
}

fn clear_legacy_microsoft_auth() {
    // The former module-owned OAuth store is no longer authoritative. Remove
    // its stale Microsoft-only entries while preserving the separate CurseForge
    // API key stored under the same operating-system keyring service.
    if let Ok(entry) = credential() {
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => {}
            Err(_error) => {}
        }
    }
    for path in [account_path(), pending_path()] {
        if let Err(error) = fs::remove_file(&path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                let _ = error;
            }
        }
    }
}

fn active_theseus_user(snapshot: &Value) -> Option<(String, String)> {
    snapshot.get("users")?.as_array()?.iter()
        .find(|user| user.get("active").and_then(Value::as_bool) == Some(true))
        .and_then(|user| Some((
            user.get("name")?.as_str()?.to_owned(),
            user.get("uuid")?.as_str()?.to_owned(),
        )))
}

pub async fn theseus_status(host_root: &Path) -> Result<Value, String> {
    clear_legacy_microsoft_auth();
    let snapshot = crate::theseus_bridge::request(host_root, "auth.users", json!({})).await?;
    let users = snapshot.get("users").and_then(Value::as_array)
        .ok_or("Theseus returned an invalid Minecraft account list")?;
    if let Some((username, uuid)) = active_theseus_user(&snapshot) {
        Ok(json!({
            "signed_in": true,
            "username": username,
            "uuid": uuid,
            "account_count": users.len()
        }))
    } else {
        Ok(json!({"signed_in": false, "account_count": users.len()}))
    }
}

/// Start a sign-in the user approves on any device by scanning the QR code.
pub async fn theseus_begin_login(host_root: &Path) -> Result<Value, String> {
    let current = theseus_status(host_root).await?;
    if current.get("signed_in").and_then(Value::as_bool) == Some(true) {
        return Err("A Minecraft account is already connected. Sign out first to switch accounts.".into());
    }

    let device = crate::theseus_bridge::request(host_root, "auth.device_begin", json!({})).await?;
    let (state, shown) = device_login_session(&device, now())?;
    // The device code is a secret: it stays in a private file, never in the UI.
    let encoded = serde_json::to_vec(&state).map_err(|error| error.to_string())?;
    save_private(&theseus_pending_path(), &encoded)?;
    Ok(shown)
}

/// Split Microsoft's response into private polling state and what the UI shows.
fn device_login_session(device: &Value, started: u64) -> Result<(Value, Value), String> {
    let text = |key: &str| device.get(key).and_then(Value::as_str).filter(|value| !value.is_empty())
        .ok_or_else(|| format!("Microsoft did not return {key}"));
    let device_code = text("device_code")?;
    let user_code = text("user_code")?;
    let page = text("verification_uri")?;
    if !trusted_microsoft_url(page) {
        return Err("Microsoft returned an unexpected sign-in address; refusing to display it.".into());
    }
    let mut link = reqwest::Url::parse(page).map_err(|error| error.to_string())?;
    link.query_pairs_mut().append_pair("otc", user_code);
    let expires_in = device.get("expires_in").and_then(Value::as_u64).unwrap_or(900).min(1800);
    let interval = device.get("interval").and_then(Value::as_u64).unwrap_or(5).clamp(1, 30);
    Ok((
        json!({"device_code": device_code, "expires_at": started.saturating_add(expires_in), "interval": interval}),
        json!({
            "qr_url": link.as_str(),
            "verification_uri": page,
            "user_code": user_code,
            "expires_in": expires_in,
            "message": "Scan the QR code with your phone and approve the sign-in. Ferrum signs in by itself; leave it open."
        }),
    ))
}

/// Poll until the user approves, declines or the code expires.
pub async fn theseus_complete_login(host_root: &Path) -> Result<Value, String> {
    let path = theseus_pending_path();
    let read = || -> Option<Value> {
        let metadata = fs::symlink_metadata(&path).ok()?;
        if !metadata.is_file() || metadata.len() > 65536 { return None; }
        serde_json::from_slice(&fs::read(&path).ok()?).ok()
    };
    let state = read().ok_or("No Microsoft sign-in is pending. Start sign-in again.")?;
    let code = state["device_code"].as_str().ok_or("Pending sign-in has no code. Start again.")?.to_owned();
    let deadline = state["expires_at"].as_u64().unwrap_or(0);
    let mut interval = state["interval"].as_u64().unwrap_or(5);

    while now() < deadline {
        tokio::time::sleep(Duration::from_secs(interval)).await;
        // Sign out or a newer attempt replaces the file; stop polling the old code.
        if read().is_none_or(|current| current["device_code"] != code.as_str()) {
            return Err("This sign-in attempt was cancelled.".into());
        }
        let result = crate::theseus_bridge::request(host_root, "auth.device_poll", json!({"device_code": code})).await?;
        if result["signed_in"] == true {
            let _ = fs::remove_file(&path);
            return Ok(json!({
                "signed_in": true,
                "username": result["name"],
                "uuid": result["uuid"],
                "message": format!("Signed in as {}.", result["name"].as_str().unwrap_or("your Minecraft account"))
            }));
        }
        match result["error"].as_str() {
            Some("authorization_pending") => {}
            Some("slow_down") => interval += 5,
            other => {
                let _ = fs::remove_file(&path);
                return Err(format!("Microsoft sign-in did not finish ({}). Start again.", other.unwrap_or("unknown error")));
            }
        }
    }
    let _ = fs::remove_file(&path);
    Err("The sign-in code expired. Start again.".into())
}

pub async fn theseus_logout(host_root: &Path) -> Result<Value, String> {
    let snapshot = crate::theseus_bridge::request(host_root, "auth.users", json!({})).await?;
    // This module intentionally exposes one Microsoft account, not an account
    // switcher. Remove any accounts left by the former duplicate login screens
    // so signing out cannot silently activate a second stored account.
    if let Some(users) = snapshot.get("users").and_then(Value::as_array) {
        for user in users {
            if let Some(uuid) = user.get("uuid").and_then(Value::as_str) {
                crate::theseus_bridge::request(host_root, "auth.remove_user", json!({"uuid": uuid})).await?;
            }
        }
    }
    let _ = fs::remove_file(theseus_pending_path());
    let mut status = theseus_status(host_root).await?;
    if let Some(object) = status.as_object_mut() {
        object.insert("signed_out".into(), json!(true));
    }
    Ok(status)
}

pub async fn require_theseus_signed_in(host_root: &Path) -> Result<(), String> {
    let status = theseus_status(host_root).await?;
    if status.get("signed_in").and_then(Value::as_bool) == Some(true) {
        Ok(())
    } else {
        Err("Sign in with Microsoft in Minecraft > Account & Skins before opening a modpack.".into())
    }
}

pub async fn theseus_launch_session(host_root: &Path) -> Result<Value, String> {
    let session = crate::theseus_bridge::request(host_root, "auth.launch_session", json!({})).await?;
    let username = session.get("username").and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or("Theseus returned a launch session without a Minecraft username")?;
    let uuid = session.get("uuid").and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or("Theseus returned a launch session without a Minecraft UUID")?;
    let access_token = session.get("access_token").and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or("Theseus returned a launch session without a Minecraft access token")?;
    Ok(json!({
        "signed_in": true,
        "username": username,
        "uuid": uuid,
        "access_token": access_token
    }))
}


#[cfg(test)]
mod theseus_account_tests {
    use super::*;

    #[test]
    fn microsoft_auth_urls_must_be_https_and_owned_by_microsoft() {
        assert!(trusted_microsoft_url("https://login.live.com/oauth20_authorize.srf"));
        assert!(trusted_microsoft_url("https://login.microsoftonline.com/consumers/oauth2/v2.0/authorize"));
        assert!(!trusted_microsoft_url("http://login.live.com/authorize"));
        assert!(!trusted_microsoft_url("https://example.com/authorize"));
    }

    #[test]
    fn device_login_shows_a_prefilled_link_and_hides_the_device_code() {
        let device = json!({"device_code":"secret","user_code":"ABCD1234",
            "verification_uri":"https://www.microsoft.com/link","expires_in":900,"interval":5});
        let (state, shown) = device_login_session(&device, 100).unwrap();
        assert_eq!(shown["qr_url"], "https://www.microsoft.com/link?otc=ABCD1234");
        assert!(!shown.to_string().contains("secret"));
        assert_eq!(state["expires_at"], 1000);
        let bad = json!({"device_code":"s","user_code":"u","verification_uri":"https://example.com/link"});
        assert!(device_login_session(&bad, 0).is_err());
    }
}
