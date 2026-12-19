use std::collections::HashMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use evdev::uinput::{VirtualDevice, VirtualDeviceBuilder};
use evdev::{
    AbsInfo, AttributeSet, EventType, InputEvent, AbsoluteAxisType, Key, PropType,
    RelativeAxisType, UinputAbsSetup,
};
use tracing::{debug, info, warn};
use x11rb::connection::Connection;
use x11rb::errors::ReplyError;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt as _, Window, BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT,
    KEY_PRESS_EVENT, KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT,
};
use x11rb::protocol::xtest;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::session_detector::SessionMode;

pub struct UinputInjector {
    pointer: VirtualDevice,
    rel_pointer: VirtualDevice,
    keyboard: VirtualDevice,
    in_gaming_mode: bool,
    gamescope_ptr: Option<GamescopePointer>,
    gamescope_ei_warned: bool,
    output_size: Option<(u32, u32)>,
    last_rel_px: Option<(f64, f64)>,
    ctrl_l: bool,
    ctrl_r: bool,
    alt_l: bool,
    alt_r: bool,
    shift_l: bool,
    shift_r: bool,
    synth_shift_key: Option<u16>,
    held_keys: [bool; 256],
    held_gs_buttons: u16,
    held_rel_buttons: u16,
    held_abs_buttons: u16,
}

impl UinputInjector {
    pub fn new() -> Result<Self> {
        // 1. Virtual absolute pointer (0..32767) for Desktop Mode (KDE X11 / Wayland).
        //    Note: Gamescope's DRM/libinput backend only hooks `events.motion` (relative) on
        //    WLR_INPUT_DEVICE_POINTER devices and ignores `events.motion_absolute`, so Gaming Mode
        //    routes pointer events through Gamescope Xwayland XTest/libei (or `rel_pointer`).
        let mut ptr_buttons = AttributeSet::<Key>::new();
        ptr_buttons.insert(Key::BTN_LEFT);
        ptr_buttons.insert(Key::BTN_RIGHT);
        ptr_buttons.insert(Key::BTN_MIDDLE);
        ptr_buttons.insert(Key::BTN_SIDE);
        ptr_buttons.insert(Key::BTN_EXTRA);

        let mut ptr_rels = AttributeSet::<RelativeAxisType>::new();
        ptr_rels.insert(RelativeAxisType::REL_WHEEL);
        ptr_rels.insert(RelativeAxisType::REL_HWHEEL);

        let mut ptr_props = AttributeSet::<PropType>::new();
        ptr_props.insert(PropType::POINTER);

        let abs_setup = AbsInfo::new(16384, 0, 32767, 0, 0, 1);
        let abs_x = UinputAbsSetup::new(AbsoluteAxisType::ABS_X, abs_setup);
        let abs_y = UinputAbsSetup::new(AbsoluteAxisType::ABS_Y, abs_setup);

        let pointer = VirtualDeviceBuilder::new()
            .context("Failed to open /dev/uinput for virtual pointer")?
            .name("SteamOS-CRD Virtual Pointer")
            .with_properties(&ptr_props)?
            .with_keys(&ptr_buttons)?
            .with_relative_axes(&ptr_rels)?
            .with_absolute_axis(&abs_x)?
            .with_absolute_axis(&abs_y)?
            .build()
            .context("Failed to build virtual pointer uinput device")?;

        // 2. Separate relative-only virtual pointer for Gaming Mode fallback when Gamescope
        //    XTest/libei is unavailable. Kept strictly separate from `pointer` so libinput
        //    classification of the Desktop absolute pointer is unaffected.
        let mut rel_axes = AttributeSet::<RelativeAxisType>::new();
        rel_axes.insert(RelativeAxisType::REL_X);
        rel_axes.insert(RelativeAxisType::REL_Y);
        rel_axes.insert(RelativeAxisType::REL_WHEEL);
        rel_axes.insert(RelativeAxisType::REL_HWHEEL);

        let rel_pointer = VirtualDeviceBuilder::new()
            .context("Failed to open /dev/uinput for virtual relative pointer")?
            .name("SteamOS-CRD Relative Pointer")
            .with_keys(&ptr_buttons)?
            .with_relative_axes(&rel_axes)?
            .build()
            .context("Failed to build virtual relative pointer uinput device")?;

        // 3. Virtual keyboard supporting all standard evdev keycodes (1..=248).
        let mut kbd_keys = AttributeSet::<Key>::new();
        for code in 1u16..=248u16 {
            kbd_keys.insert(Key::new(code));
        }

        let keyboard = VirtualDeviceBuilder::new()
            .context("Failed to open /dev/uinput for virtual keyboard")?
            .name("SteamOS-CRD Virtual Keyboard")
            .with_keys(&kbd_keys)?
            .build()
            .context("Failed to build virtual keyboard uinput device")?;

        info!("Initialized /dev/uinput virtual pointers and keyboard");

        Ok(Self {
            pointer,
            rel_pointer,
            keyboard,
            in_gaming_mode: false,
            gamescope_ptr: None,
            gamescope_ei_warned: false,
            output_size: None,
            last_rel_px: None,
            ctrl_l: false,
            ctrl_r: false,
            alt_l: false,
            alt_r: false,
            shift_l: false,
            shift_r: false,
            synth_shift_key: None,
            held_keys: [false; 256],
            held_gs_buttons: 0,
            held_rel_buttons: 0,
            held_abs_buttons: 0,
        })
    }

