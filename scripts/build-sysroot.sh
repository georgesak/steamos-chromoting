#!/usr/bin/env bash
set -euo pipefail

# Builds a reproducible Xvfb/XKB/xauth sysroot from a digest-pinned Arch Linux
# container image and matching Arch Linux Archive snapshot.
OUT_DIR="${1:-}"
if [[ -z "$OUT_DIR" ]]; then
    echo "Usage: $0 <output-sysroot-dir>" >&2
    exit 1
fi

ARCH_IMAGE="docker.io/library/archlinux@sha256:02487d5634a88ef78f93874fa4008dfd60c20cd785cb7dccb0757b130cf49662"
ARCH_ARCHIVE_SERVER="https://archive.archlinux.org/repos/2026/12/14/\$repo/os/\$arch"

CONTAINER_CLI=""
if command -v docker >/dev/null 2>&1; then
    CONTAINER_CLI="docker"
elif command -v podman >/dev/null 2>&1; then
    CONTAINER_CLI="podman"
else
    echo "ERROR: Neither docker nor podman is available to build sysroot." >&2
    exit 1
fi

mkdir -p "$OUT_DIR"
OUT_ABS="$(cd "$OUT_DIR" && pwd)"

echo "[build-sysroot] Extracting Xvfb, xauth, and XKB tools via $CONTAINER_CLI ($ARCH_IMAGE)..."
"$CONTAINER_CLI" run --rm \
    -e "ARCH_ARCHIVE_SERVER=$ARCH_ARCHIVE_SERVER" \
    -e "ARCH_IMAGE=$ARCH_IMAGE" \
    -e "CONTAINER_CLI=$CONTAINER_CLI" \
    -e "HOST_UID=$(id -u)" \
    -e "HOST_GID=$(id -g)" \
    -v "$OUT_ABS:/out" \
    "$ARCH_IMAGE" \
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

        rm -rf /out/bin /out/share /out/bundle-lib
        mkdir -p /out/bin /out/share /out/bundle-lib

        for bin in Xvfb xkbcomp setxkbmap xrandr xauth; do
            cp -L "/usr/bin/$bin" "/out/bin/$bin"
            chmod 0755 "/out/bin/$bin"
        done

        cat > /out/bin/hostname <<'\''SHIM'\''
#!/usr/bin/env sh
exec uname -n
SHIM
        chmod 0755 /out/bin/hostname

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

        printf "%s\n" "$ARCH_IMAGE" > /out/SYSROOT_DIGEST

        if [[ "$CONTAINER_CLI" == "docker" && "$HOST_UID" != "0" ]]; then
            chown -R "$HOST_UID:$HOST_GID" /out
        fi
    '

echo "[build-sysroot] Sysroot built at $OUT_ABS"
