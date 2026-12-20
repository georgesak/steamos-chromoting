#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
INSTALL_DIR="${STEAMOS_CRD_DIR:-$HOME/.local/share/steamos-chromoting}"
CRD_OPT="$INSTALL_DIR/opt/google/chrome-remote-desktop"
CRD_VERSION_FILE="$INSTALL_DIR/CRD_VERSION"
CRD_APT_BASE_URL="${STEAMOS_CRD_APT_BASE_URL:-https://dl.google.com/linux/chrome-remote-desktop/deb}"
CRD_APT_BASE_URL="${CRD_APT_BASE_URL%/}"
GOOGLE_APT_MASTER_FPR="EB4C1BFD4F042F6DDDCCEC917721F63BD38B4796"
GOOGLE_SIGNING_KEY_URL="https://dl.google.com/linux/linux_signing_key.pub"
ARCH_IMAGE_REF="docker.io/library/archlinux@sha256:02487d5634a88ef78f93874fa4008dfd60c20cd785cb7dccb0757b130cf49662"
ARCH_ARCHIVE_SERVER="https://archive.archlinux.org/repos/2026/12/14/\$repo/os/\$arch"

MODE_CHECK=0
MODE_CHECK_ENV=0
UPDATE_CRD="${STEAMOS_CRD_UPDATE_CRD:-0}"
FORCE_FETCH="${STEAMOS_CRD_FORCE_FETCH:-0}"
REQUIRE_ONLINE=0
ALLOW_OFFLINE_SKIP=0

for arg in "$@"; do
    case "$arg" in
        --check)              MODE_CHECK=1 ;;
        --check-env)          MODE_CHECK_ENV=1 ;;
        --update)             UPDATE_CRD=1 ;;
        --force)              FORCE_FETCH=1 ;;
        --require-online)     REQUIRE_ONLINE=1 ;;
        --allow-offline-skip) ALLOW_OFFLINE_SKIP=1 ;;
        -h|--help)
            cat <<'EOF'
Usage: fetch-crd.sh [--check|--check-env] [--update] [--force] [--require-online|--allow-offline-skip]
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
LIB_STAGE=""
META_TMP=""

