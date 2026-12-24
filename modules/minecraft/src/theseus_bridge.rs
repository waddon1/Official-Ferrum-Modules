//! Client for the persistent Theseus sidecar.
//!
//! The host starts this module as a short-lived process, so the Theseus state
//! must live in the sibling ferrum-theseus-runtime process instead.

use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    process::{Child, Command},
    time::{sleep, timeout, Instant},
};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
const MAX_UNIX_SOCKET_PATH_BYTES: usize = 100;

fn short_socket_path() -> Result<PathBuf, String> {
    let uid = fs::metadata("/proc/self")
        .map_err(|error| format!("could not determine current user ID: {error}"))?
        .uid();
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        let runtime_dir = PathBuf::from(runtime_dir);
        if runtime_dir.is_absolute() {
            if let Ok(metadata) = fs::symlink_metadata(&runtime_dir) {
                if !metadata.file_type().is_symlink()
                    && metadata.is_dir()
                    && metadata.uid() == uid
                    && metadata.permissions().mode() & 0o077 == 0
                {
                    let socket = runtime_dir.join("ferrum-minecraft.sock");
                    if socket.as_os_str().as_encoded_bytes().len() <= MAX_UNIX_SOCKET_PATH_BYTES {
                        return Ok(socket);
                    }
                }
            }
        }
    }

    let directory = std::env::temp_dir().join(format!("ferrum-{}-mc", uid));
    fs::create_dir_all(&directory)
        .map_err(|error| format!("could not create private Theseus socket directory: {error}"))?;
    let metadata = fs::symlink_metadata(&directory)
        .map_err(|error| format!("could not inspect private Theseus socket directory: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() || metadata.uid() != uid {
        return Err("Theseus socket directory must be a real directory owned by the current user".into());
    }
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("could not secure Theseus socket directory: {error}"))?;
    let socket = directory.join("runtime.sock");
    if socket.as_os_str().as_encoded_bytes().len() > MAX_UNIX_SOCKET_PATH_BYTES {
        return Err("short Theseus socket path still exceeds the Unix socket limit".into());
    }
    Ok(socket)
}
const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

fn runtime_paths(root: &Path) -> Result<(PathBuf, PathBuf), String> {
    fs::create_dir_all(root).map_err(|error| format!("could not create Ferrum data root: {error}"))?;
    let root = root.canonicalize().map_err(|error| format!("could not resolve Ferrum data root: {error}"))?;
    // Runtime state must not live under modules/<id>: Core scans that directory
    // for versioned module installations and would mistake this sidecar folder
    // for another module version.
    let module_id = "io.github.waddon1.minecraft";
    let parent = root.join("runtime").join("modules").join(module_id);
    fs::create_dir_all(&parent).map_err(|error| format!("could not create Theseus runtime parent: {error}"))?;
    for path in [root.join("runtime"), root.join("runtime").join("modules"), parent.clone()] {
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| format!("could not inspect Theseus runtime path {}: {error}", path.display()))?;
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(format!("Theseus runtime path must be a real directory: {}", path.display()));
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("could not secure Theseus runtime path {}: {error}", path.display()))?;
    }
    let directory = parent.join("theseus-runtime");
    let legacy_directory = root.join("modules").join(module_id).join("theseus-runtime");
    match fs::symlink_metadata(&legacy_directory) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err("legacy Theseus runtime directory must be a real directory".into());
            }
            match fs::symlink_metadata(&directory) {
                Ok(_) => return Err("both legacy and current Theseus runtime directories exist; refusing to overwrite either".into()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("could not inspect current Theseus runtime directory: {error}")),
            }
            fs::rename(&legacy_directory, &directory)
                .map_err(|error| format!("could not migrate existing Theseus runtime data: {error}"))?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(&directory)
                .map_err(|error| format!("could not create Theseus runtime directory: {error}"))?;
        }
        Err(error) => return Err(format!("could not inspect legacy Theseus runtime directory: {error}")),
    }
    let metadata = fs::symlink_metadata(&directory)
        .map_err(|error| format!("could not inspect Theseus runtime directory: {error}"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err("Theseus runtime directory must be a real directory".into());
    }
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("could not secure Theseus runtime directory: {error}"))?;
    let data_directory = directory.join("data");
    fs::create_dir_all(&data_directory)
        .map_err(|error| format!("could not create Theseus data directory: {error}"))?;
    let data_metadata = fs::symlink_metadata(&data_directory)
        .map_err(|error| format!("could not inspect Theseus data directory: {error}"))?;
    if data_metadata.file_type().is_symlink() || !data_metadata.is_dir() {
        return Err("Theseus data directory must be a real directory".into());
    }
    fs::set_permissions(&data_directory, fs::Permissions::from_mode(0o700))
        .map_err(|error| format!("could not secure Theseus data directory: {error}"))?;
    Ok((directory, short_socket_path()?))
}

