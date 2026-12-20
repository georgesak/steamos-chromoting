#!/usr/bin/env bash
set -euo pipefail

RELEASE_BASE_URL="${STEAMOS_CRD_RELEASE_BASE_URL:-https://github.com/georgesak/SteamOS-Chromoting/releases/latest/download}"
RELEASE_BASE_URL="${RELEASE_BASE_URL%/}"
RELEASE_API_URL="${STEAMOS_CRD_RELEASE_API_URL:-https://api.github.com/repos/georgesak/SteamOS-Chromoting/releases/latest}"
TARBALL_NAME="steamos-chromoting-linux-x86_64.tar.gz"
RELEASE_TARBALL_URL="$RELEASE_BASE_URL/$TARBALL_NAME"
SHA256SUMS_URL="$RELEASE_BASE_URL/SHA256SUMS"
SHA256SUMS_SIG_URL="$RELEASE_BASE_URL/SHA256SUMS.sig"
TMP_WORK_DIR=""

cleanup() {
    local rc=$?
    if [[ -n "$TMP_WORK_DIR" && -d "$TMP_WORK_DIR" ]]; then
        rm -rf "$TMP_WORK_DIR"
    fi
    if [[ "$rc" -ne 0 ]]; then
        local msg="Installation encountered an error (exit code $rc). Check the terminal output for details."
        if [[ -n "${DISPLAY:-}${WAYLAND_DISPLAY:-}" ]]; then
            if command -v kdialog >/dev/null 2>&1; then
                kdialog --title "SteamOS Chromoting Installer" --error "$msg" || true
            elif command -v zenity >/dev/null 2>&1; then
                zenity --error --no-markup --title="SteamOS Chromoting Installer" --text="$msg" --width=460 || true
            fi
        fi
        if [[ -t 1 && -r /dev/tty ]]; then
            echo ""
            read -r -p "Press Enter to close..." _ </dev/tty || true
        fi
    fi
}
trap cleanup EXIT

verify_release_tarball() {
    local tarball_path="$1"
    local work_dir="$2"
    local sums_file="$work_dir/SHA256SUMS"
    local sig_file="$work_dir/SHA256SUMS.sig"
    local pubkey="${STEAMOS_CRD_RELEASE_PUBKEY:-}"
    if [[ -z "$pubkey" && -f "$HOME/.local/share/steamos-chromoting/runtime/release-signing-pubkey.pem" ]]; then
        pubkey="$HOME/.local/share/steamos-chromoting/runtime/release-signing-pubkey.pem"
    fi

    local expected_sha=""
    if curl -fsSL --retry 3 -o "$sums_file" "$SHA256SUMS_URL" 2>/dev/null; then
        if [[ -n "$pubkey" ]]; then
            if [[ ! -f "$pubkey" ]]; then
                echo "ERROR: Configured release signing public key not found: $pubkey" >&2
                return 1
            fi
            if ! command -v openssl >/dev/null 2>&1; then
                echo "ERROR: 'openssl' is required to verify SHA256SUMS.sig." >&2
                return 1
            fi
            if ! curl -fsSL --retry 3 -o "$sig_file" "$SHA256SUMS_SIG_URL" 2>/dev/null; then
                echo "ERROR: Missing detached signature $SHA256SUMS_SIG_URL required by $pubkey." >&2
                return 1
            fi
            if ! openssl pkeyutl -verify -pubin -inkey "$pubkey" -rawin -in "$sums_file" -sigfile "$sig_file" >/dev/null 2>&1; then
                echo "ERROR: Release SHA256SUMS signature verification failed!" >&2
                return 1
            fi
        fi

        expected_sha="$(awk -v name="$TARBALL_NAME" '
            {
                sub(/\r$/, "")
                f = $2
                sub(/^\*/, "", f)
                if (f == name) { print tolower($1); exit }
            }
        ' "$sums_file")"
    elif [[ -n "$pubkey" ]]; then
        echo "ERROR: Could not download $SHA256SUMS_URL required for signature verification." >&2
        return 1
    elif command -v python3 >/dev/null 2>&1; then
        # Compatibility fallback for releases published before SHA256SUMS existed (e.g. v0.4.9)
        expected_sha="$(curl -fsSL --retry 3 "$RELEASE_API_URL" 2>/dev/null | python3 - "$TARBALL_NAME" <<'PY' || true
import json
import sys

target = sys.argv[1]
data = json.load(sys.stdin)
for asset in data.get("assets", []):
    if asset.get("name") == target:
        digest = str(asset.get("digest") or "")
        if digest.lower().startswith("sha256:"):
            print(digest.split(":", 1)[1].strip().lower())
            break
PY
)"
    fi

    if [[ ! "$expected_sha" =~ ^[0-9a-f]{64}$ ]]; then
        echo "ERROR: Could not obtain a valid SHA-256 digest for $TARBALL_NAME (refusing unverified archive)." >&2
        return 1
    fi

    local actual_sha
    actual_sha="$(sha256sum "$tarball_path" | awk '{print tolower($1)}')"
    if [[ "$actual_sha" != "$expected_sha" ]]; then
        echo "ERROR: SHA-256 mismatch for $TARBALL_NAME!" >&2
        echo "  Expected: $expected_sha" >&2
        echo "  Actual  : $actual_sha" >&2
        return 1
    fi
    echo "[installer] Verified SHA-256 checksum for $TARBALL_NAME."
}

