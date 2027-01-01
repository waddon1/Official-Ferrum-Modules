#!/usr/bin/env bash
set -euo pipefail

# shellcheck disable=SC2034
M3_BOOTSTRAP_VERSION=2.0.0
SCRIPT_NAME="M3Bootstrap.sh"
DATE_FORMAT='+%Y-%m-%d %H:%M:%S.%3N'
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
M3_CONFIG_DIR="${HOME}/.config/ME3TweaksModManager"
TMP_DIR="$(mktemp -d)"


DEFAULT_APP_IDS=(
    "1328670" # MELE
    "1238020" # OT3
    "2362420" # OT2 New Steam page
    "24980"   # OT2 Original
    "47760"   # OT2 Demo
    "17460"   # OT1
)
STEAM_PATH_OVERRIDE=""
CUSTOM_APP_IDS=()
RECONFIGURE_EXE_PATH=""
RESET_MODE="false"
SHARED_CONFIG="false"
SHOULD_RESTART_STEAM="false"
LOG_LEVEL="4"
NIXOS="false"
APPINFO_VERSION="none"
SAVED_OPTIONS="$@" # Save options so they can be passed down in case the script needs to restart itself
# NixOS is special and has special considerations
if command -v nix-shell >/dev/null 2>&1; then
    NIXOS="true"
fi

usage() {
    cat <<'EOF'
Usage: modmanager_bootstrap.sh [--steam-path PATH] [--app-ids IDS] [--reconfigure PATH] [--reset] [--shared-config] [--log-level]

Options:
  --steam-path PATH   Explicit Steam root directory (contains steamapps and appcache).
  --app-ids IDS       Comma-separated or space-separated AppIDs. May be passed multiple times.
  --reconfigure PATH  Use an existing ME3TweaksModManager.exe and skip download/extract.
  --reset             Skip download and remove launch option + CompatToolMapping for target AppIDs.
  --shared-config     Mod manager configuration will persist across different titles, e.g. ME1 and MELE (Experimental).
  --log-level         Logging level (5 - Debug, 4 - Info, 3 - Warn, 2 - Error, 1 - Critical).
  -h, --help          Show this help message.

If no --app-ids values are provided, defaults are used:
  17460, 47760, 24980, 2362420, 1238020, 1328670
EOF
}

WHITE_COL="\x1b[97m"
BLUE_COL="\033[94m"
YELLOW_COL="\033[93m"
RED_COL="\033[91m"
BG_RED_COL="\033[0;101m"
RESET_COL="\033[0m"

debug() {
    local text="$@"
    local full_text
    if [[ "${LOG_LEVEL}" -ge "5" ]]; then
        printf '%b[%s] [%s] [DEBUG]: %s%b\n' \
          "$WHITE_COL" "$(date "$DATE_FORMAT")" "$SCRIPT_NAME" "$text" "$RESET_COL"
    fi
}

info() {
    local text="$@"
    local full_text
    if [[ "${LOG_LEVEL}" -ge "4" ]]; then
        printf '%b[%s] [%s] [INFO]: %s%b\n' \
          "$BLUE_COL" "$(date "$DATE_FORMAT")" "$SCRIPT_NAME" "$text" "$RESET_COL"
    fi
}

warn() {
    local text="$@"
    local full_text
    if [[ "${LOG_LEVEL}" -ge "3" ]]; then
        printf '%b[%s] [%s] [WARN]: %s%b\n' \
          "$YELLOW_COL" "$(date "$DATE_FORMAT")" "$SCRIPT_NAME" "$text" "$RESET_COL"
    fi
}

error() {
    local text="$@"
    local full_text
    if [[ "${LOG_LEVEL}" -ge "2" ]]; then
        printf '%b[%s] [%s] [ERROR]: %s%b\n' \
          "$RED_COL" "$(date "$DATE_FORMAT")" "$SCRIPT_NAME" "$text" "$RESET_COL"
    fi
}

