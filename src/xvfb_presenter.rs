use anyhow::{Context, Result};
use tracing::info;
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::shm::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    ConfigureWindowAux, ConnectionExt as _, CreateGCAux, CreateWindowAux, EventMask, Gcontext,
    ImageFormat, InputFocus, StackMode, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::clipboard::ClipboardBridge;
use crate::frame::FrameBuffer;
use crate::input_uinput::UinputInjector;

struct ShmBuffer {
    addr: *mut u8,
    len: usize,
    seg: shm::Seg,
}

impl ShmBuffer {
    fn allocate(conn: &RustConnection, width: u32, height: u32) -> Result<Self> {
        let len = (width as usize) * (height as usize) * 4;
        let shmid = unsafe { libc::shmget(libc::IPC_PRIVATE, len, libc::IPC_CREAT | 0o600) };
        if shmid < 0 {
            anyhow::bail!("Presenter shmget({len}) failed: {}", std::io::Error::last_os_error());
        }
        let addr = unsafe { libc::shmat(shmid, std::ptr::null(), 0) };
        if addr == (-1isize as *mut libc::c_void) {
            unsafe { libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut()) };
            anyhow::bail!("Presenter shmat failed: {}", std::io::Error::last_os_error());
        }
        let seg = conn.generate_id()?;
        conn.shm_attach(seg, shmid as u32, false)?.check()?;
        unsafe { libc::shmctl(shmid, libc::IPC_RMID, std::ptr::null_mut()) };

        Ok(Self {
            addr: addr as *mut u8,
            len,
            seg,
        })
    }

    fn as_slice_mut(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.addr, self.len) }
    }
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        if !self.addr.is_null() {
            unsafe { libc::shmdt(self.addr as *const libc::c_void) };
        }
    }
}

pub struct XvfbPresenter {
    pub conn: RustConnection,
    pub root: Window,
    pub window: Window,
    gc: Gcontext,
    depth: u8,
    pub width: u32,
    pub height: u32,
    shm: ShmBuffer,
    vp_x: i32,
    vp_y: i32,
    vp_w: u32,
    vp_h: u32,
    last_splash: Option<(String, String)>,
    resampler: ResampleCache,
}

impl XvfbPresenter {
    pub fn connect(disp: &str) -> Result<Self> {
        let mut last_err = None;
        let mut conn_pair = None;
        for _ in 0..40 {
            match crate::session_detector::connect_xvfb_display(disp) {
                Ok(pair) => {
                    conn_pair = Some(pair);
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    std::thread::sleep(std::time::Duration::from_millis(150));
                }
            }
        }
        let (conn, screen_num) = conn_pair
            .ok_or_else(|| anyhow::anyhow!("Connect error: {:?}", last_err))
            .with_context(|| format!("Failed to connect to Xvfb display {disp}"))?;

        shm::query_version(&conn)?.reply().context("Xvfb missing MIT-SHM")?;

        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let depth = screen.root_depth;
        let width = screen.width_in_pixels as u32;
        let height = screen.height_in_pixels as u32;

        // Subscribe to root StructureNotify so we detect XRandR resizes triggered by CRD client
        conn.change_window_attributes(
            root,
            &x11rb::protocol::xproto::ChangeWindowAttributesAux::new()
                .event_mask(EventMask::STRUCTURE_NOTIFY),
        )?;

        let window = conn.generate_id()?;
        let win_aux = CreateWindowAux::new()
            .background_pixel(0x0010141A)
            .override_redirect(1)
            .event_mask(
                EventMask::KEY_PRESS
                    | EventMask::KEY_RELEASE
                    | EventMask::BUTTON_PRESS
                    | EventMask::BUTTON_RELEASE
                    | EventMask::POINTER_MOTION
                    | EventMask::EXPOSURE
                    | EventMask::FOCUS_CHANGE,
            );

        conn.create_window(
            depth,
            window,
            root,
            0,
            0,
            width as u16,
            height as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            screen.root_visual,
            &win_aux,
        )?
        .check()?;

        conn.change_property8(
            x11rb::protocol::xproto::PropMode::REPLACE,
            window,
            x11rb::protocol::xproto::AtomEnum::WM_NAME,
            x11rb::protocol::xproto::AtomEnum::STRING,
            b"SteamOS-Chromoting Presenter",
        )?;

        conn.map_window(window)?;
        conn.set_input_focus(InputFocus::POINTER_ROOT, window, x11rb::CURRENT_TIME)?;

        let gc = conn.generate_id()?;
        conn.create_gc(gc, window, &CreateGCAux::new())?;

        let shm = ShmBuffer::allocate(&conn, width, height)?;
        conn.flush()?;

        info!("Connected Xvfb presenter on {disp} ({width}x{height}, depth={depth})");

        Ok(Self {
            conn,
            root,
            window,
            gc,
            depth,
            width,
            height,
            shm,
            vp_x: 0,
            vp_y: 0,
            vp_w: width,
            vp_h: height,
            last_splash: None,
            resampler: ResampleCache::new(),
        })
    }

    fn resize_surface(&mut self, new_w: u32, new_h: u32) -> Result<()> {
        if new_w == 0 || new_h == 0 || (new_w == self.width && new_h == self.height) {
            return Ok(());
        }
        info!("Xvfb root resized to {new_w}x{new_h}; resizing presenter surface");
        let _ = self.conn.shm_detach(self.shm.seg);
        self.width = new_w;
        self.height = new_h;
        self.conn.configure_window(
            self.window,
            &ConfigureWindowAux::new()
                .x(0)
                .y(0)
                .width(new_w)
                .height(new_h)
                .stack_mode(StackMode::ABOVE),
        )?;
        self.shm = ShmBuffer::allocate(&self.conn, new_w, new_h)?;
        self.vp_x = 0;
        self.vp_y = 0;
        self.vp_w = new_w;
        self.vp_h = new_h;
        if let Some((title, sub)) = self.last_splash.clone() {
            let _ = self.present_splash(&title, &sub);
        }
        self.conn.flush()?;
        Ok(())
    }

    /// Drains pending X11 events from Xvfb and forwards pointer/keyboard events to `/dev/uinput`.
    /// Returns `true` if any input activity occurred.
    pub fn pump_events(
        &mut self,
        uinput: &mut UinputInjector,
        mut clipboard: Option<&mut ClipboardBridge>,
        gaming_chords_enabled: bool,
    ) -> Result<bool> {
        let mut had_input = false;

        while let Some(ev) = self.conn.poll_for_event()? {
            match ev {
                Event::MotionNotify(m) => {
                    had_input = true;
                    let (nx, ny) = self.normalize_coords(m.event_x as i32, m.event_y as i32);
                    uinput.move_pointer_normalized(nx, ny);
                }
                Event::ButtonPress(b) => {
                    had_input = true;
                    if b.detail == 2 {
                        if let Some(ref mut clip) = clipboard {
                            clip.sync_before_paste();
                        }
                    }
                    let (nx, ny) = self.normalize_coords(b.event_x as i32, b.event_y as i32);
                    uinput.move_pointer_normalized(nx, ny);
                    uinput.handle_x11_button(b.detail, true);
                }
                Event::ButtonRelease(b) => {
                    had_input = true;
                    uinput.handle_x11_button(b.detail, false);
                }
                Event::KeyPress(k) => {
                    had_input = true;
                    if uinput.is_paste_key_press(k.detail) {
                        if let Some(ref mut clip) = clipboard {
                            clip.sync_before_paste();
                        }
                    }
                    uinput.handle_x11_key(k.detail, u16::from(k.state), true, gaming_chords_enabled);
                }
                Event::KeyRelease(k) => {
                    had_input = true;
                    uinput.handle_x11_key(k.detail, u16::from(k.state), false, gaming_chords_enabled);
                }
                Event::FocusOut(_) => {
                    let _ = self.conn.set_input_focus(
                        InputFocus::POINTER_ROOT,
                        self.window,
                        x11rb::CURRENT_TIME,
                    );
                    let _ = self.conn.flush();
                }
                Event::ConfigureNotify(c) if c.window == self.root => {
                    had_input = true;
                    self.resize_surface(c.width as u32, c.height as u32)?;
                }
                _ => {}
            }
        }

        Ok(had_input)
    }

    fn normalize_coords(&self, x: i32, y: i32) -> (f64, f64) {
        let w = self.vp_w.max(1) as f64;
        let h = self.vp_h.max(1) as f64;
        let nx = ((x - self.vp_x) as f64 / w).clamp(0.0, 1.0);
        let ny = ((y - self.vp_y) as f64 / h).clamp(0.0, 1.0);
        (nx, ny)
    }