cleanup() {
    if [[ -n "$META_TMP" && -d "$META_TMP" ]]; then
        rm -rf "$META_TMP"
    fi
    if [[ -n "$TMP_DIR" && -d "$TMP_DIR" ]]; then
        rm -rf "$TMP_DIR"
    fi
    if [[ -n "$SAME_FS_STAGE" && -d "$SAME_FS_STAGE" ]]; then
        rm -rf "$SAME_FS_STAGE"
    fi
    if [[ -n "$LIB_STAGE" && -d "$LIB_STAGE" ]]; then
        rm -rf "$LIB_STAGE"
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

find_google_signing_key() {
    local candidate
    for candidate in \
        "$SCRIPT_DIR/google-linux-signing-key.asc" \
        "$INSTALL_DIR/runtime/google-linux-signing-key.asc"; do
        if [[ -f "$candidate" ]]; then
            printf '%s' "$candidate"
            return 0
        fi
    done
    return 1
}

export_pinned_google_keyring() {
    local gnupghome="$1"
    local out_keyring="$2"
    local found_fpr=""
    found_fpr="$(GNUPGHOME="$gnupghome" gpg --batch --with-colons --list-keys "$GOOGLE_APT_MASTER_FPR" 2>/dev/null \
        | awk -F: '/^fpr:/ {print $10; exit}' || true)"
    if [[ "$found_fpr" != "$GOOGLE_APT_MASTER_FPR" ]]; then
        return 1
    fi
    GNUPGHOME="$gnupghome" gpg --batch --yes --output "$out_keyring" --export "$GOOGLE_APT_MASTER_FPR" >/dev/null 2>&1
}

verify_release_signature() {
    local gnupghome="$1"
    local keyring="$2"
    local sig_file="$3"
    local release_file="$4"
    local status_out=""
    local gpgv_rc=0
    if status_out="$(GNUPGHOME="$gnupghome" gpgv --keyring "$keyring" --status-fd 1 "$sig_file" "$release_file" 2>/dev/null)"; then
        gpgv_rc=0
    else
        gpgv_rc=1
    fi
    LAST_GPGV_STATUS="$status_out"
    if [[ "$gpgv_rc" -ne 0 ]]; then
        return 1
    fi
    local valid_master=""
    valid_master="$(printf '%s\n' "$status_out" | awk -v fpr="$GOOGLE_APT_MASTER_FPR" '
        $1 == "[GNUPG:]" && $2 == "VALIDSIG" && $12 == fpr { print $12; exit }
    ')"
    [[ "$valid_master" == "$GOOGLE_APT_MASTER_FPR" ]]
}

REMOTE_VERSION=""
REMOTE_FILENAME=""
REMOTE_SHA256=""
REMOTE_SIZE=""
CHECK_OK=0
LAST_GPGV_STATUS=""

# Return codes:
#   0 = verified APT metadata loaded
#   1 = cryptographic / integrity / parsing failure (ALWAYS fail closed)
#   2 = transient network / reachability failure downloading metadata
fetch_remote_metadata() {
    local max_time="${1:-10}"
    REMOTE_VERSION=""
    REMOTE_FILENAME=""
    REMOTE_SHA256=""
    REMOTE_SIZE=""
    CHECK_OK=0
    LAST_GPGV_STATUS=""

    if ! command -v gpg >/dev/null 2>&1 || ! command -v gpgv >/dev/null 2>&1; then
        echo "ERROR: 'gpg' and 'gpgv' are required to verify Google APT repository signatures." >&2
        return 1
    fi

    local key_file=""
    if ! key_file="$(find_google_signing_key)"; then
        echo "ERROR: Bundled Google APT signing key (google-linux-signing-key.asc) not found." >&2
        return 1
    fi

    if [[ -n "$META_TMP" && -d "$META_TMP" ]]; then
        rm -rf "$META_TMP"
    fi
    META_TMP="$(mktemp -d "${TMPDIR:-/tmp}/steamos-crd-meta.XXXXXX")"
    chmod 0700 "$META_TMP"
    local gnupghome="$META_TMP/gnupg"
    mkdir -p -m 0700 "$gnupghome"
    local keyring="$META_TMP/google-keyring.gpg"

    if ! GNUPGHOME="$gnupghome" gpg --batch --quiet --import "$key_file" >/dev/null 2>&1; then
        echo "ERROR: Failed to import bundled Google APT signing key." >&2
        return 1
    fi
    if ! export_pinned_google_keyring "$gnupghome" "$keyring"; then
        echo "ERROR: Bundled signing key does not contain pinned master fingerprint $GOOGLE_APT_MASTER_FPR." >&2
        return 1
    fi

    local release_url="$CRD_APT_BASE_URL/dists/stable/Release"
    local release_gpg_url="$CRD_APT_BASE_URL/dists/stable/Release.gpg"
    local packages_url="$CRD_APT_BASE_URL/dists/stable/main/binary-amd64/Packages"

    if ! curl -fsSL --connect-timeout 3 --max-time "$max_time" -o "$META_TMP/Release" "$release_url" 2>/dev/null; then
        return 2
    fi
    if ! curl -fsSL --connect-timeout 3 --max-time "$max_time" -o "$META_TMP/Release.gpg" "$release_gpg_url" 2>/dev/null; then
        return 2
    fi

    if ! verify_release_signature "$gnupghome" "$keyring" "$META_TMP/Release.gpg" "$META_TMP/Release"; then
        if printf '%s\n' "$LAST_GPGV_STATUS" | grep -q '^\[GNUPG:\] NO_PUBKEY '; then
            if curl -fsSL --connect-timeout 3 --max-time "$max_time" -o "$META_TMP/refreshed.asc" "$GOOGLE_SIGNING_KEY_URL" 2>/dev/null; then
                GNUPGHOME="$gnupghome" gpg --batch --quiet --import "$META_TMP/refreshed.asc" >/dev/null 2>&1 || true
                if ! export_pinned_google_keyring "$gnupghome" "$keyring"; then
                    echo "ERROR: Refreshed Google key failed master fingerprint check ($GOOGLE_APT_MASTER_FPR)." >&2
                    return 1
                fi
                if ! verify_release_signature "$gnupghome" "$keyring" "$META_TMP/Release.gpg" "$META_TMP/Release"; then
                    echo "ERROR: GPG signature verification failed for Google APT Release after subkey refresh." >&2
                    return 1
                fi
            else
                echo "ERROR: GPG signature verification failed (unknown signing subkey and refresh failed)." >&2
                return 1
            fi
        else
            echo "ERROR: GPG signature verification failed for Google APT Release ($release_url)." >&2
            return 1
        fi
    fi

    local expected_line=""
    expected_line="$(awk '
        { sub(/\r$/, "") }
        /^SHA256:[[:space:]]*$/ { in_sha = 1; next }
        in_sha && /^[^[:space:]]/ { in_sha = 0 }
        in_sha && $3 == "main/binary-amd64/Packages" {
            print tolower($1) "\t" $2
            exit
        }
    ' "$META_TMP/Release")"

    if [[ -z "$expected_line" ]]; then
        echo "ERROR: Signed Release file is missing SHA256 entry for main/binary-amd64/Packages." >&2
        return 1
    fi

    local expected_pkg_sha expected_pkg_size
    IFS=$'\t' read -r expected_pkg_sha expected_pkg_size <<< "$expected_line"
    if [[ ! "$expected_pkg_sha" =~ ^[0-9a-f]{64}$ || ! "$expected_pkg_size" =~ ^[0-9]+$ ]]; then
        echo "ERROR: Invalid SHA256/Size metadata for main/binary-amd64/Packages in signed Release file." >&2
        return 1
    fi

    if ! curl -fsSL --connect-timeout 3 --max-time "$max_time" -o "$META_TMP/Packages" "$packages_url" 2>/dev/null; then
        return 2
    fi

    local actual_pkg_size actual_pkg_sha
    actual_pkg_size="$(wc -c < "$META_TMP/Packages" | tr -d '[:space:]')"
    actual_pkg_sha="$(sha256sum "$META_TMP/Packages" | awk '{print tolower($1)}')"
    if [[ "$actual_pkg_size" != "$expected_pkg_size" || "$actual_pkg_sha" != "$expected_pkg_sha" ]]; then
        echo "ERROR: Packages index SHA-256/size mismatch against GPG-signed Release file!" >&2
        echo "  Expected: $expected_pkg_sha ($expected_pkg_size bytes)" >&2
        echo "  Actual  : $actual_pkg_sha ($actual_pkg_size bytes)" >&2
        return 1
    fi

    local best_line=""
    best_line="$(awk '
        function flush() {
            if (pkg == "chrome-remote-desktop" && (arch == "" || arch == "amd64") && ver != "" && fn != "") {
                printf "%s\t%s\t%s\t%s\n", ver, fn, sha, sz
            }
            pkg = ""; arch = ""; ver = ""; fn = ""; sha = ""; sz = ""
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
            } else if (key == "Size") {
                sz = val
            }
        }
        END {
            flush()
        }
    ' "$META_TMP/Packages" | sort -t$'\t' -k1,1V | tail -n 1 || true)"

    if [[ -z "$best_line" ]]; then
        echo "ERROR: Verified Packages index contains no amd64 chrome-remote-desktop stanza." >&2
        return 1
    fi

    local ver fn sha sz
    IFS=$'\t' read -r ver fn sha sz <<< "$best_line"
    fn="${fn#./}"
    fn="${fn#/}"

    if ! is_valid_deb_version "$ver"; then
        echo "ERROR: Invalid package version '$ver' in verified Packages index." >&2
        return 1
    fi
    if [[ -z "$fn" || ! "$fn" =~ ^[A-Za-z0-9._/+-]+$ || "$fn" == *".."* ]]; then
        echo "ERROR: Unsafe package filename '$fn' in verified Packages index." >&2
        return 1
    fi
    if [[ ! "$sha" =~ ^[0-9a-fA-F]{64}$ ]]; then
        echo "ERROR: Missing or invalid SHA256 digest in verified Packages index." >&2
        return 1
    fi
    if [[ ! "$sz" =~ ^[0-9]+$ ]]; then
        echo "ERROR: Missing or invalid Size field in verified Packages index." >&2
        return 1
    fi

    REMOTE_VERSION="$ver"
    REMOTE_FILENAME="$fn"
    REMOTE_SHA256="${sha,,}"
    REMOTE_SIZE="$sz"
    CHECK_OK=1
    rm -rf "$META_TMP"
    META_TMP=""
    return 0
}

