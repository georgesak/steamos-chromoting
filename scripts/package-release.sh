#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
STAGE_DIR="$(mktemp -d)"
trap 'rm -rf "$STAGE_DIR"' EXIT

PKG_ROOT="$STAGE_DIR/steamos-chromoting"
mkdir -p "$PKG_ROOT/dist" "$PKG_ROOT/runtime/systemd" "$PKG_ROOT/cli" "$PKG_ROOT/scripts"

cp -f "$REPO_ROOT/README.md" "$PKG_ROOT/"
[[ -f "$REPO_ROOT/LICENSE" ]] && cp -f "$REPO_ROOT/LICENSE" "$PKG_ROOT/"
cp -f "$REPO_ROOT/Install-SteamOS-Chromoting.desktop" "$PKG_ROOT/"
cp -f "$REPO_ROOT/scripts/install.sh" "$PKG_ROOT/scripts/"
[[ -f "$REPO_ROOT/scripts/build-sysroot.sh" ]] && cp -f "$REPO_ROOT/scripts/build-sysroot.sh" "$PKG_ROOT/scripts/"
cp -f "$REPO_ROOT/cli/steamos-crd" "$PKG_ROOT/cli/"
cp -f "$REPO_ROOT/runtime/"*.sh "$PKG_ROOT/runtime/"
[[ -f "$REPO_ROOT/runtime/pam-chrome-remote-desktop" ]] && cp -f "$REPO_ROOT/runtime/pam-chrome-remote-desktop" "$PKG_ROOT/runtime/"
[[ -f "$REPO_ROOT/runtime/google-linux-signing-key.asc" ]] && cp -f "$REPO_ROOT/runtime/google-linux-signing-key.asc" "$PKG_ROOT/runtime/"
[[ -f "$REPO_ROOT/runtime/release-signing-pubkey.pem" ]] && cp -f "$REPO_ROOT/runtime/release-signing-pubkey.pem" "$PKG_ROOT/runtime/"
cp -f "$REPO_ROOT/runtime/systemd/"* "$PKG_ROOT/runtime/systemd/"

if [[ -d "$REPO_ROOT/dist/sysroot" ]]; then
    cp -a "$REPO_ROOT/dist/sysroot" "$PKG_ROOT/sysroot"
    if [[ -d "$PKG_ROOT/sysroot/bin" ]]; then
        chmod +x "$PKG_ROOT/sysroot/bin/"*
    fi
fi

if [[ -x "$REPO_ROOT/dist/steamos-crd-bridge" ]]; then
    cp -f "$REPO_ROOT/dist/steamos-crd-bridge" "$PKG_ROOT/dist/steamos-crd-bridge"
elif [[ -x "$REPO_ROOT/target/release/steamos-crd-bridge" ]]; then
    cp -f "$REPO_ROOT/target/release/steamos-crd-bridge" "$PKG_ROOT/dist/steamos-crd-bridge"
else
    echo "ERROR: Built steamos-crd-bridge binary not found in dist/ or target/release/" >&2
    exit 1
fi

chmod +x \
    "$PKG_ROOT/Install-SteamOS-Chromoting.desktop" \
    "$PKG_ROOT/scripts/"*.sh \
    "$PKG_ROOT/cli/steamos-crd" \
    "$PKG_ROOT/runtime/"*.sh \
    "$PKG_ROOT/dist/steamos-crd-bridge"

mkdir -p "$REPO_ROOT/dist"
cp -f "$REPO_ROOT/Install-SteamOS-Chromoting.desktop" "$REPO_ROOT/dist/Install-SteamOS-Chromoting.desktop"
cp -f "$REPO_ROOT/scripts/install.sh" "$REPO_ROOT/dist/install.sh"
chmod +x "$REPO_ROOT/dist/Install-SteamOS-Chromoting.desktop" "$REPO_ROOT/dist/install.sh"
tar --no-same-owner -czf "$REPO_ROOT/dist/steamos-chromoting-linux-x86_64.tar.gz" -C "$STAGE_DIR" steamos-chromoting
echo "[package] Created $REPO_ROOT/dist/steamos-chromoting-linux-x86_64.tar.gz"

# Generate SHA256SUMS for all release artifacts present in dist/
(
    cd "$REPO_ROOT/dist"
    artifacts=()
    for f in \
        steamos-chromoting-linux-x86_64.tar.gz \
        steamos-chromoting-decky.zip \
        Install-SteamOS-Chromoting.desktop \
        install.sh; do
        [[ -f "$f" ]] && artifacts+=("$f")
    done
    if [[ ${#artifacts[@]} -gt 0 ]]; then
        sha256sum "${artifacts[@]}" > SHA256SUMS
        echo "[package] Created $REPO_ROOT/dist/SHA256SUMS"
    fi
)