    pub fn present_frame(&mut self, frame: &FrameBuffer) -> Result<()> {
        let dst_w = self.width;
        let dst_h = self.height;
        let src_w = frame.width;
        let src_h = frame.height;
        if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
            return Ok(());
        }

        let dst = self.shm.as_slice_mut();

        if src_w == dst_w && src_h == dst_h {
            // Fast path: 1:1 zero-scale memcpy
            self.vp_x = 0;
            self.vp_y = 0;
            self.vp_w = dst_w;
            self.vp_h = dst_h;
            dst.copy_from_slice(&frame.bgrx);
        } else {
            // Aspect-ratio-preserving letterbox scale
            let scale_x = dst_w as f64 / src_w as f64;
            let scale_y = dst_h as f64 / src_h as f64;
            let scale = scale_x.min(scale_y);

            let vp_w = ((src_w as f64 * scale).round() as u32).clamp(1, dst_w);
            let vp_h = ((src_h as f64 * scale).round() as u32).clamp(1, dst_h);
            let vp_x = ((dst_w - vp_w) / 2) as i32;
            let vp_y = ((dst_h - vp_h) / 2) as i32;

            if self.last_splash.is_some()
                || vp_x != self.vp_x
                || vp_y != self.vp_y
                || vp_w != self.vp_w
                || vp_h != self.vp_h
            {
                dst.fill(0);
                self.vp_x = vp_x;
                self.vp_y = vp_y;
                self.vp_w = vp_w;
                self.vp_h = vp_h;
            }

            self.resampler.resample_bgrx_into(
                &frame.bgrx,
                src_w,
                src_h,
                dst,
                dst_w,
                vp_x as usize,
                vp_y as usize,
                vp_w,
                vp_h,
            );
        }

        self.last_splash = None;
        self.blit_shm()?;
        Ok(())
    }

    pub fn present_splash(&mut self, title: &str, subtitle: &str) -> Result<()> {
        self.last_splash = Some((title.to_string(), subtitle.to_string()));
        let w = self.width as usize;
        let h = self.height as usize;
        let dst = self.shm.as_slice_mut();

        // Dark SteamOS deck slate gradient background
        for y in 0..h {
            let shade = (18 + (y * 18) / h.max(1)) as u8;
            let row = &mut dst[y * w * 4..(y + 1) * w * 4];
            for px in row.chunks_exact_mut(4) {
                px[0] = shade.saturating_add(14); // B
                px[1] = shade.saturating_add(4);  // G
                px[2] = shade;                    // R
                px[3] = 0xFF;
            }
        }

        // Accent bar
        let bar_y = h / 2 - 48;
        let bar_w = (w / 3).max(240).min(w);
        let bar_x = (w - bar_w) / 2;
        fill_rect(dst, w, h, bar_x, bar_y, bar_w, 4, [0xF5, 0x9E, 0x1A, 0xFF]);

        draw_centered_text(dst, w, h, (h / 2).saturating_sub(24), title, 3, [0xFF, 0xFF, 0xFF, 0xFF]);
        draw_centered_text(dst, w, h, h / 2 + 18, subtitle, 2, [0xC8, 0xB8, 0xA8, 0xFF]);

        self.blit_shm()?;
        Ok(())
    }

    fn blit_shm(&mut self) -> Result<()> {
        self.conn.shm_put_image(
            self.window,
            self.gc,
            self.width as u16,
            self.height as u16,
            0,
            0,
            self.width as u16,
            self.height as u16,
            0,
            0,
            self.depth,
            ImageFormat::Z_PIXMAP.into(),
            false,
            self.shm.seg,
            0,
        )?;
        self.conn.flush()?;
        Ok(())
    }
}

fn fill_rect(fb: &mut [u8], fb_w: usize, fb_h: usize, rx: usize, ry: usize, rw: usize, rh: usize, bgrx: [u8; 4]) {
    for y in ry..(ry + rh).min(fb_h) {
        for x in rx..(rx + rw).min(fb_w) {
            let off = (y * fb_w + x) * 4;
            fb[off..off + 4].copy_from_slice(&bgrx);
        }
    }
}

fn draw_centered_text(fb: &mut [u8], fb_w: usize, fb_h: usize, y: usize, text: &str, scale: usize, bgrx: [u8; 4]) {
    let upper = text.to_ascii_uppercase();
    let char_adv = 6 * scale;
    let total_w = upper.len().saturating_mul(char_adv);
    let start_x = fb_w.saturating_sub(total_w) / 2;

    for (i, ch) in upper.chars().enumerate() {
        let glyph = glyph_5x7(ch);
        let cx = start_x + i * char_adv;
        for (gy, row_bits) in glyph.iter().enumerate() {
            for gx in 0..5 {
                if (row_bits >> (4 - gx)) & 1 == 1 {
                    fill_rect(
                        fb,
                        fb_w,
                        fb_h,
                        cx + gx * scale,
                        y + gy * scale,
                        scale,
                        scale,
                        bgrx,
                    );
                }
            }
        }
    }
}

fn glyph_5x7(c: char) -> [u8; 7] {
    match c {
        'A' => [0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'B' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110],
        'C' => [0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110],
        'D' => [0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100],
        'E' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111],
        'F' => [0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000],
        'G' => [0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110],
        'H' => [0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001],
        'I' => [0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        'J' => [0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100],
        'K' => [0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001],
        'L' => [0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111],
        'M' => [0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001],
        'N' => [0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001],
        'O' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'P' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000],
        'Q' => [0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101],
        'R' => [0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001],
        'S' => [0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110],
        'T' => [0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100],
        'U' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110],
        'V' => [0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100],
        'W' => [0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001],
        'X' => [0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001],
        'Y' => [0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100],
        'Z' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111],
        '0'..='9' => match c {
            '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
            '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
            '2' => [0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111],
            '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
            '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
            '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
            '6' => [0b01110, 0b10000, 0b11110, 0b10001, 0b10001, 0b10001, 0b01110],
            '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
            '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
            _   => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00001, 0b01110],
        },
        '-' => [0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000],
        '.' => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100],
        ':' => [0b00000, 0b01100, 0b01100, 0b00000, 0b01100, 0b01100, 0b00000],
        '(' => [0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010],
        ')' => [0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000],
        '/' => [0b00001, 0b00010, 0b00100, 0b00100, 0b01000, 0b10000, 0b00000],
        _   => [0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000],
    }
}

const FP_SHIFT: i32 = 14;
const FP_ONE: i32 = 1 << FP_SHIFT;
const FP_ROUND: i32 = 1 << (FP_SHIFT - 1);

#[inline]
fn catmull_rom(x: f64) -> f64 {
    let a = x.abs();
    if a < 1.0 {
        ((1.5 * a - 2.5) * a) * a + 1.0
    } else if a < 2.0 {
        ((-0.5 * a + 2.5) * a - 4.0) * a + 2.0
    } else {
        0.0
    }
}

#[inline(always)]
fn fp_clamp_u8(acc: i32) -> u8 {
    ((acc + FP_ROUND) >> FP_SHIFT).clamp(0, 255) as u8
}

struct TapTable {
    in_len: usize,
    taps: usize,
    starts: Vec<usize>,
    weights: Vec<i16>,
}

impl TapTable {
    fn empty() -> Self {
        Self {
            in_len: 0,
            taps: 0,
            starts: Vec::new(),
            weights: Vec::new(),
        }
    }