ALREADY_INSTALLED=0
if has_crd_binaries "$CRD_OPT"; then
    ALREADY_INSTALLED=1
fi
INSTALLED_VER="$(read_installed_version)"

if [[ "$MODE_CHECK" -eq 1 || "$MODE_CHECK_ENV" -eq 1 ]]; then
    meta_rc=0
    fetch_remote_metadata "${STEAMOS_CRD_CHECK_TIMEOUT:-6}" || meta_rc=$?

    if [[ "$meta_rc" -eq 1 ]]; then
        if [[ "$MODE_CHECK_ENV" -eq 1 ]]; then
            printf 'CRD_INSTALLED=%s\n' "$ALREADY_INSTALLED"
            printf 'CRD_INSTALLED_VERSION=%s\n' "$INSTALLED_VER"
            printf 'CRD_LATEST_VERSION=\n'
            printf 'CRD_UPDATE_AVAILABLE=0\n'
            printf 'CRD_CHECK_OK=0\n'
        fi
        exit 1
    fi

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
        echo "Latest CRD    : v${REMOTE_VERSION} (GPG verified)"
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
        if [[ "$ALLOW_OFFLINE_SKIP" -eq 1 ]]; then
            exit 0
        fi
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

collect_ldd_targets() {
    local target_dir="$1"
    local host_bin="$2"
    LD_TARGET_LIST=("$host_bin" "$target_dir/start-host")
    [[ -f "$target_dir/libremoting_core.so" ]] && LD_TARGET_LIST+=("$target_dir/libremoting_core.so")
    if ! command -v Xvfb >/dev/null 2>&1 && [[ -x "$INSTALL_DIR/sysroot/bin/Xvfb" ]]; then
        LD_TARGET_LIST+=("$INSTALL_DIR/sysroot/bin/Xvfb")
    fi
    if ! command -v xauth >/dev/null 2>&1 && [[ -x "$INSTALL_DIR/sysroot/bin/xauth" ]]; then
        LD_TARGET_LIST+=("$INSTALL_DIR/sysroot/bin/xauth")
    fi
}

