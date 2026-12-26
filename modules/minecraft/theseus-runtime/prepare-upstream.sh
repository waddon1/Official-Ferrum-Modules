#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
UPSTREAM_DIR="$SCRIPT_DIR/vendor/theseus"
UPSTREAM_URL="https://github.com/modrinth/code.git"
UPSTREAM_REV="40db6f53103793ff08b8b725e09094a7091bba91"
PATCH_FILE="$SCRIPT_DIR/patches/0001-ferrum-disable-telemetry-and-discord.patch"
PREVIEW_PATCH_FILE="$SCRIPT_DIR/patches/0002-ferrum-preview-mod-install-plan.patch"

if ! command -v git >/dev/null 2>&1; then
    echo "git is required to prepare the pinned Theseus source" >&2
    exit 1
fi

if [[ ! -d "$UPSTREAM_DIR/.git" ]]; then
    mkdir -p "$SCRIPT_DIR/vendor"
    git clone --filter=blob:none --no-checkout "$UPSTREAM_URL" "$UPSTREAM_DIR"
fi

# A restored CI cache already contains the pinned commit. Avoid another
# remote fetch in that case; fetch only when the object is genuinely absent.
if ! git -C "$UPSTREAM_DIR" cat-file -e "${UPSTREAM_REV}^{commit}" 2>/dev/null; then
    git -C "$UPSTREAM_DIR" fetch --depth=1 origin "$UPSTREAM_REV"
fi
git -C "$UPSTREAM_DIR" checkout --detach "$UPSTREAM_REV"
git -C "$UPSTREAM_DIR" reset --hard "$UPSTREAM_REV"
git -C "$UPSTREAM_DIR" clean -fdx

if [[ "$(git -C "$UPSTREAM_DIR" rev-parse HEAD)" != "$UPSTREAM_REV" ]]; then
    echo "Theseus source does not match the pinned revision" >&2
    exit 1
fi

# app-lib's build script reads its production API endpoint definitions from
# this local dotenv file; keep the generated copy inside the ignored checkout.
cp "$UPSTREAM_DIR/packages/app-lib/.env.prod" "$UPSTREAM_DIR/packages/app-lib/.env"

git -C "$UPSTREAM_DIR" apply --check "$PATCH_FILE"
git -C "$UPSTREAM_DIR" apply "$PATCH_FILE"
git -C "$UPSTREAM_DIR" apply --recount --check "$PREVIEW_PATCH_FILE"
git -C "$UPSTREAM_DIR" apply --recount "$PREVIEW_PATCH_FILE"
API_SOURCE="$UPSTREAM_DIR/packages/app-lib/src/api"

# Apply the small public rename wrapper after the preview patch. The preview
# patch also edits instance.rs, so a separate line-numbered patch is brittle.
python3 - "$API_SOURCE/instance.rs" "$API_SOURCE/instance/lifecycle.rs" <<'PY'
from pathlib import Path
import sys

instance_api = Path(sys.argv[1])
lifecycle_api = Path(sys.argv[2])

export_old = "pub use self::lifecycle::{edit, remove, set_synced_option};"
export_new = "pub use self::lifecycle::{edit, edit_settings, remove, rename, set_synced_option};"
instance_text = instance_api.read_text()
if instance_text.count(export_old) != 1:
    raise SystemExit("Could not uniquely locate Theseus instance lifecycle exports")
instance_api.write_text(instance_text.replace(export_old, export_new, 1))

lifecycle_text = lifecycle_api.read_text()
settings_wrapper = """/// Apply a JSON-encoded per-instance settings patch without exposing
/// Theseus' internal patch type to downstream integrations.
pub async fn edit_settings(
    instance_id: &str,
    patch: serde_json::Value,
) -> crate::Result<InstanceMetadata> {
    let patch: EditInstance = serde_json::from_value(patch)?;
    edit(instance_id, patch).await
}

"""
settings_needle = "pub async fn edit("
if lifecycle_text.count(settings_needle) != 1:
    raise SystemExit("Could not uniquely locate Theseus instance edit function")