    pub fn set_output_size(&mut self, size: Option<(u32, u32)>) {
        self.output_size = size;
    }

    /// Maintains the Gaming Mode pointer backend (XTest/libei on `:0` + focused surface extent)
    /// and resets state when returning to Desktop Mode.
    pub fn maintenance(&mut self, mode: Option<&SessionMode>, xvfb_display: &str) {
        let gaming = matches!(mode, Some(SessionMode::GamingMode));
        if !gaming {
            if self.in_gaming_mode {
                self.release_all();
                self.in_gaming_mode = false;
                self.gamescope_ptr = None;
                self.gamescope_ei_warned = false;
                self.last_rel_px = None;
            }
            return;
        }

        self.in_gaming_mode = true;

        if let Some(ref mut gs) = self.gamescope_ptr {
            if !gs.refresh_focus_geometry(xvfb_display) {
                warn!("Gamescope :0 XTest connection lost; will reconnect");
                self.gamescope_ptr = None;
            }
        }

        if self.gamescope_ptr.is_none() {
            if let Some(gs) = GamescopePointer::connect(xvfb_display) {
                self.gamescope_ptr = Some(gs);
                self.gamescope_ei_warned = false;
                self.last_rel_px = None;
            } else if !self.gamescope_ei_warned {
                self.gamescope_ei_warned = true;
                warn!(
                    "Gamescope XTest/libei pointer unavailable; falling back to relative uinput pointer in Gaming Mode"
                );
            }
        }
    }