extract_pinned_sysroot_via_podman() {
    if ! command -v podman >/dev/null 2>&1; then
        echo "WARNING: podman not found to populate missing Xvfb/xauth/libs from pinned image." >&2
        return 1
    fi

    echo "[steamos-crd] Extracting Xvfb, xauth, and XKB tools via pinned rootless Podman image..."
    echo "  Image: $ARCH_IMAGE_REF"
    podman run --rm \
        -e "ARCH_ARCHIVE_SERVER=$ARCH_ARCHIVE_SERVER" \
        -e "ARCH_IMAGE_REF=$ARCH_IMAGE_REF" \
        -v "$INSTALL_DIR/sysroot:/out" \
        "$ARCH_IMAGE_REF" \
        bash -ec '
            set -euo pipefail
            printf "Server = %s\n" "$ARCH_ARCHIVE_SERVER" > /etc/pacman.d/mirrorlist
            pacman -Sy --noconfirm --needed \
                xorg-server-xvfb \
                libxss \
                libxtst \
                libxdamage \
                libxrandr \
                libxfixes \
                xorg-xkbcomp \
                xkeyboard-config \
                xorg-setxkbmap \
                xorg-xrandr \
                xorg-xauth >/dev/null

            mkdir -p /out/bin /out/share /out/bundle-lib
            for bin in Xvfb xkbcomp setxkbmap xrandr xauth; do
                cp -L "/usr/bin/$bin" "/out/bin/$bin"
                chmod 0755 "/out/bin/$bin"
            done
            cp -rL /usr/share/X11 /out/share/

            copy_lib() {
                local lib="$1"
                local base
                base="$(basename "$lib")"
                case "$base" in
                    libc.so*|libm.so*|libdl.so*|libpthread.so*|librt.so*|ld-linux*)
                        return 0
                        ;;
                esac
                [[ -e "$lib" ]] || return 0
                cp -Ln "$lib" "/out/bundle-lib/$base" || true
            }

            for bin in /out/bin/Xvfb /out/bin/xkbcomp /out/bin/setxkbmap /out/bin/xrandr /out/bin/xauth; do
                while IFS= read -r lib; do
                    [[ -n "$lib" ]] && copy_lib "$lib"
                done < <(ldd "$bin" 2>/dev/null | awk "/=> \// {print \$3}" | sort -u)
            done
            for extra in /usr/lib/libXss.so* /usr/lib/libXtst.so* /usr/lib/libXdamage.so* /usr/lib/libXrandr.so* /usr/lib/libXfixes.so*; do
                [[ -e "$extra" ]] && copy_lib "$extra"
            done
            printf "%s\n" "$ARCH_IMAGE_REF" > /out/SYSROOT_DIGEST
        '
}

