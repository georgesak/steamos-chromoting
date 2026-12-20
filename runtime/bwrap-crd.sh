#!/usr/bin/env bash
set -euo pipefail

INSTALL_DIR="${STEAMOS_CRD_DIR:-$HOME/.local/share/steamos-chromoting}"
CRD_OPT="$INSTALL_DIR/opt/google/chrome-remote-desktop"
CONFIG_DIR="$HOME/.config/chrome-remote-desktop"

if [[ ! -x "$CRD_OPT/chrome-remote-desktop-host" && ! -x "$CRD_OPT/remoting_me2me_host" ]]; then
    echo "ERROR: CRD runtime not installed at $CRD_OPT. Run 'steamos-crd install' first." >&2
    exit 1
fi

mkdir -p -m 0700 "$CONFIG_DIR"
chmod 0700 "$CONFIG_DIR"

UID_NUM="$(id -u)"
HOST_XDG_RUNTIME="${XDG_RUNTIME_DIR:-/run/user/$UID_NUM}"
CRD_RUNTIME_DIR="$HOST_XDG_RUNTIME/steamos-crd"

BWRAP_ARGS=(
    --ro-bind / /
    --dev /dev
    --proc /proc
    --unshare-pid
    --die-with-parent
)

# Avoid detaching controlling TTY when interactive CLI setup prompts via /dev/tty
if [[ ! -t 0 ]]; then
    BWRAP_ARGS+=(--new-session)
fi

# Mask mutable/sensitive trees (necessary because --ro-bind / / is recursive)
BWRAP_ARGS+=(--perms 1777 --tmpfs /tmp)
[[ -d /var/tmp ]] && BWRAP_ARGS+=(--perms 1777 --tmpfs /var/tmp)
BWRAP_ARGS+=(--perms 0755 --tmpfs /run)
[[ -d /root ]] && BWRAP_ARGS+=(--perms 0700 --tmpfs /root)
[[ -d /home ]] && BWRAP_ARGS+=(--perms 0755 --tmpfs /home)