    pub fn move_pointer_normalized(&mut self, norm_x: f64, norm_y: f64) {
        if self.in_gaming_mode {
            if let Some(ref mut gs) = self.gamescope_ptr {
                if gs.move_absolute(norm_x, norm_y, self.output_size) {
                    return;
                }
                warn!("Gamescope :0 XTest pointer motion failed; dropping connection");
                self.gamescope_ptr = None;
            }

            let (ow, oh) = self.output_size.unwrap_or((1280, 800));
            let px = norm_x.clamp(0.0, 1.0) * ow.max(1) as f64;
            let py = norm_y.clamp(0.0, 1.0) * oh.max(1) as f64;
            if let Some((lx, ly)) = self.last_rel_px {
                let dx = (px - lx).round() as i32;
                let dy = (py - ly).round() as i32;
                if dx != 0 || dy != 0 {
                    let mut events = Vec::with_capacity(2);
                    if dx != 0 {
                        events.push(InputEvent::new(
                            EventType::RELATIVE,
                            RelativeAxisType::REL_X.0,
                            dx,
                        ));
                    }
                    if dy != 0 {
                        events.push(InputEvent::new(
                            EventType::RELATIVE,
                            RelativeAxisType::REL_Y.0,
                            dy,
                        ));
                    }
                    let _ = self.rel_pointer.emit(&events);
                    self.last_rel_px = Some((lx + dx as f64, ly + dy as f64));
                }
            } else {
                self.last_rel_px = Some((px, py));
            }
            return;
        }

        let ax = (norm_x.clamp(0.0, 1.0) * 32767.0).round() as i32;
        let ay = (norm_y.clamp(0.0, 1.0) * 32767.0).round() as i32;
        let events = [
            InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_X.0, ax),
            InputEvent::new(EventType::ABSOLUTE, AbsoluteAxisType::ABS_Y.0, ay),
        ];
        let _ = self.pointer.emit(&events);
    }

    pub fn handle_x11_button(&mut self, detail: u8, pressed: bool) {
        let btn_mask = if matches!(detail, 1 | 2 | 3 | 8 | 9) {
            1u16 << detail
        } else {
            0
        };

        if !pressed && btn_mask != 0 {
            // Ensure releases reach whichever backend originally saw the press
            let mut handled = false;
            if (self.held_gs_buttons & btn_mask) != 0 {
                self.held_gs_buttons &= !btn_mask;
                if let Some(ref mut gs) = self.gamescope_ptr {
                    if !gs.handle_x11_button(detail, false) {
                        warn!("Gamescope :0 XTest pointer button release failed; dropping connection");
                        self.gamescope_ptr = None;
                        self.held_gs_buttons = 0;
                    }
                }
                handled = true;
            }
            if (self.held_rel_buttons & btn_mask) != 0 {
                self.held_rel_buttons &= !btn_mask;
                emit_x11_button_to_device(&mut self.rel_pointer, detail, false);
                handled = true;
            }
            if (self.held_abs_buttons & btn_mask) != 0 {
                self.held_abs_buttons &= !btn_mask;
                emit_x11_button_to_device(&mut self.pointer, detail, false);
                handled = true;
            }
            if handled {
                return;
            }
        }

        if self.in_gaming_mode {
            if let Some(ref mut gs) = self.gamescope_ptr {
                if gs.handle_x11_button(detail, pressed) {
                    if pressed && btn_mask != 0 {
                        self.held_gs_buttons |= btn_mask;
                    }
                    return;
                }
                warn!("Gamescope :0 XTest pointer button failed; dropping connection");
                self.gamescope_ptr = None;
                self.held_gs_buttons = 0;
            }
            if pressed && btn_mask != 0 {
                self.held_rel_buttons |= btn_mask;
            }
            emit_x11_button_to_device(&mut self.rel_pointer, detail, pressed);
            return;
        }

        if pressed && btn_mask != 0 {
            self.held_abs_buttons |= btn_mask;
        }
        emit_x11_button_to_device(&mut self.pointer, detail, pressed);
    }

    /// Returns `true` if `x11_keycode` pressed with current modifiers is a paste shortcut
    /// (`Ctrl+V`, `Shift+Insert`, or dedicated `KEY_PASTE`).
    pub fn is_paste_key_press(&self, x11_keycode: u8) -> bool {
        if x11_keycode < 9 {
            return false;
        }
        let key = Key::new((x11_keycode - 8) as u16);
        let ctrl_held = self.ctrl_l || self.ctrl_r;
        let shift_held = self.shift_l || self.shift_r;
        let alt_held = self.alt_l || self.alt_r;
        (key == Key::KEY_V && ctrl_held && !alt_held)
            || (key == Key::KEY_INSERT && shift_held && !alt_held)
            || key == Key::KEY_PASTE
    }

    /// Translates X11 keycode (evdev + 8), preserves XKB latched `Shift` from Chrome Remote
    /// Desktop's `X11CharacterInjector` (mobile text input / "Send keystrokes"), and intercepts
    /// Gaming Mode hardware chords:
    /// - `Ctrl + Alt + S` -> STEAM button
    /// - `Ctrl + Alt + Q` -> Quick Access Menu (`...`)
    pub fn handle_x11_key(
        &mut self,
        x11_keycode: u8,
        x11_state: u16,
        pressed: bool,
        in_gaming_mode: bool,
    ) {
        if x11_keycode < 9 {
            return;
        }
        let evdev_code = (x11_keycode - 8) as u16;
        let key = Key::new(evdev_code);

        let is_modifier = matches!(
            key,
            Key::KEY_LEFTCTRL
                | Key::KEY_RIGHTCTRL
                | Key::KEY_LEFTALT
                | Key::KEY_RIGHTALT
                | Key::KEY_LEFTSHIFT
                | Key::KEY_RIGHTSHIFT
                | Key::KEY_LEFTMETA
                | Key::KEY_RIGHTMETA
                | Key::KEY_CAPSLOCK
        );

        match key {
            Key::KEY_LEFTCTRL => self.ctrl_l = pressed,
            Key::KEY_RIGHTCTRL => self.ctrl_r = pressed,
            Key::KEY_LEFTALT => self.alt_l = pressed,
            Key::KEY_RIGHTALT => self.alt_r = pressed,
            Key::KEY_LEFTSHIFT => self.shift_l = pressed,
            Key::KEY_RIGHTSHIFT => self.shift_r = pressed,
            _ => {}
        }

        let ctrl_held = self.ctrl_l || self.ctrl_r;
        let alt_held = self.alt_l || self.alt_r;
        let shift_held = self.shift_l || self.shift_r;

        if in_gaming_mode && pressed && ctrl_held && alt_held {
            if key == Key::KEY_S {
                info!("Chord Ctrl+Alt+S triggered -> opening STEAM menu/overlay");
                self.release_modifiers();
                trigger_gamescope_steam_chord(false);
                return;
            } else if key == Key::KEY_Q {
                info!("Chord Ctrl+Alt+Q triggered -> opening Quick Access Menu (...)");
                self.release_modifiers();
                trigger_gamescope_steam_chord(true);
                return;
            }
        }

        if pressed {
            // `X11KeyboardImpl::PressKey` in `remoting_me2me_host` uses `XkbLatchLockState(Shift)`
            // without sending a physical Shift KeyPress when injecting uppercase/symbol TextEvents.
            let xkb_shift_latched = (x11_state & 0x01) != 0;
            if !is_modifier && xkb_shift_latched && !shift_held {
                if let Some(prev_key) = self.synth_shift_key.take() {
                    self.set_key_held(prev_key, false);
                    self.set_key_held(Key::KEY_LEFTSHIFT.code(), false);
                    let _ = self.keyboard.emit(&[
                        InputEvent::new(EventType::KEY, prev_key, 0),
                        InputEvent::new(EventType::KEY, Key::KEY_LEFTSHIFT.code(), 0),
                    ]);
                }
                self.synth_shift_key = Some(evdev_code);
                self.set_key_held(Key::KEY_LEFTSHIFT.code(), true);
                self.set_key_held(evdev_code, true);
                let _ = self.keyboard.emit(&[
                    InputEvent::new(EventType::KEY, Key::KEY_LEFTSHIFT.code(), 1),
                    InputEvent::new(EventType::KEY, evdev_code, 1),
                ]);
                return;
            }
            self.set_key_held(evdev_code, true);
            let ev = InputEvent::new(EventType::KEY, evdev_code, 1);
            let _ = self.keyboard.emit(&[ev]);
        } else {
            self.set_key_held(evdev_code, false);
            let ev = InputEvent::new(EventType::KEY, evdev_code, 0);
            if self.synth_shift_key == Some(evdev_code) {
                self.synth_shift_key = None;
                if !self.shift_l {
                    self.set_key_held(Key::KEY_LEFTSHIFT.code(), false);
                    let rel_shift = InputEvent::new(EventType::KEY, Key::KEY_LEFTSHIFT.code(), 0);
                    let _ = self.keyboard.emit(&[ev, rel_shift]);
                } else {
                    let _ = self.keyboard.emit(&[ev]);
                }
            } else {
                let _ = self.keyboard.emit(&[ev]);
            }
        }
    }

    fn set_key_held(&mut self, evdev_code: u16, held: bool) {
        if let Some(slot) = self.held_keys.get_mut(evdev_code as usize) {
            *slot = held;
        }
    }

    /// Releases all currently held keyboard keys, synthetic Shift state, and pointer buttons
    /// across virtual uinput devices and Gamescope XTest so disconnects or mode transitions
    /// never leave stuck keys or mouse buttons.
    pub fn release_all(&mut self) {
        self.synth_shift_key = None;
        self.ctrl_l = false;
        self.ctrl_r = false;
        self.alt_l = false;
        self.alt_r = false;
        self.shift_l = false;
        self.shift_r = false;

        let mut key_releases = Vec::new();
        for code in 1u16..=248u16 {
            if self.held_keys[code as usize] {
                self.held_keys[code as usize] = false;
                key_releases.push(InputEvent::new(EventType::KEY, code, 0));
            }
        }
        if !key_releases.is_empty() {
            let _ = self.keyboard.emit(&key_releases);
        }

        for detail in [1u8, 2, 3, 8, 9] {
            let mask = 1u16 << detail;
            if (self.held_gs_buttons & mask) != 0 {
                if let Some(ref mut gs) = self.gamescope_ptr {
                    let _ = gs.handle_x11_button(detail, false);
                }
            }
            if (self.held_rel_buttons & mask) != 0 {
                emit_x11_button_to_device(&mut self.rel_pointer, detail, false);
            }
            if (self.held_abs_buttons & mask) != 0 {
                emit_x11_button_to_device(&mut self.pointer, detail, false);
            }
        }
        self.held_gs_buttons = 0;
        self.held_rel_buttons = 0;
        self.held_abs_buttons = 0;
    }

    fn release_modifiers(&mut self) {
        let mut rel = Vec::new();
        if self.synth_shift_key.take().is_some() && !self.shift_l {
            self.set_key_held(Key::KEY_LEFTSHIFT.code(), false);
            rel.push(InputEvent::new(EventType::KEY, Key::KEY_LEFTSHIFT.code(), 0));
        }
        if self.ctrl_l {
            self.set_key_held(Key::KEY_LEFTCTRL.code(), false);
            rel.push(InputEvent::new(EventType::KEY, Key::KEY_LEFTCTRL.code(), 0));
            self.ctrl_l = false;
        }
        if self.ctrl_r {
            self.set_key_held(Key::KEY_RIGHTCTRL.code(), false);
            rel.push(InputEvent::new(EventType::KEY, Key::KEY_RIGHTCTRL.code(), 0));
            self.ctrl_r = false;
        }
        if self.alt_l {
            self.set_key_held(Key::KEY_LEFTALT.code(), false);
            rel.push(InputEvent::new(EventType::KEY, Key::KEY_LEFTALT.code(), 0));
            self.alt_l = false;
        }
        if self.alt_r {
            self.set_key_held(Key::KEY_RIGHTALT.code(), false);
            rel.push(InputEvent::new(EventType::KEY, Key::KEY_RIGHTALT.code(), 0));
            self.alt_r = false;
        }
        if self.shift_l {
            self.set_key_held(Key::KEY_LEFTSHIFT.code(), false);
            rel.push(InputEvent::new(EventType::KEY, Key::KEY_LEFTSHIFT.code(), 0));
            self.shift_l = false;
        }
        if self.shift_r {
            self.set_key_held(Key::KEY_RIGHTSHIFT.code(), false);
            rel.push(InputEvent::new(EventType::KEY, Key::KEY_RIGHTSHIFT.code(), 0));
            self.shift_r = false;
        }
        if !rel.is_empty() {
            let _ = self.keyboard.emit(&rel);
        }
    }
}