reconcile_minimal_sysroot_libs() {
    local target_dir="$1"
    local host_bin="$2"
    local pool_dir="$INSTALL_DIR/sysroot/bundle-lib"
    local fallback_existing=0
    if [[ ! -d "$pool_dir" && -d "$INSTALL_DIR/sysroot/lib" ]] && find "$INSTALL_DIR/sysroot/lib" -maxdepth 1 \( -type f -o -type l \) -name '*.so*' 2>/dev/null | grep -q .; then
        mkdir -p "$pool_dir"
        cp -a "$INSTALL_DIR/sysroot/lib/"*.so* "$pool_dir/" 2>/dev/null || true
    fi
    if [[ ! -d "$pool_dir" ]]; then
        pool_dir="$INSTALL_DIR/sysroot/lib"
        fallback_existing=1
    fi

    collect_ldd_targets "$target_dir" "$host_bin"

    LIB_STAGE="$INSTALL_DIR/sysroot/.lib-staging.$$"
    rm -rf "$LIB_STAGE"
    mkdir -p "$LIB_STAGE"

    local pass missing_libs soname copied_any src_cand
    for pass in 1 2 3 4 5 6; do
        missing_libs="$(LD_LIBRARY_PATH="$target_dir:$LIB_STAGE" \
            ldd "${LD_TARGET_LIST[@]}" 2>/dev/null \
            | awk '/not found/ {print $1}' | sort -u || true)"
        if [[ -z "$missing_libs" ]]; then
            break
        fi
        copied_any=0
        while IFS= read -r soname; do
            [[ -n "$soname" ]] || continue
            [[ -e "$LIB_STAGE/$soname" ]] && continue
            src_cand=""
            if [[ -e "$pool_dir/$soname" ]]; then
                src_cand="$pool_dir/$soname"
            else
                src_cand="$(find "$pool_dir" -maxdepth 1 \( -type f -o -type l \) -name "${soname}*" 2>/dev/null | head -n 1 || true)"
            fi
            if [[ -n "$src_cand" && -e "$src_cand" ]]; then
                cp -Ln "$src_cand" "$LIB_STAGE/$soname" 2>/dev/null || true
                copied_any=1
            fi
        done <<< "$missing_libs"
        if [[ "$copied_any" -eq 0 ]]; then
            break
        fi
    done

    local prev_lib="$INSTALL_DIR/sysroot/.lib-prev.$$"
    rm -rf "$prev_lib"
    if [[ -d "$INSTALL_DIR/sysroot/lib" ]]; then
        mv "$INSTALL_DIR/sysroot/lib" "$prev_lib"
    fi
    if ! mv "$LIB_STAGE" "$INSTALL_DIR/sysroot/lib"; then
        if [[ -d "$prev_lib" && ! -d "$INSTALL_DIR/sysroot/lib" ]]; then
            mv "$prev_lib" "$INSTALL_DIR/sysroot/lib"
        fi
        echo "ERROR: Failed to swap staged sysroot libraries into $INSTALL_DIR/sysroot/lib" >&2
        return 1
    fi
    LIB_STAGE=""
    rm -rf "$prev_lib"

    if [[ "$fallback_existing" -eq 1 ]]; then
        return 0
    fi
    return 0
}