    fn build(in_len: u32, out_len: u32) -> Self {
        if in_len == 0 || out_len == 0 {
            return Self::empty();
        }
        let in_n = in_len as usize;
        let out_n = out_len as usize;
        if in_n == out_n {
            return Self {
                in_len: in_n,
                taps: 1,
                starts: (0..out_n).collect(),
                weights: vec![FP_ONE as i16; out_n],
            };
        }

        let ratio = in_len as f64 / out_len as f64;
        // Keep exact 4-tap Catmull-Rom for upscales and mild downscales (>= 0.75x);
        // bandwidth-scale the kernel for heavier downscales to prevent aliasing.
        let filter_scale = if (out_len as u64) * 4 >= (in_len as u64) * 3 {
            1.0
        } else {
            (out_len as f64 / in_len as f64).min(1.0)
        };
        let support = 2.0 / filter_scale;

        let mut spans: Vec<(usize, Vec<f64>)> = Vec::with_capacity(out_n);
        let max_in = in_n as isize - 1;
        for out_i in 0..out_n {
            let center = (out_i as f64 + 0.5) * ratio - 0.5;
            let left = (center - support).ceil() as isize;
            let right = (center + support).floor().max(left as f64) as isize;

            let mut min_c = left.clamp(0, max_in) as usize;
            let max_c = right.clamp(0, max_in) as usize;
            let mut span_w = vec![0.0f64; max_c - min_c + 1];

            for k in left..=right {
                let ck = k.clamp(0, max_in) as usize;
                let w = catmull_rom((k as f64 - center) * filter_scale);
                span_w[ck - min_c] += w;
            }

            while span_w.len() > 1 && span_w[0].abs() < 1e-7 {
                span_w.remove(0);
                min_c += 1;
            }
            while span_w.len() > 1 && span_w[span_w.len() - 1].abs() < 1e-7 {
                span_w.pop();
            }

            spans.push((min_c, span_w));
        }

        let taps = spans
            .iter()
            .map(|(_, w)| w.len())
            .max()
            .unwrap_or(1)
            .max(1)
            .min(in_n);

        let mut starts = Vec::with_capacity(out_n);
        let mut weights = vec![0i16; out_n * taps];

        for (out_i, (min_c, span_w)) in spans.into_iter().enumerate() {
            let win_start = min_c.min(in_n - taps);
            starts.push(win_start);
            let base = out_i * taps + (min_c - win_start);

            let sum_f: f64 = span_w.iter().sum();
            if sum_f.abs() < 1e-12 {
                weights[base] = FP_ONE as i16;
                continue;
            }

            let inv_sum = (FP_ONE as f64) / sum_f;
            let mut q_sum = 0i32;
            let mut best_i = 0usize;
            let mut best_abs = -1i32;
            for (i, &w) in span_w.iter().enumerate() {
                let q = (w * inv_sum).round() as i32;
                weights[base + i] = q as i16;
                q_sum += q;
                let aq = q.abs();
                if aq > best_abs {
                    best_abs = aq;
                    best_i = i;
                }
            }
            let corrected = weights[base + best_i] as i32 + (FP_ONE - q_sum);
            weights[base + best_i] = corrected as i16;
        }

        Self {
            in_len: in_n,
            taps,
            starts,
            weights,
        }
    }
}

struct ResampleCache {
    key: (u32, u32, u32, u32),
    x_table: TapTable,
    y_table: TapTable,
    ring_cap: usize,
    ring_buf: Vec<u8>,
    ring_tags: Vec<usize>,
}

impl ResampleCache {
    fn new() -> Self {
        Self {
            key: (0, 0, 0, 0),
            x_table: TapTable::empty(),
            y_table: TapTable::empty(),
            ring_cap: 0,
            ring_buf: Vec::new(),
            ring_tags: Vec::new(),
        }
    }