crit() {
    local text="$@"
    local full_text
    if [[ "${LOG_LEVEL}" -ge "1" ]]; then
        printf '%b%b[%s] [%s] [CRITICAL]: %s%b\n' \
          "$BG_RED_COL" "$WHITE_COL" "$(date "$DATE_FORMAT")" "$SCRIPT_NAME" "$text" "$RESET_COL"
    fi
}

parse_args() {
    while [[ $# -gt 0 ]]; do
        case "$1" in
            --steam-path)
                if [[ $# -lt 2 ]]; then
                    error "--steam-path requires a value." >&2
                    exit 2
                fi
                STEAM_PATH_OVERRIDE="$2"
                shift 2
                ;;
            --app-ids)
                if [[ $# -lt 2 ]]; then
                    error "--app-ids requires a value." >&2
                    exit 2
                fi
                CUSTOM_APP_IDS+=("$2")
                shift 2
                ;;
            --reconfigure)
                if [[ $# -lt 2 ]]; then
                    error "--reconfigure requires a path to ME3TweaksModManager.exe." >&2
                    exit 2
                fi
                RECONFIGURE_EXE_PATH="$2"
                shift 2
                ;;
            --reset)
                RESET_MODE="true"
                shift
                ;;
            --shared-config)
                SHARED_CONFIG="true"
                shift
                ;;
            --log-level)
                if [[ $# -lt 2 ]]; then
                  error "--log-level requires a number (5 - Debug, 4 - Info, 3 - Warn, 2 - Error, 1 - Critical)"
                  exit 2
                fi
                LOG_LEVEL="$2"
                shift 2
                ;;
            -h|--help)
                usage
                exit 0
                ;;
            *)
                CUSTOM_APP_IDS+=("$1")
                shift
                ;;
        esac
    done
}

cleanup_tmp() {
    rm -rf "$TMP_DIR"
}
trap cleanup_tmp EXIT

# Copies M3 data directories from the prefix the user selects, removes these directories
# from each ME prefix and replaces them with symlinks to the copied dirs
shared_m3_config() {
    debug "--- $FUNCNAME ---"
    local -n pfx_paths=$1
    local -n pfx_ids=$2
    local -a existing_m3_configs=()
    local -a existing_m3_configs_ids=()
    local programdata_dir="./drive_c/ProgramData/ME3TweaksModManager"
    local appdata_dir="./drive_c/users/steamuser/AppData/Local/ME3Tweaks"
    local m3_config_source=""
    mkdir -p "${M3_CONFIG_DIR}"
    mkdir -p "${M3_CONFIG_DIR}/data/ProgramData"
    mkdir -p "${M3_CONFIG_DIR}/data/Appdata/Local"

    replace_m3_dirs() {
        debug "--- $FUNCNAME ---"
        local pfx_path="$1"
        local is_config_source="$2"
        if [[ -z "${pfx_path}" || -z "${is_config_source}" ]]; then
            error "Incomplete arguments in $FUNCNAME!"
            exit 1
        fi

        if [[ "${is_config_source}" == "true" ]]; then
            debug "sourcing config from ${pfx_path}"
            if [[ ! "$(readlink -f "${pfx_path}/${programdata_dir}")" == "${M3_CONFIG_DIR}/data/ProgramData" ]]; then
                cp -rT "${pfx_path}/${programdata_dir}" "${M3_CONFIG_DIR}/data/ProgramData"
            fi
            if [[ ! "$(readlink -f "${pfx_path}/${appdata_dir}")" == "${M3_CONFIG_DIR}/data/Appdata/Local" ]]; then
                cp -rT "${pfx_path}/${appdata_dir}" "${M3_CONFIG_DIR}/data/Appdata/Local"
            fi
        fi

        debug "Removing M3 directories from ${pfx_path}"
        rm -rf "${pfx_path}/${programdata_dir}"
        rm -rf "${pfx_path}/${appdata_dir}"

        debug "Linking M3 directories from ${M3_CONFIG_DIR} to ${pfx_path}"
        ln -s "${M3_CONFIG_DIR}/data/ProgramData" "${pfx_path}/${programdata_dir}"
        ln -s "${M3_CONFIG_DIR}/data/Appdata/Local" "${pfx_path}/${appdata_dir}"
    }

    debug "Iterating over pfx_paths to find configs"
    for i in "${!pfx_paths[@]}"; do
        if [[ -d "${pfx_paths[$i]}/${programdata_dir}" && -d "${pfx_paths[$i]}/${appdata_dir}" ]]; then
            # skip if the directories are symlinked already
            if [[ -L "${pfx_paths[$i]}/${programdata_dir}" && -L "${pfx_paths[$i]}/${appdata_dir}" ]]; then
                debug "Skipping ${pfx_paths[$i]} as it's a symlink"
                continue
            fi
            existing_m3_configs+=("${pfx_paths[$i]}")
            existing_m3_configs_ids+=("${pfx_ids[$i]}")
        fi
    done

    if [[ "${#existing_m3_configs[@]}" -gt "0" ]]; then
        debug "Found existing configs, getting user input on which to source"

        local -a user_options=("Keep as is")
        for i in "${!existing_m3_configs[@]}"; do
            user_options+=("$(game_name_for_appid ${existing_m3_configs_ids[$i]}) (${existing_m3_configs[$i]})")
        done
        warn "Multiple configurations detected:"
        PS3="Choice) "
        select choice in "${user_options[@]}"; do
            case $choice in
            "Keep as is")
                info "Keeping mod manager configuration as-is, each title on Steam will have different settings."
                return 0
            ;;
            *)
                if [[ $choice == "" ]]; then
                    error "Invalid choice - ${REPLY}"
                    continue
                else
                    # select is 1 indexed, plus we have the "Keep as is" option in index 1 already, so we offset by 2
                    debug "Config source chosen - ${existing_m3_configs[(( $REPLY - 2 ))]}"
                    m3_config_source="${existing_m3_configs[(( $REPLY - 2 ))]}"
                    break
                fi
            ;;
            esac
        done
    fi

    for i in "${!pfx_paths[@]}"; do
        debug "Setting up ${pfx_paths[$i]}"
        if [[ "${pfx_paths[$i]}" == "${m3_config_source}" ]]; then
            info "Copying config from $(game_name_for_appid "${pfx_ids[$i]}")"
            replace_m3_dirs ${pfx_paths[$i]} true
        else
            replace_m3_dirs ${pfx_paths[$i]} false
        fi
    done
    info "Mod manager data directories are located in ${M3_CONFIG_DIR}"
}