ensure_sysroot_for_dir() {
    local target_dir="$1"
    local fail_if_missing="$2"
    local host_bin="$target_dir/chrome-remote-desktop-host"
    if [[ ! -e "$host_bin" && -e "$target_dir/remoting_me2me_host" ]]; then
        host_bin="$target_dir/remoting_me2me_host"
    fi

    chmod +x "$host_bin" "$target_dir/start-host" "$target_dir/chrome-remote-desktop"
    [[ -f "$target_dir/libremoting_core.so" ]] && chmod +x "$target_dir/libremoting_core.so" || true

    local need_bundle=0
    if ! command -v Xvfb >/dev/null 2>&1 && [[ ! -x "$INSTALL_DIR/sysroot/bin/Xvfb" ]]; then
        echo "[steamos-crd] Xvfb not found on host or bundled sysroot..."
        need_bundle=1
    fi
    if ! command -v xauth >/dev/null 2>&1 && [[ ! -x "$INSTALL_DIR/sysroot/bin/xauth" ]]; then
        echo "[steamos-crd] xauth not found on host or bundled sysroot..."
        need_bundle=1
    fi

    # Stage only host-missing SONAMEs from bundle-lib (never shadow host /usr/lib)
    reconcile_minimal_sysroot_libs "$target_dir" "$host_bin"

    collect_ldd_targets "$target_dir" "$host_bin"
    local missing_libs=""
    missing_libs="$(LD_LIBRARY_PATH="$target_dir:$INSTALL_DIR/sysroot/lib" \
        ldd "${LD_TARGET_LIST[@]}" 2>/dev/null \
        | awk '/not found/ {print $1}' | sort -u || true)"

    if [[ -n "$missing_libs" ]]; then
        echo "[steamos-crd] Missing shared libraries detected:"
        echo "$missing_libs" | sed 's/^/  - /'
        need_bundle=1
    fi

    local cur_digest=""
    [[ -f "$INSTALL_DIR/sysroot/SYSROOT_DIGEST" ]] && cur_digest="$(head -n 1 "$INSTALL_DIR/sysroot/SYSROOT_DIGEST" | tr -d '\r' || true)"
    if [[ "$UPDATE_CRD" == "1" && ! -d "$INSTALL_DIR/sysroot/bundle-lib" && "$cur_digest" != "$ARCH_IMAGE_REF" ]]; then
        if ! command -v Xvfb >/dev/null 2>&1 || ! command -v xauth >/dev/null 2>&1 || [[ -n "$missing_libs" ]]; then
            need_bundle=1
        fi
    fi

    if [[ "$need_bundle" -eq 1 ]]; then
        if [[ -x "$SCRIPT_DIR/../scripts/build-sysroot.sh" ]]; then
            "$SCRIPT_DIR/../scripts/build-sysroot.sh" "$INSTALL_DIR/sysroot" || true
        else
            extract_pinned_sysroot_via_podman || true
        fi
        reconcile_minimal_sysroot_libs "$target_dir" "$host_bin"

        collect_ldd_targets "$target_dir" "$host_bin"
        missing_libs="$(LD_LIBRARY_PATH="$target_dir:$INSTALL_DIR/sysroot/lib" \
            ldd "${LD_TARGET_LIST[@]}" 2>/dev/null \
            | awk '/not found/ {print $1}' | sort -u || true)"

        if [[ "$fail_if_missing" -eq 1 && -n "$missing_libs" ]]; then
            echo "ERROR: Updated CRD binaries still have unsatisfied shared libraries:" >&2
            echo "$missing_libs" | sed 's/^/  - /' >&2
            echo "Keeping existing working CRD installation at $CRD_OPT." >&2
            return 1
        fi
    fi
    return 0
}

