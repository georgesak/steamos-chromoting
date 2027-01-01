# Troubleshooting SteamOS-Chromoting

## 1. OAuth Error During `steamos-crd setup`
- Headless authorization codes generated at `https://remotedesktop.google.com/headless` are **single-use** and expire after a few minutes.
- Generate a fresh Debian Linux command at `https://remotedesktop.google.com/headless` and pass the new `--code="4/0A..."` to `steamos-crd setup`.

## 2. Steam Overlay or Quick Access Menu (`...`) Missing in Gaming Mode
- `steamos-crd-bridge` automatically sets `GAMESCOPE_COMPOSITE_FORCE=1` on `:0` whenever a remote client connects so Gamescope merges overlay planes into the PipeWire capture stream.
- Use `Ctrl + Alt + S` for the **STEAM** button and `Ctrl + Alt + Q` for the **Quick Access Menu (`...`)**.

## 3. Unattended Mirroring in Desktop Mode (Wayland)
- If your SteamOS Desktop Mode uses **KDE Plasma X11** (`plasmax11.desktop`), capture works immediately with zero prompts via `XShm`.
- On **KDE Plasma 6.3+ Wayland**, `steamos-crd install` and `steamos-crd setup` install `~/.local/share/applications/io.github.georgesak.SteamOSChromoting.desktop` and pre-authorize `io.github.georgesak.SteamOSChromoting` in KDE's `kde-authorized` / `remote-desktop` permission store. `steamos-crd-bridge` registers that `app_id` via `org.freedesktop.host.portal.Registry` and opens a combined `RemoteDesktop` + `ScreenCast` portal session, so Desktop Mode mirroring starts with **zero prompts** even on first connect.
- **If KDE still prompts**: run `steamos-crd authorize-desktop` (or check `steamos-crd status`) inside your user session, then reconnect.
- **To revoke pre-authorization**: run `flatpak permission-remove kde-authorized remote-desktop io.github.georgesak.SteamOSChromoting` (or manage it under KDE System Settings → Application Permissions on Plasma 6.5+).
- **Older Plasma (< 6.3) or `xdg-desktop-portal < 1.20` fallback**: KDE's `xdg-desktop-portal-kde` displays a one-time *"Share your screen"* approval dialog on the local screen. Check **"Allow restoring on future sessions"** — `steamos-crd-bridge` caches the `restore_token` in `~/.config/steamos-chromoting/rd_portal_token` (or `portal_token` for standalone `ScreenCast`) so future sessions connect unattended.
- **Headless Wayland (no monitor connected/powered on)**: When no physical Wayland output is active (e.g., KWin reports `Placeholder-1` or all DRM connectors are `disconnected`), `steamos-crd-bridge` automatically requests a `1920x1080` virtual Wayland display from KWin via the portal (`types=VIRTUAL`) and removes it cleanly when the remote client disconnects.

## 4. Surviving SteamOS Updates
- All binaries, Bubblewrap sysroot files, credentials, and `systemd --user` units reside inside `/home/deck` (`~/.local/share/steamos-chromoting`, `~/.config/chrome-remote-desktop`, and `~/.config/systemd/user`), so SteamOS A/B root partition updates leave the entire installation intact.

## 5. Checking Logs
```bash
steamos-crd status
steamos-crd logs          # All units
steamos-crd logs bridge   # Capture & uinput bridge
steamos-crd logs host     # Official Google CRD WebRTC host
```

## 6. Updating Google Chrome Remote Desktop Binaries
- SteamOS-Chromoting tracks the installed Google `.deb` version in `~/.local/share/steamos-chromoting/CRD_VERSION` and verifies Google's official APT `Release` + `Release.gpg` signature against the bundled Google signing key (`EB4C1BFD4F042F6DDDCCEC917721F63BD38B4796`), checking `Packages` and `.deb` SHA-256 + byte sizes and staging shared-library checks before swapping binaries. It fails closed on signature or checksum failures (no unverified fallback).
- Running `steamos-crd self-update` or clicking **Update Server** in Decky checks for Google CRD host updates automatically.
- To opt into daily background security updates (`steamos-crd-update.timer`), run `steamos-crd auto-update on` (or toggle **Auto-Update Google CRD Host** in Decky Settings). Disable with `steamos-crd auto-update off`.
- To check or update only the Google CRD host binaries (without touching your Google account pairing):
  ```bash
  steamos-crd check-crd
  steamos-crd update-crd
  steamos-crd update-crd --force   # Re-download even if versions match
  ```
- If a remote client is currently connected when `steamos-crd update-crd` finishes, the active stream is preserved; run `steamos-crd restart` (or pass `--restart`) when ready to switch to the updated host binary.