get_python_script() {
    local force=${1-:"false"}
    if [[ ! -f "${M3_CONFIG_DIR}/python/M3Bootstrap.py" || "$force" == "true" ]]; then
        info "Downloading python component"
        mkdir -p "${M3_CONFIG_DIR}/python/"
        curl -fsSL "$AUTO_UPDATE_URL/bootstrap.tar.xz" -o "${M3_CONFIG_DIR}/python/bootstrap.tar.xz"
        tar -xf "${M3_CONFIG_DIR}/python/bootstrap.tar.xz" -C "${M3_CONFIG_DIR}/python/"
        rm -f "$AUTO_UPDATE_URL/bootstrap.tar.xz"
    fi
}

# Checks local version against server and updates if necessary
update_bootstrap() {
    if [[ "$AUTO_UPDATE" == "true" ]]; then
        info "Checking for bootstrap updates..."
        server_ver="$(curl -s "$AUTO_UPDATE_URL/bootstrap_version")"
        if [[ "${server_ver-:$M3_BOOTSTRAP_VERSION}" != "$M3_BOOTSTRAP_VERSION" ]]; then
            warn "Version mismatch, server version: $server_ver, local version: $M3_BOOTSTRAP_VERSION"
            info "Updating to version $server_ver"
            curl -fsSL "$AUTO_UPDATE_URL/bootstrap.sh" -o "${BASH_SOURCE[0]}"
            get_python_script true # force update script
            info "Restarting script"
            bash "$0" $SAVED_OPTIONS
            exit 0
        fi
        info "Version matches"
    fi
}