/// Sends `Ctrl+1` (STEAM menu) or `Ctrl+2` (Quick Access Menu `...`) directly to `:0`
/// (Steam GamepadUI's dedicated Xwayland instance), which works even when a fullscreen game
/// owns keyboard focus on `:1`.
fn trigger_gamescope_steam_chord(is_qam: bool) {
    let target_x11_key: u8 = if is_qam {
        11 // KEY_2 (3) + 8 = 11
    } else {
        10 // KEY_1 (2) + 8 = 10
    };
    let ctrl_x11_key: u8 = 37; // KEY_LEFTCTRL (29) + 8 = 37

    match crate::session_detector::connect_x11_display(":0", None) {
        Some((conn, _)) => {
            let _ = xtest::fake_input(&conn, KEY_PRESS_EVENT, ctrl_x11_key, 0, 0, 0, 0, 0);
            let _ = xtest::fake_input(&conn, KEY_PRESS_EVENT, target_x11_key, 0, 0, 0, 0, 0);
            let _ = conn.sync();
            std::thread::sleep(std::time::Duration::from_millis(60));
            let _ = xtest::fake_input(&conn, KEY_RELEASE_EVENT, target_x11_key, 0, 0, 0, 0, 0);
            let _ = xtest::fake_input(&conn, KEY_RELEASE_EVENT, ctrl_x11_key, 0, 0, 0, 0, 0);
            let _ = conn.sync();
        }
        None => {
            warn!("Failed to connect to Gamescope :0 for Steam chord");
        }
    }
}