lifecycle_text = lifecycle_text.replace(settings_needle, settings_wrapper + settings_needle, 1)
needle = "pub async fn edit("
wrapper = """/// Rename an instance without exposing the internal state patch type.
pub async fn rename(
    instance_id: &str,
    name: &str,
) -> crate::Result<InstanceMetadata> {
    edit(instance_id, EditInstance { name: Some(name.to_owned()), ..Default::default() }).await
}

"""
if lifecycle_text.count(needle) != 1:
    raise SystemExit("Could not uniquely locate Theseus instance edit function")
lifecycle_api.write_text(lifecycle_text.replace(needle, wrapper + needle, 1))
PY

# Recover from a stale absolute Theseus custom_dir left behind when Ferrum
# renamed/migrated its Flatpak data root. Theseus stores custom_dir and
# prev_custom_dir as absolute paths in app.db; after Ferrum moves the enclosing
# directory, both can point at a location which no longer exists. If the
# previous path is gone, do not abort all state initialization. When the stale
# path was also the configured destination, return to the current
# THESEUS_CONFIG_DIR (the directory containing the live app.db).
DIRS_SOURCE="$UPSTREAM_DIR/packages/app-lib/src/state/dirs.rs"
python3 - "$DIRS_SOURCE" <<'PY'
from pathlib import Path
import sys

path = Path(sys.argv[1])
source = path.read_text()
old = """        let destination = settings
            .custom_dir
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| initial.clone());
        let previous = settings.prev_custom_dir.as_ref().map(PathBuf::from);
        let previous_root = match &previous {
            Some(previous) => Some(fs::canonicalize(previous).await?),
            None => None,
        };
"""
new = """        let configured_destination =
            settings.custom_dir.as_ref().map(PathBuf::from);
        let mut destination = configured_destination
            .clone()
            .unwrap_or_else(|| initial.clone());
        let previous_path =
            settings.prev_custom_dir.as_ref().map(PathBuf::from);
        let mut previous = previous_path.clone();
        let previous_root = match previous_path.as_ref() {
            Some(previous_path) => match fs::canonicalize(previous_path).await {
                Ok(root) => Some(root),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    tracing::warn!(
                        "Previously configured Theseus directory {} no longer exists; skipping its migration",
                        previous_path.display()
                    );
                    if configured_destination.as_ref() == Some(previous_path) {
                        tracing::warn!(
                            "Falling back to the current Theseus app directory {}",
                            initial.display()
                        );
                        destination = initial.clone();
                    }
                    previous = None;
                    None
                }
                Err(error) => return Err(error.into()),
            },
            None => None,
        };
"""
if source.count(old) != 1:
    raise SystemExit(
        "Could not uniquely locate the pinned Theseus custom-directory migration block"
    )
path.write_text(source.replace(old, new, 1))
PY

grep -Fq 'Previously configured Theseus directory' "$DIRS_SOURCE"
grep -Fq 'Falling back to the current Theseus app directory' "$DIRS_SOURCE"

# A stale move checkpoint can still reference the old absolute data root even
# after prev_custom_dir has been recovered above. Missing checkpoint roots must
# not prevent Theseus from opening its existing database.
MOVE_SOURCE="$UPSTREAM_DIR/packages/app-lib/src/state/dirs/move_app_directory.rs"
python3 - "$DIRS_SOURCE" "$MOVE_SOURCE" <<'PY'
from pathlib import Path
import sys

dirs_path = Path(sys.argv[1])
source = dirs_path.read_text()
old = """        for root in previous
            .iter()
            .chain(std::iter::once(&destination))
            .chain(pending_roots)
        {
            let root = fs::canonicalize(root).await?;
            if locked_roots.insert(root.clone()) {
"""
new = """        for root in previous
            .iter()
            .chain(std::iter::once(&destination))
            .chain(pending_roots)
        {
            let root = match fs::canonicalize(root).await {
                Ok(root) => root,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    tracing::warn!(
                        "Skipping missing root from an interrupted Theseus directory move: {}",
                        root.display()
                    );
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            if locked_roots.insert(root.clone()) {
"""
if source.count(old) != 1:
    raise SystemExit("Could not uniquely locate Theseus move-root locking loop")
dirs_path.write_text(source.replace(old, new, 1))

move_path = Path(sys.argv[2])
source = move_path.read_text()
marker = "pub(crate) async fn finish_app_directory_move("
if source.count(marker) != 1:
    raise SystemExit("Could not uniquely locate Theseus completed-move cleanup function")