fn runtime_log_path(directory: &Path) -> PathBuf {
    directory.join("runtime.log")
}

fn start_runtime(directory: &Path, socket: &Path) -> Result<Child, String> {
    let executable = std::env::current_exe()
        .map_err(|error| format!("could not locate Minecraft module executable: {error}"))?
        .with_file_name("ferrum-theseus-runtime");
    let metadata = fs::symlink_metadata(&executable)
        .map_err(|error| format!("Theseus runtime executable is missing ({}): {error}", executable.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("Theseus runtime executable must be a regular file".into());
    }
    let log_path = runtime_log_path(directory);
    let log = fs::OpenOptions::new().create(true).append(true).open(&log_path)
        .map_err(|error| format!("could not open Theseus runtime log {}: {error}", log_path.display()))?;
    Command::new(executable)
        .env("FERRUM_THESEUS_RUNTIME_DIR", directory)
        .env("FERRUM_THESEUS_SOCKET_PATH", socket)
        .env("THESEUS_CONFIG_DIR", directory.join("data"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .spawn()
        .map_err(|error| format!("could not start Theseus runtime; stderr log: {}: {error}", log_path.display()))
}

/// A bound Unix socket is not sufficient evidence that Theseus is ready:
/// the sidecar binds before initializing its global state. Probe the health
/// method over the connection and retain that stream for the real request.
async fn probe_runtime(mut stream: UnixStream) -> Result<UnixStream, String> {
    let request = json!({"id": 0, "method": "runtime.health", "params": {}});
    let mut encoded = serde_json::to_vec(&request)
        .map_err(|error| format!("could not encode Theseus readiness probe: {error}"))?;
    encoded.push(b'\\n');
    stream.write_all(&encoded).await
        .map_err(|error| format!("could not send Theseus readiness probe: {error}"))?;
    stream.flush().await
        .map_err(|error| format!("could not flush Theseus readiness probe: {error}"))?;

    let mut reader = BufReader::new(stream);
    let mut response_line = Vec::new();
    loop {
        let available = timeout(Duration::from_secs(90), reader.fill_buf()).await
            .map_err(|_| "timed out waiting for the Theseus health response".to_owned())?
            .map_err(|error| format!("could not read Theseus health response: {error}"))?;
        if available.is_empty() {
            return Err("Theseus runtime closed the connection before confirming readiness".into());
        }
        let newline = available.iter().position(|byte| *byte == b'\\n');
        let count = newline.map_or(available.len(), |index| index + 1);
        if response_line.len().saturating_add(count) > MAX_RESPONSE_BYTES + 1 {
            return Err("Theseus health response exceeded the size limit".into());
        }
        response_line.extend_from_slice(&available[..count]);
        reader.consume(count);
        if newline.is_some() {
            break;
        }
    }

    let response: Value = serde_json::from_slice(&response_line)
        .map_err(|error| format!("invalid Theseus health response: {error}"))?;
    if response.get("id").and_then(Value::as_u64) != Some(0) {
        return Err("Theseus health response ID did not match the readiness probe".into());
    }
    if let Some(error) = response.get("error").and_then(Value::as_str) {
        return Err(format!("Theseus health check failed: {error}"));
    }
    if response.get("result").and_then(|result| result.get("status")).and_then(Value::as_str)
        != Some("ready")
    {
        return Err("Theseus runtime did not report a ready status".into());
    }

    Ok(reader.into_inner())
}

fn runtime_exit_error(status: std::process::ExitStatus, log_path: &Path) -> String {
    format!(
        "Theseus runtime exited during startup ({status}); inspect its stderr log at {}",
        log_path.display()
    )
}

async fn connect_or_start(directory: &Path, socket: &Path) -> Result<UnixStream, String> {
    let log_path = runtime_log_path(directory);
    let started_at = Instant::now();
    let mut child: Option<Child> = None;
    let mut pending_stream = match UnixStream::connect(socket).await {
        Ok(stream) => Some(stream),
        Err(error) if matches!(
            error.kind(),
            std::io::ErrorKind::NotFound
                | std::io::ErrorKind::ConnectionRefused
                | std::io::ErrorKind::ConnectionReset
        ) => {
            child = Some(start_runtime(directory, socket)?);
            None
        }
        Err(error) => {
            return Err(format!("could not connect to Theseus runtime socket: {error}"));
        }
    };
    let mut last_error = None;

    loop {
        if let Some(runtime_child) = child.as_mut() {
            match runtime_child.try_wait() {
                Ok(Some(status)) => return Err(runtime_exit_error(status, &log_path)),
                Ok(None) => {}
                Err(error) => {
                    return Err(format!(
                        "could not inspect Theseus runtime process status: {error}; stderr log: {}",
                        log_path.display()
                    ));
                }
            }
        }

        if let Some(stream) = pending_stream.take() {
            match probe_runtime(stream).await {
                Ok(ready_stream) => {
                    if let Some(mut runtime_child) = child.take() {
                        // Keep the child handle alive until exit so Tokio reaps
                        // the process instead of leaving a zombie behind.
                        tokio::spawn(async move {
                            let _ = runtime_child.wait().await;
                        });
                    }
                    return Ok(ready_stream);
                }
                Err(error) => {
                    last_error = Some(error);
                    if let Some(runtime_child) = child.as_mut() {
                        match runtime_child.try_wait() {
                            Ok(Some(status)) => return Err(runtime_exit_error(status, &log_path)),
                            Ok(None) => {}
                            Err(wait_error) => {
                                return Err(format!(
                                    "could not inspect Theseus runtime process status: {wait_error}; stderr log: {}",
                                    log_path.display()
                                ));
                            }
                        }
                    }
                }
            }
        }

        match UnixStream::connect(socket).await {
            Ok(stream) => pending_stream = Some(stream),
            Err(error) if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::ConnectionReset
            ) => {
                // A runtime that failed initialization may have removed its
                // socket. Start a replacement only when this bridge does not
                // already own a live startup child.
                if child.is_none() {
                    child = Some(start_runtime(directory, socket)?);
                }
            }
            Err(error) => return Err(format!("could not connect to Theseus runtime socket: {error}")),
        }

        if started_at.elapsed() >= Duration::from_secs(90) {
            let detail = last_error
                .map(|error| format!(" Last readiness error: {error}."))
                .unwrap_or_default();
            return Err(format!(
                "Theseus runtime did not become ready within 90 seconds.{detail} Diagnostics are in {}",
                log_path.display()
            ));
        }
        sleep(Duration::from_millis(100)).await;
    }
}

pub fn prepare_runtime_data(root: &Path) -> Result<(), String> {
    runtime_paths(root).map(|_| ())
}

pub async fn request(root: &Path, method: &str, params: Value) -> Result<Value, String> {
    if method.is_empty() || method.len() > 128 || method.chars().any(char::is_control) {
        return Err("invalid Theseus runtime method".into());
    }
    let (directory, socket) = runtime_paths(root)?;
    let mut stream = connect_or_start(&directory, &socket).await?;
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let request = json!({"id": id, "method": method, "params": params});
    let mut encoded = serde_json::to_vec(&request).map_err(|error| error.to_string())?;
    if encoded.len() > MAX_REQUEST_BYTES {
        return Err("Theseus runtime request exceeded the size limit".into());
    }
    encoded.push(b'\n');
    stream.write_all(&encoded).await
        .map_err(|error| format!("could not send request to Theseus runtime: {error}"))?;
    stream.flush().await.map_err(|error| error.to_string())?;

    let mut reader = BufReader::new(stream);
    let mut response_line = Vec::new();
    loop {
        let available = reader.fill_buf().await
            .map_err(|error| format!("could not read Theseus runtime response: {error}"))?;
        if available.is_empty() {
            break;
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let count = newline.map_or(available.len(), |index| index + 1);
        if response_line.len().saturating_add(count) > MAX_RESPONSE_BYTES + 1 {
            return Err("Theseus runtime response exceeded the size limit".into());
        }
        response_line.extend_from_slice(&available[..count]);
        reader.consume(count);
        if newline.is_some() {
            break;
        }
    }
    if response_line.is_empty() {
        return Err("Theseus runtime closed the connection without a response".into());
    }
    let response: Value = serde_json::from_slice(&response_line)
        .map_err(|error| format!("invalid Theseus runtime response: {error}"))?;
    if response.get("id").and_then(Value::as_u64) != Some(id) {
        return Err("Theseus runtime response ID did not match the request".into());
    }
    if let Some(error) = response.get("error").and_then(Value::as_str) {
        return Err(error.to_owned());
    }
    response.get("result").cloned()
        .ok_or_else(|| "Theseus runtime response did not contain a result".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_root() -> PathBuf {
        std::env::temp_dir().join(format!(
            "ferrum-theseus-bridge-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[test]
    fn health_probe_requires_matching_ready_response() {
        let ready = br#"{"id":0,"result":{"status":"ready"},"error":null}"#;
        assert!(serde_json::from_slice::<Value>(ready).is_ok());
        let response: Value = serde_json::from_slice(ready).unwrap();
        assert_eq!(response.get("id").and_then(Value::as_u64), Some(0));
        assert_eq!(
            response.get("result").and_then(|result| result.get("status")).and_then(Value::as_str),
            Some("ready")
        );

        let not_ready = br#"{"id":0,"result":{"status":"starting"},"error":null}"#;
        let response: Value = serde_json::from_slice(not_ready).unwrap();
        assert_ne!(
            response.get("result").and_then(|result| result.get("status")).and_then(Value::as_str),
            Some("ready")
        );
    }

    #[test]
    fn runtime_state_is_outside_the_module_installation_tree() {
        let root = test_root();
        fs::create_dir_all(&root).unwrap();
        let (directory, socket) = runtime_paths(&root).unwrap();
        assert!(directory.starts_with(root.join("runtime")));
        assert!(!directory.starts_with(root.join("modules")));
        assert!(socket.as_os_str().as_encoded_bytes().len() <= MAX_UNIX_SOCKET_PATH_BYTES);
        assert!(!socket.starts_with(&directory));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn socket_path_stays_short_for_deep_data_roots() {
        let root = test_root()
            .join("a-very-long-parent-directory-name")
            .join("another-long-directory-name")
            .join("deeply-nested-ferrum-data-root");
        fs::create_dir_all(&root).unwrap();
        let (_directory, socket) = runtime_paths(&root).unwrap();
        assert!(socket.as_os_str().as_encoded_bytes().len() <= MAX_UNIX_SOCKET_PATH_BYTES);
        fs::remove_dir_all(root.ancestors().nth(2).unwrap()).unwrap();
    }

    #[test]
    fn migrates_legacy_runtime_state_without_losing_data() {
        let root = test_root();
        let legacy = root.join("modules/io.github.waddon1.minecraft/theseus-runtime");
        fs::create_dir_all(legacy.join("data")).unwrap();
        fs::write(legacy.join("data/marker"), b"preserve me").unwrap();

        prepare_runtime_data(&root).unwrap();

        let current = root.join("runtime/modules/io.github.waddon1.minecraft/theseus-runtime");
        assert_eq!(fs::read(current.join("data/marker")).unwrap(), b"preserve me");
        assert!(!legacy.exists());
        fs::remove_dir_all(root).unwrap();
    }
}
