# SteamOS-Chromoting

A rootless, SteamOS-update-persistent **Chrome Remote Desktop** host that works seamlessly across **both Gaming Mode (Gamescope)** and **Desktop Mode (KDE Plasma X11 & Wayland)** — including live mode switches without dropping your remote connection.

## Highlights

- **Works with Official Chrome Remote Desktop Clients**: Uses Google's official `remoting_me2me_host` and `start-host` binaries inside a lightweight, rootless **Bubblewrap (`bwrap`)** user namespace so `remotedesktop.google.com` and mobile apps work out of the box.
- **Survives Gaming ↔ Desktop Mode Transitions**: Runs `remoting_me2me_host` against a persistent virtual display (`Xvfb :20`) fed by `steamos-crd-bridge` (Rust), keeping WebRTC alive while SteamOS tears down and restarts Gamescope or KDE Plasma.
- **Universal Video & Input**:
  - **Gaming Mode**: Captures Gamescope's native PipeWire stream (`media.name = "gamescope"`) with zero portal prompts.
  - **Desktop Mode**: Captures Plasma X11 via `XShm`/`XDamage` and Plasma 6.3+ Wayland zero-prompt via `RemoteDesktop`+`ScreenCast` (`kde-authorized` pre-authorization + `restore_token` fallback, including automatic `1920×1080` virtual KWin outputs on headless PCs).
  - **Input**: Translates X11 events into kernel `/dev/uinput` (unprivileged via SteamOS `uaccess` rules) for mouse, keyboard, and **STEAM** / **QAM (`...`)** hardware button chords.
  - **Clipboard**: Bidirectional UTF-8 clipboard sync across Gamescope Xwayland displays (`:0` & `:1`), KDE Plasma X11, and KDE Plasma Wayland (`org.kde.klipper`).
  - **Audio**: Streams `@DEFAULT_MONITOR@` (`48kHz s16le`) across both modes without muting or hijacking Steam Deck speakers.
- **100% Rootless & Update-Resilient**: Everything lives under `~/.local/share/steamos-chromoting` and `~/.config/systemd/user/` — untouched by SteamOS A/B rootfs updates.

## Quick Start (on SteamOS)

### Option 1: One-Click Desktop Installer (Recommended)

1. Switch your Steam Deck to **Desktop Mode**.
2. Download **[`Install-SteamOS-Chromoting.desktop`](https://github.com/georgesak/SteamOS-Chromoting/releases/latest/download/Install-SteamOS-Chromoting.desktop)** (or extract the release archive) and **double-click** it.
3. Follow the guided setup wizard:
   - Opens `https://remotedesktop.google.com/headless` in your browser so you can click **Begin → Next → Authorize** and copy the **Debian Linux** command.
   - Paste the copied command directly into the setup dialog, pick a device name, and choose your **6+ digit PIN**.
4. Manage, re-pair, view logs, update, or uninstall anytime from the KDE Application Launcher under **SteamOS Chromoting**.

### Option 2: Decky Loader Plugin (Gaming Mode)

1. Install **[Decky Loader](https://decky.xyz)** if you haven't already, then enable **Developer Mode** in Decky Settings.
2. Under **Developer → Install Plugin from URL** (or **Install Plugin from ZIP File**), install:
   `https://github.com/georgesak/SteamOS-Chromoting/releases/latest/download/steamos-chromoting-decky.zip`
   *(or run `./scripts/install-decky-plugin.sh` from a local clone).*
3. Open the **Quick Access Menu (`...`) → SteamOS Chromoting**:
   - **One-Click Server Install**: If the server isn't installed yet, click **Install Server** directly inside Decky to download and set up the rootless runtime automatically.
   - **Account Pairing & PIN**: Open Google's Headless Auth page, paste the authorization snippet from your clipboard, set or change your **6+ digit PIN**, and rename your Steam Deck anytime.
   - **Live Settings**: Configure **Start on Boot**, **Display Resolution** (`1280×800` native, `1080p`, `1200p`, `1440p`), **Max Frame Rate** (`15`–`60 FPS`), **Remote Audio**, **Clipboard Sync**, **Gaming Mode Shortcuts**, **Steam Overlay Capture**, and view live service logs.

### Option 3: Terminal / CLI

```bash
# One-line installer (downloads latest release + launches setup wizard):
curl -fsSL https://github.com/georgesak/SteamOS-Chromoting/releases/latest/download/install.sh | bash
```

```bash
# Or manual CLI steps from a release archive:
./cli/steamos-crd install
./cli/steamos-crd setup --code="4/0A..." --pin=123456
./cli/steamos-crd status

# Check or update Google's Chrome Remote Desktop host binaries (.deb):
steamos-crd check-crd
steamos-crd update-crd
# Opt-in daily GPG-verified Google CRD security update timer:
steamos-crd auto-update on
```

`steamos-crd self-update` and Decky's **Update Server** button also verify release `SHA256SUMS` (and optional Ed25519 signature when configured) and automatically check Google's GPG-signed APT repository (`Release`/`Release.gpg`) to pull newer Chrome Remote Desktop `.deb` packages when available.

## Keyboard Chords in Gaming Mode

| Shortcut | Action |
| :--- | :--- |
| `Ctrl + Alt + S` | Press **STEAM** button (opens Steam menu / overlay) |
| `Ctrl + Alt + Q` | Press **Quick Access Menu (`...`)** button |

## License

Released under the [MIT License](LICENSE).