prefix, finish = source.split(marker, 1)
old = """    let from = fs::canonicalize(from).await?;
    let to = fs::canonicalize(to).await?;
    if from == to {
"""
new = """    // The copy may have committed and the old root may subsequently have
    // disappeared (for example after a Flatpak data-root rename). In that
    // case the destination is authoritative; finish the checkpoint cleanup
    // without trying to canonicalize a path which no longer exists.
    let from = match fs::canonicalize(from).await {
        Ok(from) => from,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => from.to_path_buf(),
        Err(error) => return Err(error.into()),
    };
    let to = fs::canonicalize(to).await?;
    if from == to {
"""
if finish.count(old) != 1:
    raise SystemExit("Could not uniquely locate cleanup roots inside finish_app_directory_move")
move_path.write_text(prefix + marker + finish.replace(old, new, 1))
PY
grep -Fq 'Skipping missing root from an interrupted Theseus directory move' "$DIRS_SOURCE"
grep -Fq 'destination is authoritative' "$MOVE_SOURCE"

python3 - "$API_SOURCE/minecraft_auth.rs" <<'PY'
from pathlib import Path
import sys

path = Path(sys.argv[1])
source = path.read_text()
needle = "pub async fn users() -> crate::Result<Vec<Credentials>> {"
wrapper = """/// Return a short-lived Minecraft launch session from the same account
/// database Theseus uses for instances. Never expose the refresh token.
pub async fn launch_session() -> crate::Result<Option<serde_json::Value>> {
    let state = State::get().await?;
    let Some(credentials) =
        Credentials::get_default_credential(&state.pool).await?
    else {
        return Ok(None);
    };

    Ok(Some(serde_json::json!({
        "username": credentials.offline_profile.name,
        "uuid": credentials.offline_profile.id,
        "access_token": credentials.access_token
    })))
}

"""
if "pub async fn launch_session()" not in source:
    if source.count(needle) != 1:
        raise SystemExit("Could not uniquely locate the Theseus Minecraft users API")
    start = source.index(needle)
    newline = chr(10)
    end_marker = newline + "}" + newline
    end = source.find(end_marker, start)
    if end < 0:
        raise SystemExit("Could not find the end of the Theseus Minecraft users API")
    end += len(end_marker)
    source = source[:end] + newline + wrapper + source[end:]
path.write_text(source)
PY

python3 "$SCRIPT_DIR/remove-telemetry.py" "$UPSTREAM_DIR"
python3 "$SCRIPT_DIR/add-device-login.py" \
    "$UPSTREAM_DIR/packages/app-lib/src/state/minecraft_auth.rs" \
    "$API_SOURCE/minecraft_auth.rs"

# Preserve the Flatpak/Bazzite graphics-driver environment required by LWJGL/GLFW.
python3 - "$UPSTREAM_DIR/packages/modrinth-sandbox/src/minecraft.rs" <<'PY'
from pathlib import Path
import sys

path = Path(sys.argv[1])
source = path.read_text()
needle = '    "VK_ICD_FILENAMES",'
extra = [
    '    "LD_LIBRARY_PATH",',
    '    "LD_PRELOAD",',
    '    "LIBGL_DRIVERS_PATH",',
    '    "LIBVA_DRIVERS_PATH",',
    '    "GBM_BACKENDS_PATH",',
    '    "EGL_PLATFORM",',
    '    "__EGL_VENDOR_LIBRARY_FILENAMES",',
    '    "__EGL_VENDOR_LIBRARY_DIRS",',
]
if source.count(needle) != 1:
    raise SystemExit("Could not uniquely locate Linux Minecraft graphics environment allowlist")
if not all(item in source for item in extra):
    source = source.replace(needle, needle + "\n" + "\n".join(extra), 1)
    path.write_text(source)
PY

