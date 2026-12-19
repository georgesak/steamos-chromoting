#!/usr/bin/env bash
set -euo pipefail

INSTALL_DIR="${STEAMOS_CRD_DIR:-$HOME/.local/share/steamos-chromoting}"
CRD_OPT="$INSTALL_DIR/opt/google/chrome-remote-desktop"
CRD_VERSION_FILE="$INSTALL_DIR/CRD_VERSION"
CRD_APT_BASE_URL="${STEAMOS_CRD_APT_BASE_URL:-https://dl.google.com/linux/chrome-remote-desktop/deb}"
CRD_APT_BASE_URL="${CRD_APT_BASE_URL%/}"
CRD_PACKAGES_URL="${STEAMOS_CRD_PACKAGES_URL:-$CRD_APT_BASE_URL/dists/stable/main/binary-amd64/Packages}"
CRD_DEB_FALLBACK_URL="${STEAMOS_CRD_DEB_URL:-https://dl.google.com/linux/direct/chrome-remote-desktop_current_amd64.deb}"

MODE_CHECK=0
MODE_CHECK_ENV=0
UPDATE_CRD="${STEAMOS_CRD_UPDATE_CRD:-0}"
FORCE_FETCH="${STEAMOS_CRD_FORCE_FETCH:-0}"
REQUIRE_ONLINE=0

for arg in "$@"; do
    case "$arg" in
        --check)          MODE_CHECK=1 ;;
        --check-env)      MODE_CHECK_ENV=1 ;;
        --update)         UPDATE_CRD=1 ;;
        --force)          FORCE_FETCH=1 ;;
        --require-online) REQUIRE_ONLINE=1 ;;
        -h|--help)
            cat <<'EOF'
Usage: fetch-crd.sh [--check|--check-env] [--update] [--force] [--require-online]
EOF
            exit 0
            ;;
        *)
            echo "ERROR: Unknown option: $arg" >&2
            exit 1
            ;;
    esac
done

TMP_DIR=""
SAME_FS_STAGE=""

cleanup() {
    if [[ -n "$TMP_DIR" && -d "$TMP_DIR" ]]; then
        rm -rf "$TMP_DIR"
    fi
    if [[ -n "$SAME_FS_STAGE" && -d "$SAME_FS_STAGE" ]]; then
        rm -rf "$SAME_FS_STAGE"
    fi
}
trap cleanup EXIT

has_crd_binaries() {
    local dir="$1"
    [[ -x "$dir/chrome-remote-desktop-host" || -x "$dir/remoting_me2me_host" ]]
}

is_valid_deb_version() {
    local ver="$1"
    [[ "$ver" =~ ^[0-9][0-9A-Za-z._~+:-]*$ ]]
}

read_installed_version() {
    if [[ ! -f "$CRD_VERSION_FILE" ]]; then
        return 0
    fi
    local raw
    raw="$(head -n 1 "$CRD_VERSION_FILE" 2>/dev/null | tr -d '\r' | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//' || true)"
    if is_valid_deb_version "$raw"; then
        printf '%s' "$raw"
    fi
}

version_lt() {
    local a="$1"
    local b="$2"
    [[ "$a" != "$b" ]] || return 1
    [[ "$(printf '%s\n%s\n' "$a" "$b" | sort -V | head -n 1)" == "$a" ]]
}

REMOTE_VERSION=""
REMOTE_FILENAME=""
REMOTE_SHA256=""
CHECK_OK=0

