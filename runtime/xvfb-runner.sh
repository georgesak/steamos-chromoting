#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=runtime/load-settings.sh
source "$SCRIPT_DIR/load-settings.sh"
load_steamos_crd_settings

INSTALL_DIR="${STEAMOS_CRD_DIR:-$HOME/.local/share/steamos-chromoting}"
CRD_DISPLAY="${STEAMOS_CRD_DISPLAY:-:20}"
CRD_RES="${STEAMOS_CRD_RESOLUTION:-1920x1080x24}"
RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/steamos-crd"
XVFB_XAUTH="${STEAMOS_CRD_XAUTHORITY:-$RUNTIME_DIR/xvfb.Xauthority}"

export PATH="$INSTALL_DIR/sysroot/bin:$PATH"
export LD_LIBRARY_PATH="$INSTALL_DIR/sysroot/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"

XVFB_BIN="$(command -v Xvfb || true)"
if [[ -z "$XVFB_BIN" ]]; then
    echo "ERROR: Xvfb binary not found in PATH or $INSTALL_DIR/sysroot/bin" >&2
    exit 1
fi

EXTRA_XKB_ARGS=()
if [[ -d "$INSTALL_DIR/sysroot/share/X11/xkb" && ! -d /usr/share/X11/xkb ]]; then
    EXTRA_XKB_ARGS+=(-xkbdir "$INSTALL_DIR/sysroot/share/X11/xkb")
fi

# Clean stale lock if previous Xvfb died uncleanly
DISP_NUM="${CRD_DISPLAY#:}"
DISP_NUM="${DISP_NUM%%.*}"
if [[ ! "$DISP_NUM" =~ ^[0-9]+$ ]]; then
    echo "ERROR: Invalid STEAMOS_CRD_DISPLAY value: $CRD_DISPLAY" >&2
    exit 1
fi

LOCK_FILE="/tmp/.X${DISP_NUM}-lock"
if [[ -f "$LOCK_FILE" ]]; then
    LOCK_PID="$(tr -d '[:space:]' < "$LOCK_FILE" || true)"
    if [[ -n "$LOCK_PID" ]] && ! kill -0 "$LOCK_PID" 2>/dev/null; then
        rm -f "$LOCK_FILE" "/tmp/.X11-unix/X${DISP_NUM}"
    fi
fi

# Create private runtime directory and fresh MIT-MAGIC-COOKIE-1 Xauthority file
XAUTH_DIR="$(dirname "$XVFB_XAUTH")"
mkdir -p -m 0700 "$RUNTIME_DIR" "$XAUTH_DIR"
chmod 0700 "$RUNTIME_DIR"

COOKIE="$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')"
if [[ ! "$COOKIE" =~ ^[0-9a-f]{32}$ ]]; then
    echo "ERROR: Failed to generate 128-bit MIT-MAGIC-COOKIE-1 for Xvfb" >&2
    exit 1
fi

TMP_XAUTH="$XAUTH_DIR/.xvfb.Xauthority.$$"
cleanup_tmp_xauth() {
    rm -f "$TMP_XAUTH"
}
trap cleanup_tmp_xauth EXIT

(umask 0077 && : > "$TMP_XAUTH")
chmod 0600 "$TMP_XAUTH"

if command -v xauth >/dev/null 2>&1; then
    xauth -f "$TMP_XAUTH" add "$CRD_DISPLAY" MIT-MAGIC-COOKIE-1 "$COOKIE"
    DISP_HEX="$(printf '%s' "$DISP_NUM" | od -An -tx1 | tr -d ' \n')"
    DISP_LEN_HEX="$(printf '%04x' "${#DISP_NUM}")"
    printf 'ffff 0000 %s %s 0012 4d49542d4d414749432d434f4f4b49452d31 0010 %s\n' \
        "$DISP_LEN_HEX" "$DISP_HEX" "$COOKIE" | xauth -f "$TMP_XAUTH" nmerge -
elif command -v python3 >/dev/null 2>&1; then
    python3 - "$TMP_XAUTH" "$DISP_NUM" "$COOKIE" <<'PY'
import socket
import struct
import sys

out_path, disp_num, cookie_hex = sys.argv[1], sys.argv[2], sys.argv[3]
name = b"MIT-MAGIC-COOKIE-1"
data = bytes.fromhex(cookie_hex)
disp = disp_num.encode("ascii")
host = socket.gethostname().encode("utf-8", errors="replace")

def encode_entry(family: int, addr: bytes) -> bytes:
    return (
        struct.pack(">H", family)
        + struct.pack(">H", len(addr)) + addr
        + struct.pack(">H", len(disp)) + disp
        + struct.pack(">H", len(name)) + name
        + struct.pack(">H", len(data)) + data
    )

with open(out_path, "wb") as f:
    f.write(encode_entry(0x0100, host))
    f.write(encode_entry(0xFFFF, b""))
PY
else
    echo "ERROR: Neither xauth nor python3 found to generate Xvfb Xauthority cookie" >&2
    exit 1
fi

chmod 0600 "$TMP_XAUTH"
mv -f "$TMP_XAUTH" "$XVFB_XAUTH"
trap - EXIT

echo "[steamos-crd-xvfb] Starting Xvfb on $CRD_DISPLAY ($CRD_RES) with Xauthority..."
exec "$XVFB_BIN" "$CRD_DISPLAY" \
    -auth "$XVFB_XAUTH" \
    -screen 0 "$CRD_RES" \
    -nolisten tcp \
    -noreset \
    +extension RANDR \
    +extension DAMAGE \
    +extension MIT-SHM \
    +extension XTEST \
    +extension XFIXES \
    "${EXTRA_XKB_ARGS[@]}"