normalize_steam_root() {
    local candidate="$1"

    if [[ -d "$candidate/steamapps" ]]; then
        if [[ -f "$candidate/appcache/appinfo.vdf" ]]; then
            APPINFO_VERSION="41"
        elif [[ -d "$candidate/appcache/appinfo" ]]; then
            APPINFO_VERSION="42"
        fi
        if [[ "$APPINFO_VERSION" != "none" ]]; then
            printf '%s\n' "$candidate"
            return 0
        fi
    fi

    if [[ -d "$candidate/steam/steamapps" ]]; then
        if [[ -f "$candidate/steam/appcache/appinfo.vdf" ]]; then
            APPINFO_VERSION="41"
        elif [[ -d "$candidate/steam/appcache/appinfo" ]]; then
            APPINFO_VERSION="42"
        fi
        if [[ "$APPINFO_VERSION" != "none" ]]; then
            printf '%s\n' "$candidate/steam"
            return 0
        fi
    fi
    return 1
}

discover_steam_root() {
    local candidates=()
    local normalized=""

    if [[ -n "$STEAM_PATH_OVERRIDE" ]]; then
        candidates+=("$STEAM_PATH_OVERRIDE")
    else
        candidates+=(
            "$HOME/.steam"
            "$HOME/.steam/steam"
            "$HOME/.local/share/Steam"
            "$HOME/.var/app/com.valvesoftware.Steam/.local/share/Steam"
        )
    fi

    for candidate in "${candidates[@]}"; do
        if [[ -d "$candidate" ]]; then
            normalized="$(normalize_steam_root "$candidate" || true)"
            if [[ -n "$normalized" ]]; then
                printf '%s\n' "$normalized"
                return 0
            fi
        fi
    done

    return 1
}

steam_command() {
    local steam_root="$1"
    # NixOS: steam.sh can't find some of the commands, so we just skip to the binary directly
    if [[ -x "$steam_root/steam.sh" && ! "$NIXOS" ]]; then
        printf '%s\n' "$steam_root/steam.sh"
        return 0
    fi

    if command -v steam >/dev/null 2>&1; then
        command -v steam
        return 0
    fi

    return 1
}


# Return codes:
# 0 Steam shut down successfully
# 1 Steam is not running
# 2 Steam still running after max_wait (default 60s)
shutdown_steam() {
    local steam_bin="$1"

    if ! pgrep -x 'steam|steamwebhelper|steam.sh' >/dev/null 2>&1; then
        info "Steam is not running, skipping shutdown."
        return 1
    fi

    info "Requesting Steam shutdown..."
    "$steam_bin" -shutdown >/dev/null 2>&1 || true

    local max_wait=60
    local elapsed=0
    while pgrep -x 'steam|steamwebhelper|steam.sh' >/dev/null 2>&1; do
        if (( elapsed >= max_wait )); then
            warn "Steam processes are still running after ${max_wait}s." >&2
            return 2
        fi
        sleep 1
        elapsed=$((elapsed + 1))
    done

    if (( elapsed < max_wait )); then
        info "Steam shutdown complete."
    fi
    return 0
}

collect_library_paths() {
    local steam_root="$1"
    local -n out_ref=$2
    local library_vdf="$steam_root/steamapps/libraryfolders.vdf"

    out_ref=("$steam_root")
    if [[ -f "$library_vdf" ]]; then
        while IFS= read -r lib_path; do
            lib_path="${lib_path//\\\\/\\}"
            [[ -n "$lib_path" ]] && out_ref+=("$lib_path")
        done < <(grep -E '"path"[[:space:]]+"' "$library_vdf" | awk -F'"' '{print $4}')
    fi
}