fetch_remote_metadata() {
    local max_time="${1:-10}"
    REMOTE_VERSION=""
    REMOTE_FILENAME=""
    REMOTE_SHA256=""
    CHECK_OK=0

    local packages_text=""
    if ! packages_text="$(curl -fsSL --connect-timeout 3 --max-time "$max_time" "$CRD_PACKAGES_URL" 2>/dev/null)"; then
        return 1
    fi

    local best_line=""
    best_line="$(printf '%s\n' "$packages_text" | awk '
        function flush() {
            if (pkg == "chrome-remote-desktop" && (arch == "" || arch == "amd64") && ver != "" && fn != "") {
                printf "%s\t%s\t%s\n", ver, fn, sha
            }
            pkg = ""; arch = ""; ver = ""; fn = ""; sha = ""
        }
        {
            sub(/\r$/, "")
            if ($0 ~ /^[[:space:]]*$/) {
                flush()
                next
            }
            if ($0 ~ /^[[:space:]]/) {
                next
            }
            idx = index($0, ":")
            if (idx == 0) {
                next
            }
            key = substr($0, 1, idx - 1)
            val = substr($0, idx + 1)
            sub(/^[[:space:]]+/, "", val)
            sub(/[[:space:]]+$/, "", val)
            if (key == "Package") {
                pkg = val
            } else if (key == "Architecture") {
                arch = val
            } else if (key == "Version") {
                ver = val
            } else if (key == "Filename") {
                fn = val
            } else if (key == "SHA256") {
                sha = val
            }
        }
        END {
            flush()
        }
    ' | sort -t$'\t' -k1,1V | tail -n 1 || true)"

    if [[ -z "$best_line" ]]; then
        return 1
    fi

    local ver fn sha
    IFS=$'\t' read -r ver fn sha <<< "$best_line"
    fn="${fn#./}"
    fn="${fn#/}"

    if ! is_valid_deb_version "$ver"; then
        return 1
    fi
    if [[ -z "$fn" || ! "$fn" =~ ^[A-Za-z0-9._/+-]+$ || "$fn" == *".."* ]]; then
        return 1
    fi
    if [[ ! "$sha" =~ ^[0-9a-fA-F]{64}$ ]]; then
        return 1
    fi

    REMOTE_VERSION="$ver"
    REMOTE_FILENAME="$fn"
    REMOTE_SHA256="${sha,,}"
    CHECK_OK=1
    return 0
}

ALREADY_INSTALLED=0
if has_crd_binaries "$CRD_OPT"; then
    ALREADY_INSTALLED=1
fi
INSTALLED_VER="$(read_installed_version)"

if [[ "$MODE_CHECK" -eq 1 || "$MODE_CHECK_ENV" -eq 1 ]]; then
    fetch_remote_metadata "${STEAMOS_CRD_CHECK_TIMEOUT:-6}" || true

    UPDATE_AVAILABLE=0
    if [[ "$ALREADY_INSTALLED" -eq 0 ]]; then
        UPDATE_AVAILABLE=1
    elif [[ "$CHECK_OK" -eq 1 ]]; then
        if [[ -z "$INSTALLED_VER" ]] || version_lt "$INSTALLED_VER" "$REMOTE_VERSION"; then
            UPDATE_AVAILABLE=1
        fi
    fi

    if [[ "$MODE_CHECK_ENV" -eq 1 ]]; then
        printf 'CRD_INSTALLED=%s\n' "$ALREADY_INSTALLED"
        printf 'CRD_INSTALLED_VERSION=%s\n' "$INSTALLED_VER"
        printf 'CRD_LATEST_VERSION=%s\n' "$REMOTE_VERSION"
        printf 'CRD_UPDATE_AVAILABLE=%s\n' "$UPDATE_AVAILABLE"
        printf 'CRD_CHECK_OK=%s\n' "$CHECK_OK"
        if [[ "$REQUIRE_ONLINE" -eq 1 && "$CHECK_OK" -eq 0 ]]; then
            exit 1
        fi
        exit 0
    fi

    if [[ "$ALREADY_INSTALLED" -eq 0 ]]; then
        echo "Installed CRD : not installed"
    elif [[ -n "$INSTALLED_VER" ]]; then
        echo "Installed CRD : v${INSTALLED_VER}"
    else
        echo "Installed CRD : installed (version untracked)"
    fi

    if [[ "$CHECK_OK" -eq 1 ]]; then
        echo "Latest CRD    : v${REMOTE_VERSION}"
        if [[ "$ALREADY_INSTALLED" -eq 0 ]]; then
            echo "Status        : Not installed (run 'steamos-crd install')"
        elif [[ -z "$INSTALLED_VER" ]]; then
            echo "Status        : Update recommended (untracked version; run 'steamos-crd update-crd')"
        elif [[ "$UPDATE_AVAILABLE" -eq 1 ]]; then
            echo "Status        : Update available (v${INSTALLED_VER} -> v${REMOTE_VERSION}; run 'steamos-crd update-crd')"
        else
            echo "Status        : Up to date (v${INSTALLED_VER})"
        fi
        exit 0
    else
        echo "Latest CRD    : unknown (failed to reach Google APT repository)"
        echo "Status        : Offline or repository unreachable"
        exit 1
    fi
