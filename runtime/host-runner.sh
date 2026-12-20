#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=runtime/load-settings.sh
source "$SCRIPT_DIR/load-settings.sh"
load_steamos_crd_settings

INSTALL_DIR="${STEAMOS_CRD_DIR:-$HOME/.local/share/steamos-chromoting}"
CRD_OPT="$INSTALL_DIR/opt/google/chrome-remote-desktop"
CONFIG_DIR="$HOME/.config/chrome-remote-desktop"
CRD_DISPLAY="${STEAMOS_CRD_DISPLAY:-:20}"
RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/steamos-crd"
AUDIO_FIFO="$RUNTIME_DIR/audio.fifo"
XVFB_XAUTH="${STEAMOS_CRD_XAUTHORITY:-$RUNTIME_DIR/xvfb.Xauthority}"

mkdir -p -m 0700 "$RUNTIME_DIR"
chmod 0700 "$RUNTIME_DIR"
if [[ ! -p "$AUDIO_FIFO" ]]; then
    rm -f "$AUDIO_FIFO"
    mkfifo -m 0600 "$AUDIO_FIFO"
fi

HOST_CONFIG="$(find "$CONFIG_DIR" -maxdepth 1 -name 'host#*.json' 2>/dev/null | head -n 1 || true)"
if [[ -z "$HOST_CONFIG" || ! -f "$HOST_CONFIG" ]]; then
    echo "[steamos-crd-host] No host configuration found in $CONFIG_DIR." >&2
    echo "[steamos-crd-host] Run 'steamos-crd setup --code=...' to register with Google Chrome Remote Desktop." >&2
    exit 1
fi

HOST_BIN="/opt/google/chrome-remote-desktop/chrome-remote-desktop-host"
if [[ ! -x "$CRD_OPT/chrome-remote-desktop-host" && -x "$CRD_OPT/remoting_me2me_host" ]]; then
    HOST_BIN="/opt/google/chrome-remote-desktop/remoting_me2me_host"
fi

# Wait up to 10s for Xvfb socket and Xauthority cookie to appear
DISP_NUM="${CRD_DISPLAY#:}"
DISP_NUM="${DISP_NUM%%.*}"
for _ in $(seq 1 40); do
    if [[ -S "/tmp/.X11-unix/X${DISP_NUM}" && -s "$XVFB_XAUTH" ]]; then
        break
    fi
    sleep 0.25
done

if [[ ! -s "$XVFB_XAUTH" ]]; then
    echo "[steamos-crd-host] ERROR: Xvfb Xauthority cookie missing or empty at $XVFB_XAUTH." >&2
    exit 1
fi

export XAUTHORITY="$XVFB_XAUTH"

# Ensure evdev XKB rules are active on Xvfb so X11 keycodes == evdev + 8
if command -v setxkbmap >/dev/null 2>&1 || [[ -x "$INSTALL_DIR/sysroot/bin/setxkbmap" ]]; then
    PATH="$INSTALL_DIR/sysroot/bin:$PATH" \
    LD_LIBRARY_PATH="$INSTALL_DIR/sysroot/lib:${LD_LIBRARY_PATH:-}" \
    setxkbmap -display "$CRD_DISPLAY" -rules evdev -model pc105 -layout us 2>/dev/null || true
fi

export DISPLAY="$CRD_DISPLAY"
unset WAYLAND_DISPLAY
unset SSH_CONNECTION
export GDK_BACKEND=x11
export QT_QPA_PLATFORM=xcb
export OZONE_PLATFORM=x11
export CHROME_REMOTE_DESKTOP_SESSION=1
case "${STEAMOS_CRD_AUDIO_ENABLED:-1}" in
    0|[Ff][Aa][Ll][Ss][Ee]|[Nn][Oo]|[Oo][Ff][Ff])
        unset CHROME_REMOTE_DESKTOP_AUDIO_PIPE
        ;;
    *)
        export CHROME_REMOTE_DESKTOP_AUDIO_PIPE="$AUDIO_FIFO"
        ;;
esac

EXTRA_HOST_ARGS=()
if [[ -n "${STEAMOS_CRD_EXTRA_HOST_ARGS:-}" ]]; then
    set -f
    read -r -a EXTRA_HOST_ARGS <<< "${STEAMOS_CRD_EXTRA_HOST_ARGS}"
    set +f
fi

echo "[steamos-crd-host] Launching $(basename "$HOST_BIN") on DISPLAY=$DISPLAY using $(basename "$HOST_CONFIG")..."
exec "$INSTALL_DIR/runtime/bwrap-crd.sh" \
    "$HOST_BIN" \
    --host-config=- \
    ${EXTRA_HOST_ARGS[@]+"${EXTRA_HOST_ARGS[@]}"} < "$HOST_CONFIG"