resolve_target_ids() {
    local -n out_ref=$1
    out_ref=()

    if [[ ${#CUSTOM_APP_IDS[@]} -eq 0 ]]; then
        out_ref=("${DEFAULT_APP_IDS[@]}")
        return 0
    fi

    local raw token
    for raw in "${CUSTOM_APP_IDS[@]}"; do
        raw="${raw//,/ }"
        for token in $raw; do
            if [[ "$token" =~ ^[0-9]+$ ]]; then
                out_ref+=("$token")
            else
                error "invalid AppID '$token'." >&2
                return 1
            fi
        done
    done
}

find_prefixes() {
    local -n libraries_ref=$1
    local -n appids_ref=$2
    local -n found_ids_ref=$3
    local -n found_paths_ref=$4

    found_ids_ref=()
    found_paths_ref=()

    local appid lib candidate
    for appid in "${appids_ref[@]}"; do
        for lib in "${libraries_ref[@]}"; do
            candidate="$lib/steamapps/compatdata/$appid/pfx"
            if [[ -d "$candidate" ]]; then
                found_ids_ref+=("$appid")
                found_paths_ref+=("$candidate")
                break
            fi
        done
    done
}

game_name_for_appid() {
    local appid="$1"
    case "$appid" in
        17460)
            printf '%s\n' 'Mass Effect (2008)'
            ;;
        24980)
            printf '%s\n' 'ME2 (2010, Steam)'
            ;;
        2362420)
            printf '%s\n' 'ME2 (2010, EA App)'
            ;;
        1238020)
            printf '%s\n' 'ME3 (2012)'
            ;;
        1328670)
            printf '%s\n' 'Mass Effect Legendary Edition'
            ;;
        *)
            printf '%s\n' 'Unknown Title'
            ;;
    esac
}

# DOWNLOAD AND EXTRACT ==================================================
prepareExe() {
    info "Fetching latest ME3TweaksModManager release info..."
    API_URL="https://api.github.com/repos/ME3Tweaks/ME3TweaksModManager/releases"
    RELEASE_JSON="$TMP_DIR/release.json"
    curl -fsSL "$API_URL" -o "$RELEASE_JSON"
    info "Downloading jq..."
    curl -fsSL "https://github.com/jqlang/jq/releases/download/jq-1.8.2/jq-linux-amd64" -o "$TMP_DIR/jq" && chmod +x "$TMP_DIR/jq"
    EXE_URL="$($TMP_DIR/jq -r \
      '[.[] | 
        select (.draft == false)] | 
        sort_by(.published_at) | 
        reverse | 
        [.[0].assets.[] | 
        select(.browser_download_url | 
        contains(".exe")) ] | 
        .[].browser_download_url' \
      "$RELEASE_JSON")"
    rm -f "$TMP_DIR/jq"
    EXE_NAME=$(basename "$EXE_URL")
    EXTRACTOR_EXE="$SCRIPT_DIR/$EXE_NAME"

    info "Downloading $EXE_NAME ..."
    curl -fsSL "$EXE_URL" -o "$EXTRACTOR_EXE"
    info "Downloading 7-Zip (linux x64)..."
    SEVENZIP_TAR="$TMP_DIR/7z2602-linux-x64.tar.xz"
    curl -fsSL "https://github.com/ip7z/7zip/releases/download/26.02/7z2602-linux-x64.tar.xz" -o "$SEVENZIP_TAR"

    SEVENZIP_DIR="$TMP_DIR/7zip-extracted"
    mkdir -p "$SEVENZIP_DIR"
    tar -xf "$SEVENZIP_TAR" -C "$SEVENZIP_DIR"

    # Locate the 7zz binary regardless of internal tar layout
    SEVENZZ_BIN=$(find "$SEVENZIP_DIR" -type f -name '7zz' | head -n1)
    if [[ -z "${SEVENZZ_BIN:-}" ]]; then
        error "Could not locate 7zz binary after extraction." >&2
        exit 1
    fi
    chmod +x "$SEVENZZ_BIN"

    info "Extracting internal application exe from $EXE_NAME ..."
    "$SEVENZZ_BIN" x "$EXTRACTOR_EXE" -o"$SCRIPT_DIR" -y

    info "Cleaning up download"
    rm -f "$EXTRACTOR_EXE"
    # 7zz binary, the 7z tarball, and the extracted 7z folder all live under
    # $TMP_DIR, which the EXIT trap removes automatically.
}