fi

TMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/steamos-crd-fetch.XXXXXX")"

echo "[steamos-crd] Preparing install directory at: $INSTALL_DIR"
mkdir -p "$INSTALL_DIR/opt/google" "$INSTALL_DIR/sysroot/bin" "$INSTALL_DIR/sysroot/lib" "$INSTALL_DIR/bin"

# SteamOS omits `inetutils` (`hostname`); provide a lightweight shim inside sysroot/bin
cat > "$INSTALL_DIR/sysroot/bin/hostname" <<'EOF'
#!/usr/bin/env sh
exec uname -n
EOF
chmod +x "$INSTALL_DIR/sysroot/bin/hostname"

ensure_sysroot_for_dir() {
    local target_dir="$1"
    local fail_if_missing="$2"
    local host_bin="$target_dir/chrome-remote-desktop-host"
    if [[ ! -e "$host_bin" && -e "$target_dir/remoting_me2me_host" ]]; then
        host_bin="$target_dir/remoting_me2me_host"
    fi

    chmod +x "$host_bin" "$target_dir/start-host" "$target_dir/chrome-remote-desktop"
    [[ -f "$target_dir/libremoting_core.so" ]] && chmod +x "$target_dir/libremoting_core.so" || true

    local need_sysroot=0
    if ! command -v Xvfb >/dev/null 2>&1 && [[ ! -x "$INSTALL_DIR/sysroot/bin/Xvfb" ]]; then
        echo "[steamos-crd] Xvfb not found on host; bundling Xvfb into user sysroot..."
        need_sysroot=1
    fi

    local -a ldd_targets=("$host_bin" "$target_dir/start-host")
    [[ -f "$target_dir/libremoting_core.so" ]] && ldd_targets+=("$target_dir/libremoting_core.so")

    local missing_libs=""
    missing_libs="$(LD_LIBRARY_PATH="$target_dir:$INSTALL_DIR/sysroot/lib:${LD_LIBRARY_PATH:-}" \
        ldd "${ldd_targets[@]}" 2>/dev/null \
        | awk '/not found/ {print $1}' | sort -u || true)"

    if [[ -n "$missing_libs" ]]; then
        echo "[steamos-crd] Missing shared libraries detected:"
        echo "$missing_libs" | sed 's/^/  - /'
        need_sysroot=1
    fi

    if [[ "$need_sysroot" -eq 1 ]]; then
        if ! command -v podman >/dev/null 2>&1; then
            echo "WARNING: podman not found to bundle Xvfb/libs automatically." >&2
            echo "Please ensure Xvfb and missing libraries above are available." >&2
        else
            echo "[steamos-crd] Extracting Xvfb and XKB tools via rootless Podman (archlinux:latest)..."
            podman run --rm \
                -v "$INSTALL_DIR/sysroot:/out" \
                docker.io/library/archlinux:latest \
                bash -ec '
                    pacman -Sy --noconfirm --needed xorg-server-xvfb libxss xorg-xkbcomp xkeyboard-config xorg-setxkbmap xorg-xrandr xorg-xauth >/dev/null
                    cp -L /usr/bin/Xvfb /usr/bin/xkbcomp /usr/bin/setxkbmap /usr/bin/xrandr /usr/bin/xauth /out/bin/
                    chmod +x /out/bin/*
                    mkdir -p /out/share
                    cp -rL /usr/share/X11 /out/share/
                    for lib in $(ldd /usr/bin/Xvfb | awk "/=> \// {print \$3}"); do
                        case "$(basename "$lib")" in
                            libc.so*|libm.so*|libdl.so*|libpthread.so*|librt.so*|ld-linux*) ;;
                            *) cp -Ln "$lib" /out/lib/ || true ;;
                        esac
                    done
                    for extra in /usr/lib/libXss.so* /usr/lib/libXtst.so* /usr/lib/libXdamage.so* /usr/lib/libXrandr.so* /usr/lib/libXfixes.so*; do
                        [[ -e "$extra" ]] && cp -Ln "$extra" /out/lib/ || true
                    done
                '
        fi

        if [[ "$fail_if_missing" -eq 1 ]]; then
            missing_libs="$(LD_LIBRARY_PATH="$target_dir:$INSTALL_DIR/sysroot/lib:${LD_LIBRARY_PATH:-}" \
                ldd "${ldd_targets[@]}" 2>/dev/null \
                | awk '/not found/ {print $1}' | sort -u || true)"
            if [[ -n "$missing_libs" ]]; then
                echo "ERROR: Updated CRD binaries still have unsatisfied shared libraries:" >&2
                echo "$missing_libs" | sed 's/^/  - /' >&2
                echo "Keeping existing working CRD installation at $CRD_OPT." >&2
                return 1
            fi
        fi
    fi
    return 0
}

DO_FETCH=0
if [[ "$FORCE_FETCH" == "1" || "$ALREADY_INSTALLED" -eq 0 ]]; then
    DO_FETCH=1
    if ! fetch_remote_metadata 10; then
        if [[ "$REQUIRE_ONLINE" -eq 1 ]]; then
            echo "ERROR: Failed to query Google Chrome Remote Desktop APT repository ($CRD_PACKAGES_URL)." >&2
            exit 1
        fi
        echo "[steamos-crd] Warning: Could not query Google APT Packages index; falling back to direct .deb URL." >&2
    fi
else
    if [[ "${STEAMOS_CRD_SKIP_UPDATE_CHECK:-0}" == "1" && "$UPDATE_CRD" != "1" ]]; then
        echo "[steamos-crd] Official CRD binaries already present in $CRD_OPT (skipping update check)."
        DO_FETCH=0
    elif ! fetch_remote_metadata 10; then
        if [[ "$REQUIRE_ONLINE" -eq 1 ]]; then
            echo "ERROR: Failed to query Google Chrome Remote Desktop APT repository ($CRD_PACKAGES_URL)." >&2
            exit 1
        fi
        echo "[steamos-crd] Warning: Could not check Google APT repository for CRD updates; keeping existing CRD binaries." >&2
        DO_FETCH=0
    elif [[ -z "$INSTALLED_VER" ]] || version_lt "$INSTALLED_VER" "$REMOTE_VERSION"; then
        echo "[steamos-crd] Chrome Remote Desktop update available: ${INSTALLED_VER:-untracked} -> v${REMOTE_VERSION}"
        DO_FETCH=1
    else
        echo "[steamos-crd] Official CRD binaries already up to date (v${INSTALLED_VER})."
        DO_FETCH=0
    fi
fi

if [[ "$DO_FETCH" -eq 1 ]]; then
    DOWNLOAD_URL="$CRD_DEB_FALLBACK_URL"
    if [[ "$CHECK_OK" -eq 1 && -n "$REMOTE_FILENAME" ]]; then
        DOWNLOAD_URL="$CRD_APT_BASE_URL/$REMOTE_FILENAME"
    fi

    echo "[steamos-crd] Downloading official Chrome Remote Desktop (.deb)${REMOTE_VERSION:+ v$REMOTE_VERSION}..."
    curl -fL --retry 3 -o "$TMP_DIR/crd.deb" "$DOWNLOAD_URL"

    if [[ -n "$REMOTE_SHA256" ]]; then
        echo "[steamos-crd] Verifying SHA-256 checksum..."
        ACTUAL_SHA256="$(sha256sum "$TMP_DIR/crd.deb" | awk '{print tolower($1)}')"
        if [[ "$ACTUAL_SHA256" != "$REMOTE_SHA256" ]]; then
            echo "ERROR: SHA-256 checksum mismatch for downloaded .deb!" >&2
            echo "  Expected: $REMOTE_SHA256" >&2
            echo "  Actual  : $ACTUAL_SHA256" >&2
            exit 1
        fi
    fi

    echo "[steamos-crd] Extracting Chrome Remote Desktop binaries..."
    mkdir -p "$TMP_DIR/extracted" "$TMP_DIR/control"
    if command -v bsdtar >/dev/null 2>&1; then
        bsdtar -xf "$TMP_DIR/crd.deb" -C "$TMP_DIR"
        DATA_TAR="$(find "$TMP_DIR" -maxdepth 1 -name 'data.tar.*' | head -n 1 || true)"
        [[ -n "$DATA_TAR" ]] || { echo "ERROR: .deb archive missing data.tar.*" >&2; exit 1; }
        bsdtar -xf "$DATA_TAR" -C "$TMP_DIR/extracted"
        CONTROL_TAR="$(find "$TMP_DIR" -maxdepth 1 -name 'control.tar.*' | head -n 1 || true)"
        if [[ -n "$CONTROL_TAR" ]]; then
            bsdtar -xf "$CONTROL_TAR" -C "$TMP_DIR/control"
        fi
    elif command -v ar >/dev/null 2>&1; then
        (cd "$TMP_DIR" && ar x crd.deb)
        DATA_TAR="$(find "$TMP_DIR" -maxdepth 1 -name 'data.tar.*' | head -n 1 || true)"
        [[ -n "$DATA_TAR" ]] || { echo "ERROR: .deb archive missing data.tar.*" >&2; exit 1; }
        tar -xf "$DATA_TAR" -C "$TMP_DIR/extracted"
        CONTROL_TAR="$(find "$TMP_DIR" -maxdepth 1 -name 'control.tar.*' | head -n 1 || true)"
        if [[ -n "$CONTROL_TAR" ]]; then
            tar -xf "$CONTROL_TAR" -C "$TMP_DIR/control"
        fi
    else
        echo "ERROR: Neither bsdtar nor ar is available to unpack .deb" >&2
        exit 1
    fi

    DEB_VERSION=""
    CONTROL_FILE="$(find "$TMP_DIR/control" -maxdepth 2 -type f -name 'control' | head -n 1 || true)"
    if [[ -n "$CONTROL_FILE" ]]; then
        DEB_VERSION="$(awk '/^Version:[[:space:]]*/ {print $2; exit}' "$CONTROL_FILE" | tr -d '\r' || true)"
    fi
    if ! is_valid_deb_version "$DEB_VERSION"; then
        DEB_VERSION="$REMOTE_VERSION"
    fi

    STAGE_CRD="$TMP_DIR/extracted/opt/google/chrome-remote-desktop"
    if [[ ! -d "$STAGE_CRD" ]] || ! has_crd_binaries "$STAGE_CRD"; then
        echo "ERROR: Extracted .deb does not contain an executable Chrome Remote Desktop host binary." >&2
        exit 1
    fi

    # Validate shared libraries against the staged binaries BEFORE replacing the live installation
    ensure_sysroot_for_dir "$STAGE_CRD" "$ALREADY_INSTALLED"

    SAME_FS_STAGE="$INSTALL_DIR/opt/google/.crd-staging.$$"
    rm -rf "$SAME_FS_STAGE"
    cp -a "$STAGE_CRD" "$SAME_FS_STAGE"

    PREV_CRD="${CRD_OPT}.prev"
    rm -rf "$PREV_CRD"
    if [[ -d "$CRD_OPT" ]]; then
        mv "$CRD_OPT" "$PREV_CRD"
    fi
    if ! mv "$SAME_FS_STAGE" "$CRD_OPT"; then
        if [[ -d "$PREV_CRD" && ! -d "$CRD_OPT" ]]; then
            mv "$PREV_CRD" "$CRD_OPT"
        fi
        echo "ERROR: Failed to swap staged CRD binaries into $CRD_OPT." >&2
        exit 1
    fi
    SAME_FS_STAGE=""

    if is_valid_deb_version "$DEB_VERSION"; then
        TMP_VER_FILE="$TMP_DIR/CRD_VERSION"
        printf '%s\n' "$DEB_VERSION" > "$TMP_VER_FILE"
        cp -f "$TMP_VER_FILE" "${CRD_VERSION_FILE}.tmp.$$"
        mv -f "${CRD_VERSION_FILE}.tmp.$$" "$CRD_VERSION_FILE"
    fi
    rm -rf "$PREV_CRD"
else
    ensure_sysroot_for_dir "$CRD_OPT" 0
fi

echo "[steamos-crd] Official CRD runtime installed successfully in $INSTALL_DIR"