    fn prepare(&mut self, src_w: u32, src_h: u32, vp_w: u32, vp_h: u32) {
        let key = (src_w, src_h, vp_w, vp_h);
        if self.key == key {
            return;
        }
        self.key = key;
        self.x_table = if vp_w == src_w {
            TapTable::empty()
        } else {
            TapTable::build(src_w, vp_w)
        };
        self.y_table = if vp_h == src_h {
            TapTable::empty()
        } else {
            TapTable::build(src_h, vp_h)
        };
        if vp_w == src_w {
            self.ring_cap = 0;
            self.ring_buf.clear();
            self.ring_buf.shrink_to_fit();
            self.ring_tags.clear();
            self.ring_tags.shrink_to_fit();
        } else if vp_h == src_h {
            self.ring_cap = 1;
            self.ring_buf.resize((vp_w as usize) * 4, 0);
            self.ring_tags.resize(1, usize::MAX);
        } else {
            // +2 headroom handles min_c shifting around exact integer phases when front zeros are trimmed
            self.ring_cap = self.y_table.taps + 2;
            self.ring_buf.resize(self.ring_cap * (vp_w as usize) * 4, 0);
            self.ring_tags.resize(self.ring_cap, usize::MAX);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn resample_bgrx_into(
        &mut self,
        src: &[u8],
        src_w: u32,
        src_h: u32,
        dst: &mut [u8],
        dst_w: u32,
        vp_x: usize,
        vp_y: usize,
        vp_w: u32,
        vp_h: u32,
    ) {
        let src_row_bytes = (src_w as usize) * 4;
        let vp_row_bytes = (vp_w as usize) * 4;
        let dst_stride = (dst_w as usize) * 4;
        let dx_off = vp_x * 4;

        if vp_w == src_w && vp_h == src_h {
            for y in 0..(src_h as usize) {
                let s_off = y * src_row_bytes;
                let d_off = (vp_y + y) * dst_stride + dx_off;
                dst[d_off..d_off + src_row_bytes]
                    .copy_from_slice(&src[s_off..s_off + src_row_bytes]);
            }
            return;
        }

        self.prepare(src_w, src_h, vp_w, vp_h);
        self.ring_tags.fill(usize::MAX);

        if vp_w != src_w && vp_h == src_h {
            for y in 0..(src_h as usize) {
                let s_row = &src[y * src_row_bytes..(y + 1) * src_row_bytes];
                let d_off = (vp_y + y) * dst_stride + dx_off;
                let d_row = &mut dst[d_off..d_off + vp_row_bytes];
                resample_row_h_dispatch(s_row, d_row, &self.x_table);
            }
            return;
        }

        let y_taps = self.y_table.taps;
        let y_starts = &self.y_table.starts;
        let y_weights = &self.y_table.weights;

        if vp_w == src_w {
            for (vy, &ys) in y_starts.iter().enumerate() {
                let dy = vp_y + vy;
                let d_off = dy * dst_stride + dx_off;
                let d_row = &mut dst[d_off..d_off + vp_row_bytes];
                let w_slice = &y_weights[vy * y_taps..(vy + 1) * y_taps];
                match y_taps {
                    4 => {
                        let r0 = &src[ys * vp_row_bytes..(ys + 1) * vp_row_bytes];
                        let r1 = &src[(ys + 1) * vp_row_bytes..(ys + 2) * vp_row_bytes];
                        let r2 = &src[(ys + 2) * vp_row_bytes..(ys + 3) * vp_row_bytes];
                        let r3 = &src[(ys + 3) * vp_row_bytes..(ys + 4) * vp_row_bytes];
                        resample_row_v4_dispatch(r0, r1, r2, r3, d_row, w_slice, vp_row_bytes);
                    }
                    5 => {
                        let r0 = &src[ys * vp_row_bytes..(ys + 1) * vp_row_bytes];
                        let r1 = &src[(ys + 1) * vp_row_bytes..(ys + 2) * vp_row_bytes];
                        let r2 = &src[(ys + 2) * vp_row_bytes..(ys + 3) * vp_row_bytes];
                        let r3 = &src[(ys + 3) * vp_row_bytes..(ys + 4) * vp_row_bytes];
                        let r4 = &src[(ys + 4) * vp_row_bytes..(ys + 5) * vp_row_bytes];
                        resample_row_v5_dispatch(r0, r1, r2, r3, r4, d_row, w_slice, vp_row_bytes);
                    }
                    _ => {
                        let rows = &src[ys * vp_row_bytes..(ys + y_taps) * vp_row_bytes];
                        resample_row_vn_scalar(rows, d_row, w_slice, vp_row_bytes);
                    }
                }
            }
            return;
        }

        let ring_cap = self.ring_cap;
        for (vy, &ys) in y_starts.iter().enumerate() {
            for t in 0..y_taps {
                let sy = ys + t;
                let slot = sy % ring_cap;
                if self.ring_tags[slot] != sy {
                    let s_row = &src[sy * src_row_bytes..(sy + 1) * src_row_bytes];
                    let r_row = &mut self.ring_buf[slot * vp_row_bytes..(slot + 1) * vp_row_bytes];
                    resample_row_h_dispatch(s_row, r_row, &self.x_table);
                    self.ring_tags[slot] = sy;
                }
            }

            let ring: &[u8] = &self.ring_buf;
            let dy = vp_y + vy;
            let d_off = dy * dst_stride + dx_off;
            let d_row = &mut dst[d_off..d_off + vp_row_bytes];
            let w_slice = &y_weights[vy * y_taps..(vy + 1) * y_taps];

            match y_taps {
                4 => {
                    let s0 = ys % ring_cap;
                    let s1 = (ys + 1) % ring_cap;
                    let s2 = (ys + 2) % ring_cap;
                    let s3 = (ys + 3) % ring_cap;
                    let r0 = &ring[s0 * vp_row_bytes..(s0 + 1) * vp_row_bytes];
                    let r1 = &ring[s1 * vp_row_bytes..(s1 + 1) * vp_row_bytes];
                    let r2 = &ring[s2 * vp_row_bytes..(s2 + 1) * vp_row_bytes];
                    let r3 = &ring[s3 * vp_row_bytes..(s3 + 1) * vp_row_bytes];
                    resample_row_v4_dispatch(r0, r1, r2, r3, d_row, w_slice, vp_row_bytes);
                }
                5 => {
                    let s0 = ys % ring_cap;
                    let s1 = (ys + 1) % ring_cap;
                    let s2 = (ys + 2) % ring_cap;
                    let s3 = (ys + 3) % ring_cap;
                    let s4 = (ys + 4) % ring_cap;
                    let r0 = &ring[s0 * vp_row_bytes..(s0 + 1) * vp_row_bytes];
                    let r1 = &ring[s1 * vp_row_bytes..(s1 + 1) * vp_row_bytes];
                    let r2 = &ring[s2 * vp_row_bytes..(s2 + 1) * vp_row_bytes];
                    let r3 = &ring[s3 * vp_row_bytes..(s3 + 1) * vp_row_bytes];
                    let r4 = &ring[s4 * vp_row_bytes..(s4 + 1) * vp_row_bytes];
                    resample_row_v5_dispatch(r0, r1, r2, r3, r4, d_row, w_slice, vp_row_bytes);
                }
                _ => {
                    for i in 0..vp_row_bytes {
                        let mut acc = 0i32;
                        for (t, &wt) in w_slice.iter().enumerate() {
                            let slot = (ys + t) % ring_cap;
                            acc += ring[slot * vp_row_bytes + i] as i32 * wt as i32;
                        }
                        d_row[i] = fp_clamp_u8(acc);
                    }
                }
            }
        }
    }
}

#[inline]
fn resample_row_h_dispatch(s_row: &[u8], d_row: &mut [u8], x_table: &TapTable) {
    #[cfg(target_arch = "x86_64")]
    match x_table.taps {
        4 => {
            if std::is_x86_feature_detected!("avx2") {
                unsafe {
                    resample_row_h4_avx2(
                        s_row,
                        d_row,
                        &x_table.starts,
                        &x_table.weights,
                        x_table.in_len,
                    );
                }
            } else {
                unsafe {
                    resample_row_h4_sse2(
                        s_row,
                        d_row,
                        &x_table.starts,
                        &x_table.weights,
                        x_table.in_len,
                    );
                }
            }
            return;
        }
        5 => {
            unsafe {
                resample_row_h5_sse2(
                    s_row,
                    d_row,
                    &x_table.starts,
                    &x_table.weights,
                    x_table.in_len,
                );
            }
            return;
        }
        _ => {}
    }

    match x_table.taps {
        4 => resample_row_h4(s_row, d_row, &x_table.starts, &x_table.weights),
        5 => resample_row_h5(s_row, d_row, &x_table.starts, &x_table.weights),
        taps => resample_row_hn(s_row, d_row, &x_table.starts, &x_table.weights, taps),
    }
}

#[inline]
fn resample_row_v4_dispatch(
    r0: &[u8],
    r1: &[u8],
    r2: &[u8],
    r3: &[u8],
    d_row: &mut [u8],
    w_slice: &[i16],
    row_bytes: usize,
) {
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") {
            unsafe {
                resample_row_v4_avx2(r0, r1, r2, r3, d_row, w_slice, row_bytes);
            }
        } else {
            unsafe {
                resample_row_v4_sse2(r0, r1, r2, r3, d_row, w_slice, row_bytes);
            }
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        resample_row_v4_scalar(r0, r1, r2, r3, d_row, w_slice, row_bytes);
    }
}

#[inline]
fn resample_row_v5_dispatch(
    r0: &[u8],
    r1: &[u8],
    r2: &[u8],
    r3: &[u8],
    r4: &[u8],
    d_row: &mut [u8],
    w_slice: &[i16],
    row_bytes: usize,
) {
    #[cfg(target_arch = "x86_64")]
    {
        unsafe {
            resample_row_v5_sse2(r0, r1, r2, r3, r4, d_row, w_slice, row_bytes);
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        resample_row_v5_scalar(r0, r1, r2, r3, r4, d_row, w_slice, row_bytes);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn resample_row_h4_avx2(
    s_row: &[u8],
    d_row: &mut [u8],
    starts: &[usize],
    weights: &[i16],
    in_len: usize,
) {
    use std::arch::x86_64::*;

    let out_n = starts.len();
    assert!(
        in_len >= 4
            && s_row.len() >= in_len * 4
            && d_row.len() >= out_n * 4
            && weights.len() >= out_n * 4
    );

    let zero = _mm256_setzero_si256();
    let vround = _mm256_set1_epi32(FP_ROUND);
    let shuf01 = _mm256_setr_epi8(
        0, -1, 4, -1, 1, -1, 5, -1, 2, -1, 6, -1, 3, -1, 7, -1,
        0, -1, 4, -1, 1, -1, 5, -1, 2, -1, 6, -1, 3, -1, 7, -1,
    );
    let shuf23 = _mm256_setr_epi8(
        8, -1, 12, -1, 9, -1, 13, -1, 10, -1, 14, -1, 11, -1, 15, -1,
        8, -1, 12, -1, 9, -1, 13, -1, 10, -1, 14, -1, 11, -1, 15, -1,
    );

    let s_ptr = s_row.as_ptr();
    let d_ptr = d_row.as_mut_ptr();
    let w_base = weights.as_ptr();

    let mut vx = 0usize;
    while vx + 2 <= out_n {
        let xs0 = *starts.get_unchecked(vx);
        let xs1 = *starts.get_unchecked(vx + 1);
        debug_assert!(xs0 + 4 <= in_len && xs1 + 4 <= in_len);

        let lo = _mm_loadu_si128(s_ptr.add(xs0 * 4) as *const __m128i);
        let hi = _mm_loadu_si128(s_ptr.add(xs1 * 4) as *const __m128i);
        let v = _mm256_set_m128i(hi, lo);

        let pairs01 = _mm256_shuffle_epi8(v, shuf01);
        let pairs23 = _mm256_shuffle_epi8(v, shuf23);

        let w128 = _mm_loadu_si128(w_base.add(vx * 4) as *const __m128i);
        let w256 = _mm256_permute4x64_epi64::<0x50>(_mm256_castsi128_si256(w128));
        let vw01 = _mm256_shuffle_epi32::<0x00>(w256);
        let vw23 = _mm256_shuffle_epi32::<0x55>(w256);

        let acc = _mm256_add_epi32(
            _mm256_madd_epi16(pairs01, vw01),
            _mm256_madd_epi16(pairs23, vw23),
        );
        let shifted = _mm256_srai_epi32::<FP_SHIFT>(_mm256_add_epi32(acc, vround));
        let p16 = _mm256_packs_epi32(shifted, zero);
        let p8 = _mm256_packus_epi16(p16, zero);
        let p8_pair = _mm_unpacklo_epi32(
            _mm256_castsi256_si128(p8),
            _mm256_extracti128_si256::<1>(p8),
        );
        let out64 = (_mm_cvtsi128_si64(p8_pair) as u64) | 0xFF00_0000_FF00_0000u64;
        (d_ptr.add(vx * 4) as *mut u64).write_unaligned(out64);
        vx += 2;
    }

    if vx < out_n {
        resample_row_h4_sse2(
            s_row,
            &mut d_row[vx * 4..],
            &starts[vx..],
            &weights[vx * 4..],
            in_len,
        );
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn resample_row_v4_avx2(
    r0: &[u8],
    r1: &[u8],
    r2: &[u8],
    r3: &[u8],
    d_row: &mut [u8],
    w_slice: &[i16],
    row_bytes: usize,
) {
    use std::arch::x86_64::*;

    assert!(
        w_slice.len() >= 4
            && r0.len() >= row_bytes
            && r1.len() >= row_bytes
            && r2.len() >= row_bytes
            && r3.len() >= row_bytes
            && d_row.len() >= row_bytes
    );

    let w0 = w_slice[0];
    let w1 = w_slice[1];
    let w2 = w_slice[2];
    let w3 = w_slice[3];
    let zero = _mm256_setzero_si256();
    let vround = _mm256_set1_epi32(FP_ROUND);
    let vw01 = _mm256_set1_epi32(((w0 as u16 as u32) | ((w1 as u16 as u32) << 16)) as i32);
    let vw23 = _mm256_set1_epi32(((w2 as u16 as u32) | ((w3 as u16 as u32) << 16)) as i32);

    let p0 = r0.as_ptr();
    let p1 = r1.as_ptr();
    let p2 = r2.as_ptr();
    let p3 = r3.as_ptr();
    let pd = d_row.as_mut_ptr();

    let mut off = 0usize;
    while off + 32 <= row_bytes {
        let v0 = _mm256_loadu_si256(p0.add(off) as *const __m256i);
        let v1 = _mm256_loadu_si256(p1.add(off) as *const __m256i);
        let v2 = _mm256_loadu_si256(p2.add(off) as *const __m256i);
        let v3 = _mm256_loadu_si256(p3.add(off) as *const __m256i);

        let a0 = _mm256_unpacklo_epi8(v0, zero);
        let a1 = _mm256_unpacklo_epi8(v1, zero);
        let a2 = _mm256_unpacklo_epi8(v2, zero);
        let a3 = _mm256_unpacklo_epi8(v3, zero);
        let lo0 = _mm256_add_epi32(
            _mm256_madd_epi16(_mm256_unpacklo_epi16(a0, a1), vw01),
            _mm256_madd_epi16(_mm256_unpacklo_epi16(a2, a3), vw23),
        );
        let lo1 = _mm256_add_epi32(
            _mm256_madd_epi16(_mm256_unpackhi_epi16(a0, a1), vw01),
            _mm256_madd_epi16(_mm256_unpackhi_epi16(a2, a3), vw23),
        );
        let res_lo = _mm256_packs_epi32(
            _mm256_srai_epi32::<FP_SHIFT>(_mm256_add_epi32(lo0, vround)),
            _mm256_srai_epi32::<FP_SHIFT>(_mm256_add_epi32(lo1, vround)),
        );

        let b0 = _mm256_unpackhi_epi8(v0, zero);
        let b1 = _mm256_unpackhi_epi8(v1, zero);
        let b2 = _mm256_unpackhi_epi8(v2, zero);
        let b3 = _mm256_unpackhi_epi8(v3, zero);
        let hi0 = _mm256_add_epi32(
            _mm256_madd_epi16(_mm256_unpacklo_epi16(b0, b1), vw01),
            _mm256_madd_epi16(_mm256_unpacklo_epi16(b2, b3), vw23),
        );
        let hi1 = _mm256_add_epi32(
            _mm256_madd_epi16(_mm256_unpackhi_epi16(b0, b1), vw01),
            _mm256_madd_epi16(_mm256_unpackhi_epi16(b2, b3), vw23),
        );
        let res_hi = _mm256_packs_epi32(
            _mm256_srai_epi32::<FP_SHIFT>(_mm256_add_epi32(hi0, vround)),
            _mm256_srai_epi32::<FP_SHIFT>(_mm256_add_epi32(hi1, vround)),
        );

        _mm256_storeu_si256(
            pd.add(off) as *mut __m256i,
            _mm256_packus_epi16(res_lo, res_hi),
        );
        off += 32;
    }

    if off < row_bytes {
        resample_row_v4_sse2(
            &r0[off..],
            &r1[off..],
            &r2[off..],
            &r3[off..],
            &mut d_row[off..],
            w_slice,
            row_bytes - off,
        );
    }
}

#[cfg(target_arch = "x86_64")]
unsafe fn resample_row_h4_sse2(
    s_row: &[u8],
    d_row: &mut [u8],
    starts: &[usize],
    weights: &[i16],
    in_len: usize,
) {
    use std::arch::x86_64::*;

    let out_n = starts.len();
    assert!(
        in_len >= 4
            && s_row.len() >= in_len * 4
            && d_row.len() >= out_n * 4
            && weights.len() >= out_n * 4
    );

    let zero = _mm_setzero_si128();
    let vround = _mm_set1_epi32(FP_ROUND);
    let s_ptr = s_row.as_ptr();
    let d_ptr = d_row.as_mut_ptr();
    let w_base = weights.as_ptr();

    for vx in 0..out_n {
        let xs = *starts.get_unchecked(vx);
        debug_assert!(xs + 4 <= in_len);
        let v = _mm_loadu_si128(s_ptr.add(xs * 4) as *const __m128i);
        let p01 = _mm_unpacklo_epi8(v, zero);
        let p23 = _mm_unpackhi_epi8(v, zero);
        let pairs01 = _mm_unpacklo_epi16(p01, _mm_srli_si128::<8>(p01));
        let pairs23 = _mm_unpacklo_epi16(p23, _mm_srli_si128::<8>(p23));

        let wv = _mm_loadl_epi64(w_base.add(vx * 4) as *const __m128i);
        let vw01 = _mm_shuffle_epi32::<0x00>(wv);
        let vw23 = _mm_shuffle_epi32::<0x55>(wv);

        let acc = _mm_add_epi32(
            _mm_madd_epi16(pairs01, vw01),
            _mm_madd_epi16(pairs23, vw23),
        );
        let shifted = _mm_srai_epi32::<FP_SHIFT>(_mm_add_epi32(acc, vround));
        let packed16 = _mm_packs_epi32(shifted, zero);
        let packed8 = _mm_packus_epi16(packed16, zero);
        let out = (_mm_cvtsi128_si32(packed8) as u32) | 0xFF00_0000u32;
        (d_ptr.add(vx * 4) as *mut u32).write_unaligned(out);
    }
}

#[cfg(target_arch = "x86_64")]
unsafe fn resample_row_h5_sse2(
    s_row: &[u8],
    d_row: &mut [u8],
    starts: &[usize],
    weights: &[i16],
    in_len: usize,
) {
    use std::arch::x86_64::*;

    let out_n = starts.len();
    assert!(
        in_len >= 5
            && s_row.len() >= in_len * 4
            && d_row.len() >= out_n * 4
            && weights.len() >= out_n * 5
    );

    let zero = _mm_setzero_si128();
    let vround = _mm_set1_epi32(FP_ROUND);
    let s_ptr = s_row.as_ptr();
    let d_ptr = d_row.as_mut_ptr();
    let w_base = weights.as_ptr();

    for vx in 0..out_n {
        let xs = *starts.get_unchecked(vx);
        debug_assert!(xs + 5 <= in_len);
        let px_ptr = s_ptr.add(xs * 4);
        let v = _mm_loadu_si128(px_ptr as *const __m128i);
        let p01 = _mm_unpacklo_epi8(v, zero);
        let p23 = _mm_unpackhi_epi8(v, zero);
        let pairs01 = _mm_unpacklo_epi16(p01, _mm_srli_si128::<8>(p01));
        let pairs23 = _mm_unpacklo_epi16(p23, _mm_srli_si128::<8>(p23));

        let w_ptr = w_base.add(vx * 5);
        let wv = _mm_loadl_epi64(w_ptr as *const __m128i);
        let vw01 = _mm_shuffle_epi32::<0x00>(wv);
        let vw23 = _mm_shuffle_epi32::<0x55>(wv);

        let mut acc = _mm_add_epi32(
            _mm_madd_epi16(pairs01, vw01),
            _mm_madd_epi16(pairs23, vw23),
        );

        let v4 = _mm_cvtsi32_si128((px_ptr.add(16) as *const i32).read_unaligned());
        let p4 = _mm_unpacklo_epi16(_mm_unpacklo_epi8(v4, zero), zero);
        let vw4 = _mm_set1_epi32((*w_ptr.add(4) as u16 as u32) as i32);
        acc = _mm_add_epi32(acc, _mm_madd_epi16(p4, vw4));

        let shifted = _mm_srai_epi32::<FP_SHIFT>(_mm_add_epi32(acc, vround));
        let packed16 = _mm_packs_epi32(shifted, zero);
        let packed8 = _mm_packus_epi16(packed16, zero);
        let out = (_mm_cvtsi128_si32(packed8) as u32) | 0xFF00_0000u32;
        (d_ptr.add(vx * 4) as *mut u32).write_unaligned(out);
    }
}

#[cfg(target_arch = "x86_64")]
#[allow(clippy::too_many_arguments)]
unsafe fn resample_row_v4_sse2(
    r0: &[u8],
    r1: &[u8],
    r2: &[u8],
    r3: &[u8],
    d_row: &mut [u8],
    w_slice: &[i16],
    row_bytes: usize,
) {
    use std::arch::x86_64::*;

    assert!(
        w_slice.len() >= 4
            && r0.len() >= row_bytes
            && r1.len() >= row_bytes
            && r2.len() >= row_bytes
            && r3.len() >= row_bytes
            && d_row.len() >= row_bytes
    );

    let w0 = w_slice[0];
    let w1 = w_slice[1];
    let w2 = w_slice[2];
    let w3 = w_slice[3];
    let zero = _mm_setzero_si128();
    let vround = _mm_set1_epi32(FP_ROUND);
    let vw01 = _mm_set1_epi32(((w0 as u16 as u32) | ((w1 as u16 as u32) << 16)) as i32);
    let vw23 = _mm_set1_epi32(((w2 as u16 as u32) | ((w3 as u16 as u32) << 16)) as i32);

    let p0 = r0.as_ptr();
    let p1 = r1.as_ptr();
    let p2 = r2.as_ptr();
    let p3 = r3.as_ptr();
    let pd = d_row.as_mut_ptr();

    let mut off = 0usize;
    while off + 16 <= row_bytes {
        let v0 = _mm_loadu_si128(p0.add(off) as *const __m128i);
        let v1 = _mm_loadu_si128(p1.add(off) as *const __m128i);
        let v2 = _mm_loadu_si128(p2.add(off) as *const __m128i);
        let v3 = _mm_loadu_si128(p3.add(off) as *const __m128i);

        let a0 = _mm_unpacklo_epi8(v0, zero);
        let a1 = _mm_unpacklo_epi8(v1, zero);
        let a2 = _mm_unpacklo_epi8(v2, zero);
        let a3 = _mm_unpacklo_epi8(v3, zero);
        let lo0 = _mm_add_epi32(
            _mm_madd_epi16(_mm_unpacklo_epi16(a0, a1), vw01),
            _mm_madd_epi16(_mm_unpacklo_epi16(a2, a3), vw23),
        );
        let lo1 = _mm_add_epi32(
            _mm_madd_epi16(_mm_unpackhi_epi16(a0, a1), vw01),
            _mm_madd_epi16(_mm_unpackhi_epi16(a2, a3), vw23),
        );
        let res_lo = _mm_packs_epi32(
            _mm_srai_epi32::<FP_SHIFT>(_mm_add_epi32(lo0, vround)),
            _mm_srai_epi32::<FP_SHIFT>(_mm_add_epi32(lo1, vround)),
        );

        let b0 = _mm_unpackhi_epi8(v0, zero);
        let b1 = _mm_unpackhi_epi8(v1, zero);
        let b2 = _mm_unpackhi_epi8(v2, zero);
        let b3 = _mm_unpackhi_epi8(v3, zero);
        let hi0 = _mm_add_epi32(
            _mm_madd_epi16(_mm_unpacklo_epi16(b0, b1), vw01),
            _mm_madd_epi16(_mm_unpacklo_epi16(b2, b3), vw23),
        );
        let hi1 = _mm_add_epi32(
            _mm_madd_epi16(_mm_unpackhi_epi16(b0, b1), vw01),
            _mm_madd_epi16(_mm_unpackhi_epi16(b2, b3), vw23),
        );
        let res_hi = _mm_packs_epi32(
            _mm_srai_epi32::<FP_SHIFT>(_mm_add_epi32(hi0, vround)),
            _mm_srai_epi32::<FP_SHIFT>(_mm_add_epi32(hi1, vround)),
        );

        _mm_storeu_si128(pd.add(off) as *mut __m128i, _mm_packus_epi16(res_lo, res_hi));
        off += 16;
    }

    let w0i = w0 as i32;
    let w1i = w1 as i32;
    let w2i = w2 as i32;
    let w3i = w3 as i32;
    while off < row_bytes {
        let acc = r0[off] as i32 * w0i
            + r1[off] as i32 * w1i
            + r2[off] as i32 * w2i
            + r3[off] as i32 * w3i;
        d_row[off] = fp_clamp_u8(acc);
        off += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[allow(clippy::too_many_arguments)]
unsafe fn resample_row_v5_sse2(
    r0: &[u8],
    r1: &[u8],
    r2: &[u8],
    r3: &[u8],
    r4: &[u8],
    d_row: &mut [u8],
    w_slice: &[i16],
    row_bytes: usize,
) {
    use std::arch::x86_64::*;

    assert!(
        w_slice.len() >= 5
            && r0.len() >= row_bytes
            && r1.len() >= row_bytes
            && r2.len() >= row_bytes
            && r3.len() >= row_bytes
            && r4.len() >= row_bytes
            && d_row.len() >= row_bytes
    );

    let w0 = w_slice[0];
    let w1 = w_slice[1];
    let w2 = w_slice[2];
    let w3 = w_slice[3];
    let w4 = w_slice[4];
    let zero = _mm_setzero_si128();
    let vround = _mm_set1_epi32(FP_ROUND);
    let vw01 = _mm_set1_epi32(((w0 as u16 as u32) | ((w1 as u16 as u32) << 16)) as i32);
    let vw23 = _mm_set1_epi32(((w2 as u16 as u32) | ((w3 as u16 as u32) << 16)) as i32);
    let vw4 = _mm_set1_epi32((w4 as u16 as u32) as i32);

    let p0 = r0.as_ptr();
    let p1 = r1.as_ptr();
    let p2 = r2.as_ptr();
    let p3 = r3.as_ptr();
    let p4 = r4.as_ptr();
    let pd = d_row.as_mut_ptr();

    let mut off = 0usize;
    while off + 16 <= row_bytes {
        let v0 = _mm_loadu_si128(p0.add(off) as *const __m128i);
        let v1 = _mm_loadu_si128(p1.add(off) as *const __m128i);
        let v2 = _mm_loadu_si128(p2.add(off) as *const __m128i);
        let v3 = _mm_loadu_si128(p3.add(off) as *const __m128i);
        let v4 = _mm_loadu_si128(p4.add(off) as *const __m128i);

        let a0 = _mm_unpacklo_epi8(v0, zero);
        let a1 = _mm_unpacklo_epi8(v1, zero);
        let a2 = _mm_unpacklo_epi8(v2, zero);
        let a3 = _mm_unpacklo_epi8(v3, zero);
        let a4 = _mm_unpacklo_epi8(v4, zero);
        let lo0 = _mm_add_epi32(
            _mm_add_epi32(
                _mm_madd_epi16(_mm_unpacklo_epi16(a0, a1), vw01),
                _mm_madd_epi16(_mm_unpacklo_epi16(a2, a3), vw23),
            ),
            _mm_madd_epi16(_mm_unpacklo_epi16(a4, zero), vw4),
        );
        let lo1 = _mm_add_epi32(
            _mm_add_epi32(
                _mm_madd_epi16(_mm_unpackhi_epi16(a0, a1), vw01),
                _mm_madd_epi16(_mm_unpackhi_epi16(a2, a3), vw23),
            ),
            _mm_madd_epi16(_mm_unpackhi_epi16(a4, zero), vw4),
        );
        let res_lo = _mm_packs_epi32(
            _mm_srai_epi32::<FP_SHIFT>(_mm_add_epi32(lo0, vround)),
            _mm_srai_epi32::<FP_SHIFT>(_mm_add_epi32(lo1, vround)),
        );

        let b0 = _mm_unpackhi_epi8(v0, zero);
        let b1 = _mm_unpackhi_epi8(v1, zero);
        let b2 = _mm_unpackhi_epi8(v2, zero);
        let b3 = _mm_unpackhi_epi8(v3, zero);
        let b4 = _mm_unpackhi_epi8(v4, zero);
        let hi0 = _mm_add_epi32(
            _mm_add_epi32(
                _mm_madd_epi16(_mm_unpacklo_epi16(b0, b1), vw01),
                _mm_madd_epi16(_mm_unpacklo_epi16(b2, b3), vw23),
            ),
            _mm_madd_epi16(_mm_unpacklo_epi16(b4, zero), vw4),
        );
        let hi1 = _mm_add_epi32(
            _mm_add_epi32(
                _mm_madd_epi16(_mm_unpackhi_epi16(b0, b1), vw01),
                _mm_madd_epi16(_mm_unpackhi_epi16(b2, b3), vw23),
            ),
            _mm_madd_epi16(_mm_unpackhi_epi16(b4, zero), vw4),
        );
        let res_hi = _mm_packs_epi32(
            _mm_srai_epi32::<FP_SHIFT>(_mm_add_epi32(hi0, vround)),
            _mm_srai_epi32::<FP_SHIFT>(_mm_add_epi32(hi1, vround)),
        );

        _mm_storeu_si128(pd.add(off) as *mut __m128i, _mm_packus_epi16(res_lo, res_hi));
        off += 16;
    }

    let w0i = w0 as i32;
    let w1i = w1 as i32;
    let w2i = w2 as i32;
    let w3i = w3 as i32;
    let w4i = w4 as i32;
    while off < row_bytes {
        let acc = r0[off] as i32 * w0i
            + r1[off] as i32 * w1i
            + r2[off] as i32 * w2i
            + r3[off] as i32 * w3i
            + r4[off] as i32 * w4i;
        d_row[off] = fp_clamp_u8(acc);
        off += 1;
    }
}

#[allow(dead_code)]
fn resample_row_v4_scalar(
    r0: &[u8],
    r1: &[u8],
    r2: &[u8],
    r3: &[u8],
    d_row: &mut [u8],
    w_slice: &[i16],
    row_bytes: usize,
) {
    let w0 = w_slice[0] as i32;
    let w1 = w_slice[1] as i32;
    let w2 = w_slice[2] as i32;
    let w3 = w_slice[3] as i32;
    for i in 0..row_bytes {
        let acc = r0[i] as i32 * w0
            + r1[i] as i32 * w1
            + r2[i] as i32 * w2
            + r3[i] as i32 * w3;
        d_row[i] = fp_clamp_u8(acc);
    }
}

#[allow(dead_code)]
fn resample_row_v5_scalar(
    r0: &[u8],
    r1: &[u8],
    r2: &[u8],
    r3: &[u8],
    r4: &[u8],
    d_row: &mut [u8],
    w_slice: &[i16],
    row_bytes: usize,
) {
    let w0 = w_slice[0] as i32;
    let w1 = w_slice[1] as i32;
    let w2 = w_slice[2] as i32;
    let w3 = w_slice[3] as i32;
    let w4 = w_slice[4] as i32;
    for i in 0..row_bytes {
        let acc = r0[i] as i32 * w0
            + r1[i] as i32 * w1
            + r2[i] as i32 * w2
            + r3[i] as i32 * w3
            + r4[i] as i32 * w4;
        d_row[i] = fp_clamp_u8(acc);
    }
}

fn resample_row_vn_scalar(rows: &[u8], d_row: &mut [u8], w_slice: &[i16], row_bytes: usize) {
    for i in 0..row_bytes {
        let mut acc = 0i32;
        for (t, &wt) in w_slice.iter().enumerate() {
            acc += rows[t * row_bytes + i] as i32 * wt as i32;
        }
        d_row[i] = fp_clamp_u8(acc);
    }
}

#[allow(dead_code)]
#[inline]
fn resample_row_h4(s_row: &[u8], d_row: &mut [u8], starts: &[usize], weights: &[i16]) {
    for (vx, (&xs, w)) in starts.iter().zip(weights.chunks_exact(4)).enumerate() {
        let s = &s_row[xs * 4..(xs + 4) * 4];
        let w0 = w[0] as i32;
        let w1 = w[1] as i32;
        let w2 = w[2] as i32;
        let w3 = w[3] as i32;

        let b = s[0] as i32 * w0 + s[4] as i32 * w1 + s[8] as i32 * w2 + s[12] as i32 * w3;
        let g = s[1] as i32 * w0 + s[5] as i32 * w1 + s[9] as i32 * w2 + s[13] as i32 * w3;
        let r = s[2] as i32 * w0 + s[6] as i32 * w1 + s[10] as i32 * w2 + s[14] as i32 * w3;

        let d = &mut d_row[vx * 4..vx * 4 + 4];
        d[0] = fp_clamp_u8(b);
        d[1] = fp_clamp_u8(g);
        d[2] = fp_clamp_u8(r);
        d[3] = 0xFF;
    }
}

#[allow(dead_code)]
#[inline]
fn resample_row_h5(s_row: &[u8], d_row: &mut [u8], starts: &[usize], weights: &[i16]) {
    for (vx, (&xs, w)) in starts.iter().zip(weights.chunks_exact(5)).enumerate() {
        let s = &s_row[xs * 4..(xs + 5) * 4];
        let w0 = w[0] as i32;
        let w1 = w[1] as i32;
        let w2 = w[2] as i32;
        let w3 = w[3] as i32;
        let w4 = w[4] as i32;

        let b = s[0] as i32 * w0
            + s[4] as i32 * w1
            + s[8] as i32 * w2
            + s[12] as i32 * w3
            + s[16] as i32 * w4;
        let g = s[1] as i32 * w0
            + s[5] as i32 * w1
            + s[9] as i32 * w2
            + s[13] as i32 * w3
            + s[17] as i32 * w4;
        let r = s[2] as i32 * w0
            + s[6] as i32 * w1
            + s[10] as i32 * w2
            + s[14] as i32 * w3
            + s[18] as i32 * w4;

        let d = &mut d_row[vx * 4..vx * 4 + 4];
        d[0] = fp_clamp_u8(b);
        d[1] = fp_clamp_u8(g);
        d[2] = fp_clamp_u8(r);
        d[3] = 0xFF;
    }
}

#[inline]
fn resample_row_hn(s_row: &[u8], d_row: &mut [u8], starts: &[usize], weights: &[i16], taps: usize) {
    for (vx, (&xs, w)) in starts.iter().zip(weights.chunks_exact(taps)).enumerate() {
        let s = &s_row[xs * 4..(xs + taps) * 4];
        let mut b = 0i32;
        let mut g = 0i32;
        let mut r = 0i32;
        for (t, &wt) in w.iter().enumerate() {
            let wi = wt as i32;
            let o = t * 4;
            b += s[o] as i32 * wi;
            g += s[o + 1] as i32 * wi;
            r += s[o + 2] as i32 * wi;
        }
        let d = &mut d_row[vx * 4..vx * 4 + 4];
        d[0] = fp_clamp_u8(b);
        d[1] = fp_clamp_u8(g);
        d[2] = fp_clamp_u8(r);
        d[3] = 0xFF;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn tap_tables_sum_to_exact_fp_one_and_stay_in_bounds() {
        for (in_len, out_len) in [
            (1, 5),
            (2, 7),
            (1920, 1827),
            (1080, 1028),
            (1920, 320),
            (1280, 1920),
            (1080, 1080),
        ] {
            let tbl = TapTable::build(in_len, out_len);
            assert!(tbl.taps >= 1);
            assert_eq!(tbl.starts.len(), out_len as usize);
            assert_eq!(tbl.weights.len(), out_len as usize * tbl.taps);

            for (i, (&start, w)) in tbl
                .starts
                .iter()
                .zip(tbl.weights.chunks_exact(tbl.taps))
                .enumerate()
            {
                assert!(
                    start + tbl.taps <= in_len as usize,
                    "{in_len}->{out_len} out_i={i}: start={start} taps={} exceeds {in_len}",
                    tbl.taps
                );
                let sum: i32 = w.iter().map(|&v| v as i32).sum();
                assert_eq!(
                    sum, FP_ONE,
                    "{in_len}->{out_len} out_i={i}: weight sum {sum} != {FP_ONE}"
                );
            }
        }
    }

    #[test]
    fn solid_color_frame_preserves_exact_color_and_letterbox() {
        let src_w = 1920u32;
        let src_h = 1080u32;
        let dst_w = 1827u32;
        let dst_h = 1054u32;
        let scale = (dst_w as f64 / src_w as f64).min(dst_h as f64 / src_h as f64);
        let vp_w = ((src_w as f64 * scale).round() as u32).clamp(1, dst_w);
        let vp_h = ((src_h as f64 * scale).round() as u32).clamp(1, dst_h);
        let vp_x = ((dst_w - vp_w) / 2) as usize;
        let vp_y = ((dst_h - vp_h) / 2) as usize;

        let color = [42u8, 137u8, 219u8, 255u8];
        let mut src = vec![0u8; (src_w * src_h * 4) as usize];
        for px in src.chunks_exact_mut(4) {
            px.copy_from_slice(&color);
        }
        let mut dst = vec![0u8; (dst_w * dst_h * 4) as usize];

        let mut cache = ResampleCache::new();
        cache.resample_bgrx_into(&src, src_w, src_h, &mut dst, dst_w, vp_x, vp_y, vp_w, vp_h);

        for y in 0..dst_h as usize {
            for x in 0..dst_w as usize {
                let off = (y * dst_w as usize + x) * 4;
                let got = &dst[off..off + 4];
                if x >= vp_x && x < vp_x + vp_w as usize && y >= vp_y && y < vp_y + vp_h as usize {
                    assert_eq!(got, &color, "pixel mismatch at ({x}, {y})");
                } else {
                    assert_eq!(got, &[0, 0, 0, 0], "letterbox not black at ({x}, {y})");
                }
            }
        }
    }

    #[test]
    fn one_px_vertical_stem_never_drops_across_all_positions() {
        let src_w = 1920u32;
        let src_h = 8u32;
        let dst_w = 1827u32;
        let vp_w = 1827u32;
        let vp_h = 8u32;

        let mut src = vec![0u8; (src_w * src_h * 4) as usize];
        let mut dst = vec![0u8; (dst_w * vp_h * 4) as usize];
        let mut cache = ResampleCache::new();

        for sx in 0..src_w as usize {
            for y in 0..src_h as usize {
                let off = (y * src_w as usize + sx) * 4;
                src[off..off + 4].copy_from_slice(&[255, 255, 255, 255]);
            }

            cache.resample_bgrx_into(&src, src_w, src_h, &mut dst, dst_w, 0, 0, vp_w, vp_h);

            let row = &dst[0..(vp_w as usize) * 4];
            let max_luma = row.chunks_exact(4).map(|p| p[1]).max().unwrap_or(0);
            assert!(
                max_luma >= 128,
                "1px stem at sx={sx} vanished or dimmed too much (max_luma={max_luma})"
            );

            for y in 0..src_h as usize {
                let off = (y * src_w as usize + sx) * 4;
                src[off..off + 4].copy_from_slice(&[0, 0, 0, 255]);
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn sse2_matches_scalar_bit_exact() {
        for (src_w, src_h, vp_w, vp_h, expected_taps) in [
            (257u32, 65u32, 241u32, 61u32, Some(4usize)),
            (160u32, 90u32, 243u32, 137u32, Some(4usize)),
            (257u32, 65u32, 185u32, 47u32, None),
        ] {
            let mut src = vec![0u8; (src_w * src_h * 4) as usize];
            for (i, b) in src.iter_mut().enumerate() {
                *b = (i.wrapping_mul(173).wrapping_add(i >> 3) & 0xFF) as u8;
            }

            let x_table = TapTable::build(src_w, vp_w);
            let y_table = TapTable::build(src_h, vp_h);
            if let Some(t) = expected_taps {
                assert_eq!(x_table.taps, t);
                assert_eq!(y_table.taps, t);
            } else {
                assert!(x_table.taps >= 5, "expected multi-tap x, got {}", x_table.taps);
                assert!(y_table.taps >= 5, "expected multi-tap y, got {}", y_table.taps);
            }

            let src_row_bytes = (src_w as usize) * 4;
            let vp_row_bytes = (vp_w as usize) * 4;
            let mut inter = vec![0u8; (src_h as usize) * vp_row_bytes];
            for y in 0..(src_h as usize) {
                let s_row = &src[y * src_row_bytes..(y + 1) * src_row_bytes];
                let d_row = &mut inter[y * vp_row_bytes..(y + 1) * vp_row_bytes];
                match x_table.taps {
                    4 => resample_row_h4(s_row, d_row, &x_table.starts, &x_table.weights),
                    5 => resample_row_h5(s_row, d_row, &x_table.starts, &x_table.weights),
                    t => resample_row_hn(s_row, d_row, &x_table.starts, &x_table.weights, t),
                }
            }

            let mut expected = vec![0u8; (vp_h as usize) * vp_row_bytes];
            for (vy, &ys) in y_table.starts.iter().enumerate() {
                let d_row = &mut expected[vy * vp_row_bytes..(vy + 1) * vp_row_bytes];
                let w_slice = &y_table.weights[vy * y_table.taps..(vy + 1) * y_table.taps];
                let rows = &inter[ys * vp_row_bytes..(ys + y_table.taps) * vp_row_bytes];
                match y_table.taps {
                    4 => resample_row_v4_scalar(
                        &rows[0..vp_row_bytes],
                        &rows[vp_row_bytes..2 * vp_row_bytes],
                        &rows[2 * vp_row_bytes..3 * vp_row_bytes],
                        &rows[3 * vp_row_bytes..4 * vp_row_bytes],
                        d_row,
                        w_slice,
                        vp_row_bytes,
                    ),
                    5 => resample_row_v5_scalar(
                        &rows[0..vp_row_bytes],
                        &rows[vp_row_bytes..2 * vp_row_bytes],
                        &rows[2 * vp_row_bytes..3 * vp_row_bytes],
                        &rows[3 * vp_row_bytes..4 * vp_row_bytes],
                        &rows[4 * vp_row_bytes..5 * vp_row_bytes],
                        d_row,
                        w_slice,
                        vp_row_bytes,
                    ),
                    _ => resample_row_vn_scalar(rows, d_row, w_slice, vp_row_bytes),
                }
            }

            if x_table.taps == 4 && y_table.taps == 4 {
                let mut sse2_inter = vec![0u8; (src_h as usize) * vp_row_bytes];
                for y in 0..(src_h as usize) {
                    let s_row = &src[y * src_row_bytes..(y + 1) * src_row_bytes];
                    let d_row = &mut sse2_inter[y * vp_row_bytes..(y + 1) * vp_row_bytes];
                    unsafe {
                        resample_row_h4_sse2(
                            s_row,
                            d_row,
                            &x_table.starts,
                            &x_table.weights,
                            x_table.in_len,
                        );
                    }
                }
                let mut sse2_out = vec![0u8; (vp_h as usize) * vp_row_bytes];
                for (vy, &ys) in y_table.starts.iter().enumerate() {
                    let d_row = &mut sse2_out[vy * vp_row_bytes..(vy + 1) * vp_row_bytes];
                    let w_slice = &y_table.weights[vy * 4..(vy + 1) * 4];
                    let rows = &sse2_inter[ys * vp_row_bytes..(ys + 4) * vp_row_bytes];
                    unsafe {
                        resample_row_v4_sse2(
                            &rows[0..vp_row_bytes],
                            &rows[vp_row_bytes..2 * vp_row_bytes],
                            &rows[2 * vp_row_bytes..3 * vp_row_bytes],
                            &rows[3 * vp_row_bytes..4 * vp_row_bytes],
                            d_row,
                            w_slice,
                            vp_row_bytes,
                        );
                    }
                }
                assert_eq!(
                    sse2_out, expected,
                    "SSE2 4-tap output differed from scalar for {src_w}x{src_h} -> {vp_w}x{vp_h}"
                );
            }

            let mut got = vec![0u8; (vp_h as usize) * vp_row_bytes];
            let mut cache = ResampleCache::new();
            cache.resample_bgrx_into(&src, src_w, src_h, &mut got, vp_w, 0, 0, vp_w, vp_h);
            assert_eq!(
                got, expected,
                "SIMD ring-buffer output differed from scalar for {src_w}x{src_h} -> {vp_w}x{vp_h}"
            );
        }
    }

    #[test]
    fn bench_1080p_to_1827x1054_frame_time() {
        let src_w = 1920u32;
        let src_h = 1080u32;
        let dst_w = 1827u32;
        let dst_h = 1054u32;
        let scale = (dst_w as f64 / src_w as f64).min(dst_h as f64 / src_h as f64);
        let vp_w = ((src_w as f64 * scale).round() as u32).clamp(1, dst_w);
        let vp_h = ((src_h as f64 * scale).round() as u32).clamp(1, dst_h);
        let vp_x = ((dst_w - vp_w) / 2) as usize;
        let vp_y = ((dst_h - vp_h) / 2) as usize;

        let mut src = vec![0u8; (src_w * src_h * 4) as usize];
        for (i, b) in src.iter_mut().enumerate() {
            *b = (i.wrapping_mul(131) & 0xFF) as u8;
        }
        let mut dst = vec![0u8; (dst_w * dst_h * 4) as usize];
        let mut cache = ResampleCache::new();

        // Warm cache and allocator
        cache.resample_bgrx_into(&src, src_w, src_h, &mut dst, dst_w, vp_x, vp_y, vp_w, vp_h);
        let iters = if cfg!(debug_assertions) { 1u32 } else { 20u32 };
        let start = Instant::now();
        for _ in 0..iters {
            cache.resample_bgrx_into(&src, src_w, src_h, &mut dst, dst_w, vp_x, vp_y, vp_w, vp_h);
        }
        let avg_ms = start.elapsed().as_secs_f64() * 1000.0 / (iters as f64);
        println!(
            "Catmull-Rom {src_w}x{src_h} -> {vp_w}x{vp_h} (x_taps={}, y_taps={}): {avg_ms:.2} ms/frame",
            cache.x_table.taps, cache.y_table.taps
        );
        #[cfg(not(debug_assertions))]
        assert!(
            avg_ms < 12.0,
            "expected < 12 ms/frame in release, got {avg_ms:.2} ms"
        );
    }
}
