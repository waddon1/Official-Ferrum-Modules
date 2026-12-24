"""Add Microsoft device-code (scan and approve) sign-in to the pinned Theseus source.

It uses the same client and scope as Theseus' browser sign-in, so the saved
refresh token keeps working with Theseus' own refresh and launch code.
"""
from pathlib import Path
import sys

state_path, api_path = Path(sys.argv[1]), Path(sys.argv[2])
state = state_path.read_text()

start = "    let oauth_token = oauth_token(code, &flow.verifier).await?;\n"
end = "\n#[derive(Deserialize, Debug)]\npub struct Credentials {"
if state.count(start) != 1 or state.count(end) != 1:
    raise SystemExit("Could not uniquely locate the Theseus login_finish body")
head, rest = state.split(start)
body, tail = rest.split(end)
body = body.replace("Some(&flow.session_id),", "session_id,", 1)

state = head + start + """    complete_login(oauth_token, Some(&flow.session_id), pair, exec).await
}

async fn complete_login(
    oauth_token: RequestWithDate<OAuthToken>,
    session_id: Option<&str>,
    pair: DeviceTokenPair,
    exec: impl sqlx::Executor<'_, Database = sqlx::Sqlite> + Copy,
) -> crate::Result<Credentials> {
""" + body + """
/// Ask Microsoft for a code the user approves on any device.
pub async fn device_login_begin() -> crate::Result<serde_json::Value> {
    let response = INSECURE_REQWEST_CLIENT
        .post("https://login.live.com/oauth20_connect.srf")
        .header("Accept", "application/json")
        .form(&[
            ("client_id", MICROSOFT_CLIENT_ID),
            ("scope", REQUESTED_SCOPE),
            ("response_type", "device_code"),
        ])
        .send()
        .await?
        .error_for_status()?;
    Ok(response.json().await?)
}

/// Check once whether the code was approved. `Err` carries Microsoft's
/// `authorization_pending` or `slow_down` while the user has not finished.
pub async fn device_login_poll(
    device_code: &str,
    exec: impl sqlx::Executor<'_, Database = sqlx::Sqlite> + Copy,
) -> crate::Result<Result<Credentials, String>> {
    let response = INSECURE_REQWEST_CLIENT
        .post("https://login.live.com/oauth20_token.srf")
        .header("Accept", "application/json")
        .form(&[
            ("client_id", MICROSOFT_CLIENT_ID),
            ("device_code", device_code),
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
        ])
        .send()
        .await?;
    let date = get_date_header(response.headers());
    let body: serde_json::Value = response.json().await?;
    if let Some(error) = body.get("error").and_then(serde_json::Value::as_str) {
        return Ok(Err(error.to_owned()));
    }
    // Never echo the body: a successful one contains tokens.
    let value: OAuthToken = serde_json::from_value(body).map_err(|_| {
        ErrorKind::LauncherError(
            "Microsoft returned an unexpected sign-in response".to_string(),
        )
    })?;
    let (pair, _) =
        DeviceTokenPair::refresh_and_get_device_token(Utc::now(), exec).await?;
    complete_login(RequestWithDate { date, value }, None, pair, exec)
        .await
        .map(Ok)
}
""" + end + tail
state_path.write_text(state)

api = api_path.read_text()
needle = "#[tracing::instrument]\npub async fn get_default_user()"
if api.count(needle) != 1:
    raise SystemExit("Could not uniquely locate the Theseus Minecraft auth API")
api = api.replace(needle, """pub async fn device_login_begin() -> crate::Result<serde_json::Value> {
    crate::state::device_login_begin().await
}

pub async fn device_login_poll(
    device_code: &str,
) -> crate::Result<Result<Credentials, String>> {
    let state = State::get().await?;
    crate::state::device_login_poll(device_code, &state.pool).await
}

""" + needle)
api_path.write_text(api)