STATE_SOURCE="$UPSTREAM_DIR/packages/app-lib/src/state/mod.rs"
RUN_SOURCE="$UPSTREAM_DIR/packages/app-lib/src/api/instance/run.rs"
API_SOURCE="$UPSTREAM_DIR/packages/app-lib/src/api"
LIB_MANIFEST="$UPSTREAM_DIR/packages/app-lib/Cargo.toml"
grep -Fq 'telemetry = 0, discord_rpc = 0, personalized_ads = 0' "$STATE_SOURCE"
grep -Fq 'DELETE FROM app_analytics WHERE id = 0' "$STATE_SOURCE"
grep -Fq 'pub async fn preview_install_project_with_dependencies' "$API_SOURCE/instance/projects.rs"
grep -Fq 'preview_install_project_with_dependencies,' "$API_SOURCE/instance.rs"
grep -Fq 'pub async fn rename(' "$API_SOURCE/instance/lifecycle.rs"
grep -Fq 'pub async fn edit_settings(' "$API_SOURCE/instance/lifecycle.rs"
grep -Fq 'edit_settings, remove, rename' "$API_SOURCE/instance.rs"
grep -Fq 'pub async fn launch_session()' "$API_SOURCE/minecraft_auth.rs"
grep -Fq '"LD_LIBRARY_PATH"' "$UPSTREAM_DIR/packages/modrinth-sandbox/src/minecraft.rs"
grep -Fq '"LIBGL_DRIVERS_PATH"' "$UPSTREAM_DIR/packages/modrinth-sandbox/src/minecraft.rs"
grep -Fq '"GBM_BACKENDS_PATH"' "$UPSTREAM_DIR/packages/modrinth-sandbox/src/minecraft.rs"
grep -Fq '"__EGL_VENDOR_LIBRARY_FILENAMES"' "$UPSTREAM_DIR/packages/modrinth-sandbox/src/minecraft.rs"
grep -Fq 'settings.telemetry = false;' "$API_SOURCE/settings.rs"
grep -Fq 'settings.discord_rpc = false;' "$API_SOURCE/settings.rs"
grep -Fq 'settings.personalized_ads = false;' "$API_SOURCE/settings.rs"
if grep -R -E 'modrinth_app_analytics_sdk|analytics::add_event|analytics/(app-events|playtime|minecraft-server-play)|app_analytics::init|state\.analytics|to_analytics_instance_info|track_instance_created' "$UPSTREAM_DIR/packages/app-lib/src" "$LIB_MANIFEST" \
    || grep -Fq 'discord_rpc.clear_to_default' "$STATE_SOURCE" \
    || grep -Fq 'FriendsSocket::socket_loop' "$STATE_SOURCE" \
    || grep -R -E 'DiscordGuard|discord_rich_presence|presence\.discord_rpc' "$UPSTREAM_DIR/packages/app-lib/src"; then
    echo "Ferrum privacy patch verification failed; refusing to build Theseus." >&2
    exit 1
fi
if [[ -e "$API_SOURCE/analytics.rs" || -e "$UPSTREAM_DIR/packages/app-lib/src/state/app_analytics.rs" ]]; then
    echo "Analytics source modules were not removed; refusing to build Theseus." >&2
    exit 1
fi
if [[ -e "$UPSTREAM_DIR/packages/app-lib/src/state/discord.rs" ]] || grep -Fq 'DiscordGuard' "$UPSTREAM_DIR/packages/app-lib/src/state/presence.rs"; then
    echo "Discord IPC source remains; refusing to build Theseus." >&2
    exit 1
fi
if grep -Fq 'discord-rich-presence' "$LIB_MANIFEST"; then
    echo "Discord IPC dependency remains; refusing to build Theseus." >&2
    exit 1
fi
if grep -R -E 'reconnect_friends|FriendsSocket|friends_socket|state::friends::|socket_loop|api::friends|pub mod friends|mod friends;|UserFriend|UserStatus|FriendPayload|FriendStatusPayload|emit_friend|emit_notification|/v3/friends' "$UPSTREAM_DIR/packages/app-lib/src"; then
    echo "Social presence/friends API source remains; refusing to build Theseus." >&2
    exit 1
fi
if [[ ! -f "$API_SOURCE/tunnel.rs" ]] || ! grep -Fq '.connect(&state.pool, &state.api_semaphore)' "$API_SOURCE/tunnel.rs"; then
    echo "Explicit on-demand tunnel API is missing; refusing to build Theseus." >&2
    exit 1
fi

echo "Prepared Theseus $UPSTREAM_REV; telemetry, Discord IPC and social presence are removed. Tunnel transport connects only through the explicit tunnel API."