fn emit_x11_button_to_device(dev: &mut VirtualDevice, detail: u8, pressed: bool) {
    let emit_button = |dev: &mut VirtualDevice, btn: Key| {
        let ev = InputEvent::new(EventType::KEY, btn.code(), if pressed { 1 } else { 0 });
        let _ = dev.emit(&[ev]);
    };
    let emit_wheel = |dev: &mut VirtualDevice, axis: RelativeAxisType, delta: i32| {
        let ev = InputEvent::new(EventType::RELATIVE, axis.0, delta);
        let _ = dev.emit(&[ev]);
    };

    match detail {
        1 => emit_button(dev, Key::BTN_LEFT),
        2 => emit_button(dev, Key::BTN_MIDDLE),
        3 => emit_button(dev, Key::BTN_RIGHT),
        4 if pressed => emit_wheel(dev, RelativeAxisType::REL_WHEEL, 1),
        5 if pressed => emit_wheel(dev, RelativeAxisType::REL_WHEEL, -1),
        6 if pressed => emit_wheel(dev, RelativeAxisType::REL_HWHEEL, -1),
        7 if pressed => emit_wheel(dev, RelativeAxisType::REL_HWHEEL, 1),
        8 => emit_button(dev, Key::BTN_SIDE),
        9 => emit_button(dev, Key::BTN_EXTRA),
        _ => {}
    }
}