validate_tar_entries() {
    local tarball_path="$1"
    local entry
    local count=0
    while IFS= read -r entry; do
        count=$((count + 1))
        if [[ "$entry" == /* || "$entry" == ".." || "$entry" == "../"* || "$entry" == *"/../"* || "$entry" == *"/.." ]]; then
            echo "ERROR: Refusing archive with unsafe path entry: $entry" >&2
            return 1
        fi
        case "$entry" in
            steamos-chromoting|steamos-chromoting/*) ;;
            *)
                echo "ERROR: Refusing archive with unexpected top-level entry: $entry" >&2
                return 1
                ;;
        esac
    done < <(tar -tzf "$tarball_path")

    if [[ "$count" -eq 0 ]]; then
        echo "ERROR: Release archive is empty." >&2
        return 1
    fi
}

echo "=== SteamOS-Chromoting Installer ==="

if [[ "$(id -u)" -eq 0 ]]; then
    echo "ERROR: Do not run the SteamOS-Chromoting installer as root or with sudo." >&2
    echo "SteamOS-Chromoting installs rootless under your normal user (e.g., 'deck')." >&2
    echo "Re-run without sudo:" >&2
    echo "  curl -fsSL https://github.com/georgesak/SteamOS-Chromoting/releases/latest/download/install.sh | bash" >&2
    exit 1
fi

# If executed from a local release folder or built repo, install directly from local files
if [[ -n "${BASH_SOURCE[0]:-}" && -f "${BASH_SOURCE[0]}" ]]; then
    SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
    LOCAL_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
    if [[ -f "$LOCAL_ROOT/cli/steamos-crd" && ( -x "$LOCAL_ROOT/dist/steamos-crd-bridge" || -x "$LOCAL_ROOT/target/release/steamos-crd-bridge" ) ]]; then
        echo "[installer] Found local SteamOS-Chromoting package at $LOCAL_ROOT"
        chmod +x "$LOCAL_ROOT/cli/steamos-crd"
        "$LOCAL_ROOT/cli/steamos-crd" gui-install
        exit 0
    fi
fi

TMP_WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/steamos-crd-installer.XXXXXX")"

echo "[installer] Downloading latest SteamOS-Chromoting release from GitHub..."
curl -fL --retry 3 -o "$TMP_WORK_DIR/$TARBALL_NAME" "$RELEASE_TARBALL_URL"

verify_release_tarball "$TMP_WORK_DIR/$TARBALL_NAME" "$TMP_WORK_DIR"
validate_tar_entries "$TMP_WORK_DIR/$TARBALL_NAME"

echo "[installer] Extracting release package..."
tar --no-same-owner -xzf "$TMP_WORK_DIR/$TARBALL_NAME" -C "$TMP_WORK_DIR"

PKG_DIR="$TMP_WORK_DIR/steamos-chromoting"
chmod +x "$PKG_DIR/cli/steamos-crd" "$PKG_DIR/runtime/"*.sh "$PKG_DIR/dist/steamos-crd-bridge"

"$PKG_DIR/cli/steamos-crd" gui-install