find_modmanager_exe() {
    local exe_candidate

    if [[ -f "$SCRIPT_DIR/ME3TweaksModManager/ME3TweaksModManager.exe" ]]; then
        printf '%s\n' "$SCRIPT_DIR/ME3TweaksModManager/ME3TweaksModManager.exe"
        return 0
    fi

    exe_candidate="$(find "$SCRIPT_DIR" -maxdepth 1 -type f -name '*.exe' | head -n1 || true)"
    if [[ -n "$exe_candidate" ]]; then
        printf '%s\n' "$exe_candidate"
        return 0
    fi

    return 1
}

validate_reconfigure_exe() {
    local input_path="$1"
    local abs_path

    if [[ -z "$input_path" ]]; then
        error "--reconfigure requires a path value." >&2
        return 1
    fi

    abs_path="$(realpath -s "$input_path" 2>/dev/null || true)"
    if [[ -z "$abs_path" || ! -f "$abs_path" ]]; then
        error "Reconfigure executable not found: $input_path" >&2
        return 1
    fi

    if [[ "$(basename "$abs_path")" != "ME3TweaksModManager.exe" ]]; then
        error "--reconfigure path must point to a file named ME3TweaksModManager.exe." >&2
        return 1
    fi

    printf '%s\n' "$abs_path"
}

ensure_python3() {
    if ! command -v python3 >/dev/null 2>&1; then
        # if nix, add python3 to environment and rerun the script
        if "${NIXOS}"; then
            warn "Found nix-shell, adding python3 and restarting script..."
            nix-shell -p python3 --command "bash $0 $SAVED_OPTIONS"
            exit 0
        else
            error "python3 must be installed for setup to continue." >&2
            exit 1
        fi
    fi
}

# Really gotta clean up the config stuff
get_config() {
  if [[ ! -d "${M3_CONFIG_DIR}" || ! -f "${M3_CONFIG_DIR}/bootstrap.cfg" ]]; then
    echo "recreating"
    mkdir -p "${M3_CONFIG_DIR}"
    echo "export CONFIG_BOOTSTRAP_VERSION_LAST=\"$M3_BOOTSTRAP_VERSION\"" > "${M3_CONFIG_DIR}/bootstrap.cfg"
    echo 'export CONFIG_AUTO_UPDATE_URL="https://stumpy.dev/M3/"' >> "${M3_CONFIG_DIR}/bootstrap.cfg"
    echo 'export CONFIG_AUTO_UPDATE="true"' >> "${M3_CONFIG_DIR}/bootstrap.cfg"
    echo 'export CONFIG_M3_INSTALL_PATH=""' >> "${M3_CONFIG_DIR}/bootstrap.cfg"
  fi
  source "${M3_CONFIG_DIR}/bootstrap.cfg"
  export BOOTSTRAP_VERSION_LAST="${CONFIG_BOOTSTRAP_VERSION_LAST-:$M3_BOOTSTRAP_VERSION}"
  export AUTO_UPDATE_URL="$CONFIG_AUTO_UPDATE_URL"
  export AUTO_UPDATE="$CONFIG_AUTO_UPDATE"
  export M3_INSTALL_PATH="${CONFIG_M3_INSTALL_PATH-:""}"
}

update_config() {
    info "Updating config..."
    echo "export CONFIG_BOOTSTRAP_VERSION_LAST=\"$M3_BOOTSTRAP_VERSION\"" > "${M3_CONFIG_DIR}/bootstrap.cfg"
    echo "export CONFIG_AUTO_UPDATE_URL=\"$AUTO_UPDATE_URL\"" >> "${M3_CONFIG_DIR}/bootstrap.cfg"
    echo "export CONFIG_AUTO_UPDATE=\"$AUTO_UPDATE\"" >> "${M3_CONFIG_DIR}/bootstrap.cfg"
    echo "export CONFIG_M3_INSTALL_PATH=\"$M3_INSTALL_PATH\"" >> "${M3_CONFIG_DIR}/bootstrap.cfg"
}