/// Checks whether Gamescope exposed a libei Emulated Input socket (e.g. `gamescope-0-ei`)
/// so Xwayland `:0` XTest pointer events reach `wlserver_mousewarp` / `wlserver_mousebutton`.
fn has_gamescope_ei_socket() -> bool {
    let my_uid = unsafe { libc::getuid() };
    let default_run_dir = format!("/run/user/{my_uid}");
    let xdg_dir = std::env::var("XDG_RUNTIME_DIR").ok();
    let dirs = [xdg_dir.as_deref(), Some(default_run_dir.as_str())];

    for dir in dirs.into_iter().flatten() {
        if let Ok(entries) = fs::read_dir(Path::new(dir)) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let s = name.to_string_lossy();
                if s.starts_with("gamescope-") && s.ends_with("-ei") {
                    return true;
                }
            }
        }
    }
    false
}

/// Maps normalized coordinates `(0.0..=1.0)` inside the captured PipeWire output frame into the
/// focused Gamescope surface's coordinate space using aspect-ratio-preserving centered fit.
fn map_normalized_to_surface(
    norm_x: f64,
    norm_y: f64,
    output_size: Option<(u32, u32)>,
    surface_size: (u32, u32),
) -> (i16, i16) {
    let sw = surface_size.0.max(1) as f64;
    let sh = surface_size.1.max(1) as f64;
    let max_x = (sw - 1.0).max(0.0);
    let max_y = (sh - 1.0).max(0.0);
    let nx = norm_x.clamp(0.0, 1.0);
    let ny = norm_y.clamp(0.0, 1.0);

    let (sx, sy) = match output_size {
        Some((ow, oh)) if ow > 0 && oh > 0 => {
            let ow = ow as f64;
            let oh = oh as f64;
            let scale = (ow / sw).min(oh / sh);
            let off_x = (ow - sw * scale) / 2.0;
            let off_y = (oh - sh * scale) / 2.0;
            (
                ((nx * ow - off_x) / scale).clamp(0.0, max_x),
                ((ny * oh - off_y) / scale).clamp(0.0, max_y),
            )
        }
        _ => ((nx * max_x).clamp(0.0, max_x), (ny * max_y).clamp(0.0, max_y)),
    };

    (
        sx.round().clamp(0.0, i16::MAX as f64) as i16,
        sy.round().clamp(0.0, i16::MAX as f64) as i16,
    )
}

struct GamescopePointer {
    conn: RustConnection,
    root: Window,
    root_w: u32,
    root_h: u32,
    surface_w: u32,
    surface_h: u32,
    atom_focused_window: Option<Atom>,
    atom_focused_app: Option<Atom>,
    atom_focused_app_gfx: Option<Atom>,
    aux_conns: HashMap<String, RustConnection>,
}