# Provide an isolated 0700 tmpfs $HOME and bind only ~/.config/chrome-remote-desktop (RW)
case "$HOME" in
    /home/*|/tmp/*|/var/tmp/*|/run/*|/root/*)
        BWRAP_ARGS+=(--perms 0700 --dir "$HOME")
        ;;
    *)
        BWRAP_ARGS+=(--perms 0700 --tmpfs "$HOME")
        ;;
esac
BWRAP_ARGS+=(
    --perms 0700 --dir "$HOME/.config"
    --bind "$CONFIG_DIR" "$CONFIG_DIR"
)

# Expose bundled Xvfb/XKB/shared-library sysroot read-only
if [[ -d "$INSTALL_DIR/sysroot" ]]; then
    BWRAP_ARGS+=(--ro-bind "$INSTALL_DIR/sysroot" "$INSTALL_DIR/sysroot")
fi

# Expose only the single target Xvfb X11 socket (hiding :0 and :1 Xwayland sockets)
BWRAP_ARGS+=(--perms 1777 --dir /tmp/.X11-unix)
if [[ "${DISPLAY:-}" == :* ]]; then
    DISP_NUM="${DISPLAY#:}"
    DISP_NUM="${DISP_NUM%%.*}"
    if [[ "$DISP_NUM" =~ ^[0-9]+$ && -S "/tmp/.X11-unix/X${DISP_NUM}" ]]; then
        BWRAP_ARGS+=(--ro-bind "/tmp/.X11-unix/X${DISP_NUM}" "/tmp/.X11-unix/X${DISP_NUM}")
    fi
fi

# Expose DNS resolver files/sockets under /run read-only
[[ -d /run/systemd/resolve ]] && BWRAP_ARGS+=(--ro-bind /run/systemd/resolve /run/systemd/resolve)
[[ -d /run/NetworkManager ]] && BWRAP_ARGS+=(--ro-bind /run/NetworkManager /run/NetworkManager)
[[ -d /run/nscd ]] && BWRAP_ARGS+=(--ro-bind /run/nscd /run/nscd)

REAL_RESOLV="$(readlink -f /etc/resolv.conf 2>/dev/null || true)"
if [[ -n "$REAL_RESOLV" && -f "$REAL_RESOLV" ]]; then
    case "$REAL_RESOLV" in
        /run/systemd/resolve/*|/run/NetworkManager/*|/run/nscd/*)
            ;;
        /run/*)
            BWRAP_ARGS+=(--ro-bind "$REAL_RESOLV" "$REAL_RESOLV")
            ;;
    esac
fi

# Expose only private CRD runtime artifacts (audio FIFO and Xvfb Xauthority cookie)
BWRAP_ARGS+=(--perms 0700 --dir "/run/user/$UID_NUM")
if [[ "$HOST_XDG_RUNTIME" != "/run/user/$UID_NUM" && "$HOST_XDG_RUNTIME" == /run/* ]]; then
    BWRAP_ARGS+=(--perms 0700 --dir "$HOST_XDG_RUNTIME")
fi
BWRAP_ARGS+=(--perms 0700 --dir "$CRD_RUNTIME_DIR")

if [[ -n "${CHROME_REMOTE_DESKTOP_AUDIO_PIPE:-}" && -p "${CHROME_REMOTE_DESKTOP_AUDIO_PIPE}" ]]; then
    BWRAP_ARGS+=(--bind "$CHROME_REMOTE_DESKTOP_AUDIO_PIPE" "$CHROME_REMOTE_DESKTOP_AUDIO_PIPE")
fi
if [[ -n "${XAUTHORITY:-}" && -f "${XAUTHORITY}" ]]; then
    BWRAP_ARGS+=(--ro-bind "$XAUTHORITY" "$XAUTHORITY")
fi

# Preserve existing /opt entries if present on SteamOS
BWRAP_ARGS+=(--tmpfs /opt)
for entry in /opt/*; do
    if [[ -e "$entry" && "$(basename "$entry")" != "google" ]]; then
        BWRAP_ARGS+=(--ro-bind "$entry" "$entry")
    fi
done

if [[ -d /opt/google ]]; then
    for gentry in /opt/google/*; do
        if [[ -e "$gentry" && "$(basename "$gentry")" != "chrome-remote-desktop" ]]; then
            BWRAP_ARGS+=(--ro-bind "$gentry" "$gentry")
        fi
    done
fi

PAM_CRD_FILE="$INSTALL_DIR/runtime/pam-chrome-remote-desktop"
if [[ ! -f "$PAM_CRD_FILE" ]]; then
    mkdir -p "$INSTALL_DIR/runtime"
    cat > "$PAM_CRD_FILE" <<'EOF'
#%PAM-1.0
auth      required  pam_permit.so
account   required  pam_permit.so
password  required  pam_permit.so
session   required  pam_permit.so
EOF
fi

# Overlay /etc/pam.d/chrome-remote-desktop inside the rootless container so PAM account check
# doesn't fall back to SteamOS's /etc/pam.d/other (pam_deny.so).
if [[ -d /etc/pam.d ]]; then
    BWRAP_ARGS+=(--tmpfs /etc/pam.d)
    for pentry in /etc/pam.d/*; do
        if [[ -e "$pentry" && "$(basename "$pentry")" != "chrome-remote-desktop" ]]; then
            BWRAP_ARGS+=(--ro-bind "$pentry" "$pentry")
        fi
    done
    BWRAP_ARGS+=(--ro-bind "$PAM_CRD_FILE" /etc/pam.d/chrome-remote-desktop)
fi

BWRAP_ARGS+=(
    --ro-bind "$CRD_OPT" /opt/google/chrome-remote-desktop
    --ro-bind "$INSTALL_DIR/runtime/crd-controller-shim.sh" /opt/google/chrome-remote-desktop/chrome-remote-desktop
    --unsetenv WAYLAND_DISPLAY
    --unsetenv DBUS_SESSION_BUS_ADDRESS
    --unsetenv SSH_AUTH_SOCK
    --unsetenv GPG_AGENT_INFO
    --setenv XDG_RUNTIME_DIR "$HOST_XDG_RUNTIME"
    --setenv GDK_BACKEND x11
    --setenv PATH "$INSTALL_DIR/sysroot/bin:/usr/local/bin:/usr/bin:/bin"
    --setenv LD_LIBRARY_PATH "$INSTALL_DIR/sysroot/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
)

if [[ -z "${DISPLAY:-}" ]]; then
    BWRAP_ARGS+=(--unsetenv XAUTHORITY)
fi

exec bwrap "${BWRAP_ARGS[@]}" "$@"