main() {
    if [[ "$(uname -s)" != "Linux" ]]; then
        error "This bootstrap script supports Linux only." >&2
        exit 1
    fi

    get_config
    parse_args "$@"
    ensure_python3
    update_bootstrap
    get_python_script "false"

    if [[ "$RESET_MODE" == "true" && -n "$RECONFIGURE_EXE_PATH" ]]; then
        error "--reset and --reconfigure cannot be used together." >&2
        exit 2
    fi

    local target_ids
    resolve_target_ids target_ids

    local steam_root
    steam_root="$(discover_steam_root || true)"
    if [[ -z "$steam_root" ]]; then
        error "Steam must be installed for setup to continue." >&2
        exit 1
    fi
    info "Using Steam root: $steam_root"

    local steam_bin
    steam_bin="$(steam_command "$steam_root" || true)"
    if [[ -z "$steam_bin" ]]; then
        error "Could not locate Steam executable to perform shutdown." >&2
        exit 1
    fi

    # Catch non 0 return code
    rc=0
    ret=$(shutdown_steam "$steam_bin") || rc=$?
    if [[ $rc == 0 ]]; then
        SHOULD_RESTART_STEAM="true"
    fi

    local libraries
    collect_library_paths "$steam_root" libraries

    local found_ids found_paths
    find_prefixes libraries target_ids found_ids found_paths

    if [[ ${#found_ids[@]} -eq 0 ]]; then
        warn "No matching prefixes found for requested AppIDs."
    else
        info "Found prefixes:"
        local i game_name
        for i in "${!found_ids[@]}"; do
            game_name="$(game_name_for_appid "${found_ids[$i]}")"
            info "  - AppID ${found_ids[$i]} (${game_name}): ${found_paths[$i]}"
        done
    fi

    if [[ "$SHARED_CONFIG" == "true" ]]; then
        shared_m3_config found_paths found_ids
    fi

    local mm_exe
    if [[ "$RESET_MODE" == "true" ]]; then
        warn "Reset mode enabled; skipping download and extraction."
        mm_exe=""
    elif [[ -n "$RECONFIGURE_EXE_PATH" ]]; then
        warn "Reconfigure mode enabled; skipping download and extraction."
        mm_exe="$(validate_reconfigure_exe "$RECONFIGURE_EXE_PATH" || true)"
    elif [[ -n "$M3_INSTALL_PATH" ]]; then
        warn "Reusing existing Mod Manager installation; skipping download and extraction."
        mm_exe="$(validate_reconfigure_exe "$M3_INSTALL_PATH" || true)"
    else
        prepareExe
        mm_exe="$(find_modmanager_exe || true)"
    fi

    if [[ "$RESET_MODE" != "true" && -z "$mm_exe" ]]; then
        error "Could not locate ME3TweaksModManager executable." >&2
        exit 1
    fi

    if [[ "$RESET_MODE" == "true" ]]; then
        info "Removing launch option and compat mappings..."
#        python3 "$SCRIPT_DIR/me3tweaks_launch_option.py" \
        python3 "${M3_CONFIG_DIR}/python/bootstrap.py" \
            --appids "${found_ids[@]}" \
            --steam-path "$steam_root" \
            --compat-tool proton_11 \
            --reset
    else

        info "Injecting launch option and Proton mapping..."
#        python3 "$SCRIPT_DIR/me3tweaks_launch_option.py" \
        python3 "${M3_CONFIG_DIR}/python/bootstrap.py" \
            --appids "${found_ids[@]}" \
            --exe "$mm_exe" \
            --steam-path "$steam_root" \
            --compat-tool proton_11

        M3_INSTALL_PATH="$mm_exe"
    fi
    if [[ "$SHOULD_RESTART_STEAM" == "true" ]]; then
        info "Restarting Steam..."
        nohup "$steam_bin" > /dev/null 2>&1 &
    fi
    update_config
    info "Done"
}

main "$@"