impl GamescopePointer {
    fn connect(xvfb_display: &str) -> Option<Self> {
        if !has_gamescope_ei_socket() {
            return None;
        }
        let (conn, screen_num) = crate::session_detector::connect_x11_display(":0", None)?;
        xtest::get_version(&conn, 2, 2).ok()?.reply().ok()?;

        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let root_w = screen.width_in_pixels as u32;
        let root_h = screen.height_in_pixels as u32;

        let intern = |name: &[u8]| -> Option<Atom> {
            conn.intern_atom(false, name)
                .ok()?
                .reply()
                .ok()
                .map(|r| r.atom)
        };

        let mut ptr = Self {
            atom_focused_window: intern(b"GAMESCOPE_FOCUSED_WINDOW"),
            atom_focused_app: intern(b"GAMESCOPE_FOCUSED_APP"),
            atom_focused_app_gfx: intern(b"GAMESCOPE_FOCUSED_APP_GFX"),
            conn,
            root,
            root_w,
            root_h,
            surface_w: root_w,
            surface_h: root_h,
            aux_conns: HashMap::new(),
        };
        ptr.refresh_focus_geometry(xvfb_display);
        info!(
            "Connected Gamescope XTest/libei pointer on :0 ({}x{}, focused surface {}x{})",
            ptr.root_w, ptr.root_h, ptr.surface_w, ptr.surface_h
        );
        Some(ptr)
    }