DO_FETCH=0
if [[ "$FORCE_FETCH" == "1" || "$ALREADY_INSTALLED" -eq 0 ]]; then
    meta_rc=0
    fetch_remote_metadata 10 || meta_rc=$?
    if [[ "$meta_rc" -eq 1 ]]; then
        exit 1
    elif [[ "$meta_rc" -eq 2 ]]; then
        echo "ERROR: Failed to reach Google Chrome Remote Desktop APT repository ($CRD_APT_BASE_URL)." >&2
        exit 1
    fi
    DO_FETCH=1
else
    if [[ "${STEAMOS_CRD_SKIP_UPDATE_CHECK:-0}" == "1" && "$UPDATE_CRD" != "1" ]]; then
        echo "[steamos-crd] Official CRD binaries already present in $CRD_OPT (skipping update check)."
        DO_FETCH=0
    else
        meta_rc=0
        fetch_remote_metadata 10 || meta_rc=$?
        if [[ "$meta_rc" -eq 1 ]]; then
            exit 1
        elif [[ "$meta_rc" -eq 2 ]]; then
            if [[ "$ALLOW_OFFLINE_SKIP" -eq 1 ]]; then
                echo "[steamos-crd] Google APT repository unreachable (offline); skipping background update check."
                exit 0
            fi
            if [[ "$REQUIRE_ONLINE" -eq 1 ]]; then
                echo "ERROR: Failed to reach Google Chrome Remote Desktop APT repository ($CRD_APT_BASE_URL)." >&2
                exit 1
            fi
            echo "[steamos-crd] Warning: Could not reach Google APT repository for CRD updates; keeping existing CRD binaries." >&2
            DO_FETCH=0
        elif [[ -z "$INSTALLED_VER" ]] || version_lt "$INSTALLED_VER" "$REMOTE_VERSION"; then
            echo "[steamos-crd] Chrome Remote Desktop update available: ${INSTALLED_VER:-untracked} -> v${REMOTE_VERSION} (GPG verified)"
            DO_FETCH=1
        else
            echo "[steamos-crd] Official CRD binaries already up to date (v${INSTALLED_VER}, GPG verified)."
            DO_FETCH=0
        fi
    fi
fi

if [[ "$DO_FETCH" -eq 1 ]]; then
    if [[ "$CHECK_OK" -ne 1 || -z "$REMOTE_FILENAME" || ! "$REMOTE_SHA256" =~ ^[0-9a-f]{64}$ || ! "$REMOTE_SIZE" =~ ^[0-9]+$ ]]; then
        echo "ERROR: Refusing to download unverified Google CRD package without GPG-signed metadata." >&2
        exit 1
    fi

    DOWNLOAD_URL="$CRD_APT_BASE_URL/$REMOTE_FILENAME"
    echo "[steamos-crd] Downloading official Chrome Remote Desktop (.deb) v${REMOTE_VERSION}..."
    curl -fL --retry 3 -o "$TMP_DIR/crd.deb" "$DOWNLOAD_URL"

    echo "[steamos-crd] Verifying .deb byte size and SHA-256 checksum..."
    ACTUAL_SIZE="$(wc -c < "$TMP_DIR/crd.deb" | tr -d '[:space:]')"
    ACTUAL_SHA256="$(sha256sum "$TMP_DIR/crd.deb" | awk '{print tolower($1)}')"
    if [[ "$ACTUAL_SIZE" != "$REMOTE_SIZE" || "$ACTUAL_SHA256" != "$REMOTE_SHA256" ]]; then
        echo "ERROR: Integrity verification failed for downloaded .deb!" >&2
        echo "  Expected: $REMOTE_SHA256 ($REMOTE_SIZE bytes)" >&2
        echo "  Actual  : $ACTUAL_SHA256 ($ACTUAL_SIZE bytes)" >&2
        exit 1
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
        tar --no-same-owner -xf "$DATA_TAR" -C "$TMP_DIR/extracted"
        CONTROL_TAR="$(find "$TMP_DIR" -maxdepth 1 -name 'control.tar.*' | head -n 1 || true)"
        if [[ -n "$CONTROL_TAR" ]]; then
            tar --no-same-owner -xf "$CONTROL_TAR" -C "$TMP_DIR/control"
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