    fn read_cardinal_prop(conn: &RustConnection, win: Window, atom: Option<Atom>) -> Option<u32> {
        let atom = atom?;
        let reply = conn
            .get_property(false, win, atom, AtomEnum::CARDINAL, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        reply.value32().and_then(|mut it| it.next())
    }

    fn refresh_focus_geometry(&mut self, xvfb_display: &str) -> bool {
        let Some(root_geom) = self.conn.get_geometry(self.root).ok().and_then(|c| c.reply().ok())
        else {
            return false;
        };
        self.root_w = root_geom.width as u32;
        self.root_h = root_geom.height as u32;

        let focused_app = Self::read_cardinal_prop(&self.conn, self.root, self.atom_focused_app);
        let focused_app_gfx =
            Self::read_cardinal_prop(&self.conn, self.root, self.atom_focused_app_gfx);
        let focused_win = Self::read_cardinal_prop(&self.conn, self.root, self.atom_focused_window);

        let mut new_w = self.root_w;
        let mut new_h = self.root_h;

        // When Steam Overlay / QAM (`:0`) owns input focus over a running game (`focused_app != focused_app_gfx`),
        // `GAMESCOPE_FOCUSED_WINDOW` may still refer to the base window, while mouse focus is on `:0`.
        let overlay_active =
            matches!((focused_app, focused_app_gfx), (Some(a), Some(g)) if a != g);

        if !overlay_active {
            if let Some(win) = focused_win.filter(|&w| w != 0) {
                if let Some(geom) = self
                    .conn
                    .get_geometry(win)
                    .ok()
                    .and_then(|c| c.reply().ok())
                    .filter(|g| g.width > 0 && g.height > 0)
                {
                    new_w = geom.width as u32;
                    new_h = geom.height as u32;
                } else {
                    let displays = crate::session_detector::discover_session_x11_displays(xvfb_display);
                    for disp in displays {
                        if disp == ":0" {
                            continue;
                        }
                        if !self.aux_conns.contains_key(&disp) {
                            if let Some((c, _)) =
                                crate::session_detector::connect_x11_display(&disp, None)
                            {
                                self.aux_conns.insert(disp.clone(), c);
                            }
                        }
                        let mut drop_conn = false;
                        if let Some(aux) = self.aux_conns.get(&disp) {
                            match aux.get_geometry(win) {
                                Ok(cookie) => match cookie.reply() {
                                    Ok(geom) if geom.width > 0 && geom.height > 0 => {
                                        new_w = geom.width as u32;
                                        new_h = geom.height as u32;
                                        break;
                                    }
                                    Ok(_) => {}
                                    Err(ReplyError::ConnectionError(_)) => drop_conn = true,
                                    Err(_) => {}
                                },
                                Err(_) => drop_conn = true,
                            }
                        }
                        if drop_conn {
                            self.aux_conns.remove(&disp);
                        }
                    }
                }
            }
        }

        if new_w > 0 && new_h > 0 && (new_w, new_h) != (self.surface_w, self.surface_h) {
            debug!(
                "Gamescope focused surface changed: {}x{} -> {}x{}",
                self.surface_w, self.surface_h, new_w, new_h
            );
            self.surface_w = new_w;
            self.surface_h = new_h;
        }

        true
    }

    fn move_absolute(&mut self, norm_x: f64, norm_y: f64, output_size: Option<(u32, u32)>) -> bool {
        let (px, py) =
            map_normalized_to_surface(norm_x, norm_y, output_size, (self.surface_w, self.surface_h));
        xtest::fake_input(&self.conn, MOTION_NOTIFY_EVENT, 0, 0, self.root, px, py, 0).is_ok()
            && self.conn.flush().is_ok()
    }

    fn handle_x11_button(&mut self, detail: u8, pressed: bool) -> bool {
        if !(1..=9).contains(&detail) {
            return true;
        }
        // Forward both press and release for 1..=9 (Xwayland xwayland-xtest.c emits
        // `ei_device_scroll_discrete` on ButtonRelease for wheel buttons 4..=7).
        let ev_type = if pressed {
            BUTTON_PRESS_EVENT
        } else {
            BUTTON_RELEASE_EVENT
        };
        xtest::fake_input(&self.conn, ev_type, detail, 0, 0, 0, 0, 0).is_ok()
            && self.conn.flush().is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::map_normalized_to_surface;

    #[test]
    fn maps_1_to_1_steam_deck() {
        assert_eq!(
            map_normalized_to_surface(0.0, 0.0, Some((1280, 800)), (1280, 800)),
            (0, 0)
        );
        assert_eq!(
            map_normalized_to_surface(0.5, 0.5, Some((1280, 800)), (1280, 800)),
            (640, 400)
        );
        assert_eq!(
            map_normalized_to_surface(1.0, 1.0, Some((1280, 800)), (1280, 800)),
            (1279, 799)
        );
    }

    #[test]
    fn maps_scaled_same_aspect() {
        assert_eq!(
            map_normalized_to_surface(0.5, 0.5, Some((3840, 2160)), (1920, 1080)),
            (960, 540)
        );
        assert_eq!(
            map_normalized_to_surface(1.0, 1.0, Some((3840, 2160)), (1920, 1080)),
            (1919, 1079)
        );
    }

    #[test]
    fn maps_letterboxed_16_9_on_16_10_deck() {
        // 1280x720 centered inside 1280x800 has 40px top/bottom letterbox bars (y=40..760).
        assert_eq!(
            map_normalized_to_surface(0.5, 0.0, Some((1280, 800)), (1280, 720)),
            (640, 0)
        );
        assert_eq!(
            map_normalized_to_surface(0.5, 0.05, Some((1280, 800)), (1280, 720)),
            (640, 0)
        );
        assert_eq!(
            map_normalized_to_surface(0.5, 0.5, Some((1280, 800)), (1280, 720)),
            (640, 360)
        );
        assert_eq!(
            map_normalized_to_surface(0.5, 0.95, Some((1280, 800)), (1280, 720)),
            (640, 719)
        );
        assert_eq!(
            map_normalized_to_surface(0.5, 1.0, Some((1280, 800)), (1280, 720)),
            (640, 719)
        );
    }

    #[test]
    fn maps_pillarboxed_16_10_on_16_9_output() {
        // 1280x800 scaled by 1.35 -> 1728x1080 centered inside 1920x1080 (96px left/right bars).
        assert_eq!(
            map_normalized_to_surface(0.0, 0.5, Some((1920, 1080)), (1280, 800)),
            (0, 400)
        );
        assert_eq!(
            map_normalized_to_surface(0.05, 0.5, Some((1920, 1080)), (1280, 800)),
            (0, 400)
        );
        assert_eq!(
            map_normalized_to_surface(0.5, 0.5, Some((1920, 1080)), (1280, 800)),
            (640, 400)
        );
        assert_eq!(
            map_normalized_to_surface(0.95, 0.5, Some((1920, 1080)), (1280, 800)),
            (1279, 400)
        );
        assert_eq!(
            map_normalized_to_surface(1.0, 0.5, Some((1920, 1080)), (1280, 800)),
            (1279, 400)
        );
    }

    #[test]
    fn maps_without_output_size_and_clamps_bounds() {
        assert_eq!(
            map_normalized_to_surface(-0.25, 1.5, None, (1280, 800)),
            (0, 799)
        );
        assert_eq!(
            map_normalized_to_surface(0.5, 0.5, None, (1280, 800)),
            (640, 400)
        );
    }
}
