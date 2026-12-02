//! The toast card: a plain Win32 layered window, drawn with GDI and shown with
//! [`UpdateLayeredWindow`](https://learn.microsoft.com/en-us/windows/win32/api/winuser/nf-winuser-updatelayeredwindow).
//!
//! This is how a crosshair overlay stays above a game, so it is the same recipe: a pop-up with
//! `WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`,
//! its own message loop on its own thread, `SW_SHOWNOACTIVATE`, and the top-most place asserted
//! again while the card is up (some games take it back). Clicks pass through, it never takes
//! focus, and `WDA_EXCLUDEFROMCAPTURE` keeps it out of recordings and screenshots. No injection,
//! no hooks: public Win32 calls only.
//!
//! The card is opaque, so GDI can draw its text; a pass over the pixels then rounds the corners
//! and premultiplies, as a layered window with per-pixel alpha wants. The fade is the window's
//! constant alpha, stepped by a 16 ms timer.
//!
//! Limit: borderless and windowed games only. An exclusive-fullscreen game owns the display and
//! composites nothing over itself.

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::mpsc::channel;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER,
    BLENDFUNCTION, CLIP_DEFAULT_PRECIS, CreateCompatibleDC, CreateDIBSection, CreateFontW,
    DEFAULT_CHARSET, DIB_RGB_COLORS, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX,
    DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, GdiFlush, GetDC, GetMonitorInfoW,
    HBITMAP, HDC, HGDIOBJ, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    OUT_DEFAULT_PRECIS, ReleaseDC, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    GetDpiForMonitor, GetDpiForSystem, GetDpiForWindow, MDT_EFFECTIVE_DPI,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWL_EXSTYLE,
    GetForegroundWindow, GetMessageW, GetWindowLongPtrW, HTCLIENT, HTTRANSPARENT, HWND_TOPMOST,
    KillTimer, MA_NOACTIVATE, MSG, PostMessageW, RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetTimer,
    SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage,
    ULW_ALPHA, UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_LBUTTONDOWN,
    WM_MOUSEACTIVATE, WM_NCHITTEST, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::w;

/// Card size and corner radius in logical pixels, and the gap from the screen's top-left corner.
const CARD_W: f32 = 300.0;
const CARD_H: f32 = 60.0;
const RADIUS: f32 = 10.0;
const MARGIN: f32 = 24.0;
/// The alert popup is larger than the card, and has a close button in its top-right corner.
const ALERT_W: f32 = 360.0;
const ALERT_H: f32 = 92.0;
const CLOSE_SIZE: f32 = 36.0;
/// Subtle vertical settle-in travel in logical pixels when enter motion is enabled.
const SETTLE_PX: f32 = 6.0;

const WM_SHOW: u32 = WM_APP + 1;
const TICK: usize = 1;
/// How often (in ticks, 16 ms each) the top-most place is asserted again.
const RAISE_EVERY: u32 = 10;

/// What a toast shows. Colours are `0xRRGGBB`.
#[derive(Clone, Debug)]
pub struct Toast {
    /// The bold first line.
    pub title: String,
    /// The smaller second line, if any.
    pub detail: Option<String>,
    /// The status dot.
    pub accent: u32,
    /// The card.
    pub background: u32,
    /// The 1 px outline.
    pub border: u32,
    /// The title.
    pub text: u32,
    /// The detail line.
    pub muted: u32,
    /// Time at full opacity.
    pub hold: Duration,
    /// Fade-in and fade-out, each. Zero shows and hides it at once.
    pub fade: Duration,
    /// A failure popup: larger, an alert icon, and a close (x) button. It takes clicks (the card
    /// does not), and a plain card can't replace it while it is up.
    pub alert: bool,
}

/// The toast waiting for the window thread to pick it up. A newer one replaces it.
static PENDING: Mutex<Option<Toast>> = Mutex::new(None);
/// The window, made once on its own thread. `Err` says why there is none.
static WINDOW: OnceLock<Result<isize, String>> = OnceLock::new();

/// Shows `toast`, replacing the one that is up.
///
/// # Errors
/// The window couldn't be made, or couldn't be excluded from capture. Nothing is shown then.
pub fn show(toast: Toast) -> Result<(), String> {
    let hwnd = WINDOW.get_or_init(spawn_window).as_ref().map_err(Clone::clone)?;
    let queued = {
        let mut guard = PENDING.lock().map_err(|e| e.to_string())?;
        enqueue_toast(&mut guard, toast)
    };
    if !queued {
        return Ok(());
    }
    // SAFETY: the window belongs to a thread that runs for the life of the process.
    unsafe { PostMessageW(Some(HWND(*hwnd as *mut c_void)), WM_SHOW, WPARAM(0), LPARAM(0)) }
        .map_err(|e| e.to_string())
}

/// Inserts `toast` into `slot`, except a non-alert toast never clobbers a pending alert.
fn enqueue_toast(slot: &mut Option<Toast>, toast: Toast) -> bool {
    if !toast.alert && slot.as_ref().is_some_and(|pending| pending.alert) {
        return false;
    }
    *slot = Some(toast);
    true
}

/// The overlay window, lazily spawning its thread on first use. Other Win32 helpers use it as an
/// owner window (for example, [`crate::notify::error`] before any toast has been shown).
pub(crate) fn window() -> Option<HWND> {
    WINDOW.get_or_init(spawn_window).as_ref().ok().map(|h| HWND(*h as *mut c_void))
}

/// Starts the window thread and waits for it to say whether the window exists.
fn spawn_window() -> Result<isize, String> {
    let (tx, rx) = channel();
    std::thread::Builder::new()
        .name("zc-toast".into())
        .spawn(move || {
            let made = make_window();
            let ok = made.is_ok();
            let _ = tx.send(made.map(|h| h.0 as isize));
            if ok {
                message_loop();
            }
        })
        .map_err(|e| e.to_string())?;
    rx.recv().map_err(|e| e.to_string())?
}

fn make_window() -> Result<HWND, String> {
    // SAFETY: plain window-class and window creation on this thread; every pointer passed is to a
    // value that lives across its call.
    unsafe {
        let inst = GetModuleHandleW(None).map_err(|e| e.to_string())?.into();
        let class = w!("ZeroClipToast");
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: inst,
            lpszClassName: class,
            ..Default::default()
        });
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class,
            w!(""),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            Some(inst),
            None,
        )
        .map_err(|e| e.to_string())?;
        // Before it is ever shown, so a capture never sees it. No affinity, no card.
        if let Err(e) = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) {
            let _ = DestroyWindow(hwnd);
            return Err(e.to_string());
        }
        Ok(hwnd)
    }
}

fn message_loop() {
    let mut msg = MSG::default();
    // SAFETY: the standard message loop, on the thread that made the window.
    unsafe {
        // -1 is an error, and `as_bool()` would treat it as true and spin.
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// The card on screen: its bitmap, and when it started.
struct Live {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    size: SIZE,
    at: POINT,
    scale: f32,
    started: Instant,
    hold: Duration,
    fade: Duration,
    ticks: u32,
    /// The close button's hit area in window pixels, for an alert.
    close: Option<RECT>,
    alert: bool,
}

impl Live {
    /// Frees the bitmap and its device context.
    fn free(self) {
        // SAFETY: these were created by `render` and are freed once, here.
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }

    /// `(alpha, y_offset_frac)` for how long the card has been up: in, hold, out. `None` once over.
    fn frame(&self) -> Option<(u8, f32)> {
        animation_frame(self.started.elapsed(), self.hold, self.fade)
    }

    /// Snapshot of the fields `present` needs, so `LIVE` is never held borrowed across Win32 calls.
    fn present_target(&self) -> PresentTarget {
        PresentTarget { dc: self.dc, size: self.size, at: self.at, scale: self.scale }
    }
}

#[derive(Clone, Copy)]
struct PresentTarget {
    dc: HDC,
    size: SIZE,
    at: POINT,
    scale: f32,
}

thread_local! {
    static LIVE: RefCell<Option<Live>> = const { RefCell::new(None) };
}

/// Computes `(alpha, y_offset_frac)` for the toast animation at `elapsed`, or `None` once done.
///
/// Enter uses cubic ease-out (`1 - (1 - t)^3`) with a `1.0 -> 0.0` vertical settle-in fraction;
/// exit uses a snappy quadratic fade-out (`(1 - t)^2`). Reduced motion (`fade == Duration::ZERO`)
/// and zero-duration edge cases are handled without division by zero.
fn animation_frame(elapsed: Duration, hold: Duration, fade: Duration) -> Option<(u8, f32)> {
    let total = hold.saturating_add(fade.saturating_mul(2));
    if elapsed >= total {
        return None;
    }
    if fade.is_zero() {
        return Some((255, 0.0));
    }
    let f = fade.as_secs_f32();
    if elapsed < fade {
        let t = (elapsed.as_secs_f32() / f).clamp(0.0, 1.0);
        let ease = 1.0 - (1.0 - t).powi(3);
        let alpha = (ease * 255.0).round().clamp(0.0, 255.0) as u8;
        Some((alpha, 1.0 - ease))
    } else if elapsed < fade.saturating_add(hold) {
        Some((255, 0.0))
    } else {
        let rem = ((total - elapsed).as_secs_f32() / f).clamp(0.0, 1.0);
        let alpha = (rem * rem * 255.0).round().clamp(0.0, 255.0) as u8;
        Some((alpha, 0.0))
    }
}

/// Computes the top-left screen coordinates of the toast card on a monitor at
/// `(monitor_left, monitor_top)` with logical `margin` and DPI `scale`.
fn toast_origin(monitor_left: i32, monitor_top: i32, margin: f32, scale: f32) -> (i32, i32) {
    let offset = (margin * scale).round() as i32;
    (monitor_left + offset, monitor_top + offset)
}

fn decode_lparam_point(lp: LPARAM) -> (i32, i32) {
    ((lp.0 & 0xFFFF) as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as i16 as i32)
}

fn point_in_rect(x: i32, y: i32, rect: RECT) -> bool {
    x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom
}

fn hit_test_close(screen_x: i32, screen_y: i32, card_origin: POINT, close: Option<RECT>) -> bool {
    let Some(rect) = close else { return false };
    point_in_rect(screen_x - card_origin.x, screen_y - card_origin.y, rect)
}

fn colorref(rgb: u32) -> COLORREF {
    COLORREF(((rgb & 0xFF) << 16) | (rgb & 0xFF00) | ((rgb >> 16) & 0xFF))
}

fn unpack_rgb(rgb: u32) -> (u8, u8, u8) {
    (((rgb >> 16) & 0xFF) as u8, ((rgb >> 8) & 0xFF) as u8, (rgb & 0xFF) as u8)
}

fn pack_bgra(a: u8, r: u8, g: u8, b: u8) -> u32 {
    ((a as u32) << 24) | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
}

/// Linearly blends `fg` (`0xRRGGBB`) over `bg` (`0xRRGGBB`) by `t` in `0.0..=1.0`.
fn blend_rgb(bg: u32, fg: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    let (br, bg_c, bb) = unpack_rgb(bg);
    let (fr, fg_c, fb) = unpack_rgb(fg);
    let r = (br as f32 * inv + fr as f32 * t).round().clamp(0.0, 255.0) as u8;
    let g = (bg_c as f32 * inv + fg_c as f32 * t).round().clamp(0.0, 255.0) as u8;
    let b = (bb as f32 * inv + fb as f32 * t).round().clamp(0.0, 255.0) as u8;
    pack_bgra(0, r, g, b)
}

/// Premultiplies `rgb` by `alpha` (`0.0..=1.0`) into `0xAARRGGBB` for `ULW_ALPHA`.
fn premultiply_bgra(rgb: u32, alpha: f32) -> u32 {
    let cov = alpha.clamp(0.0, 1.0);
    let (r, g, b) = unpack_rgb(rgb);
    let a = (cov * 255.0).round().clamp(0.0, 255.0) as u8;
    let pr = (r as f32 * cov).round().clamp(0.0, 255.0) as u8;
    let pg = (g as f32 * cov).round().clamp(0.0, 255.0) as u8;
    let pb = (b as f32 * cov).round().clamp(0.0, 255.0) as u8;
    pack_bgra(a, pr, pg, pb)
}

/// Exact signed distance from `(fx, fy)` to the rounded box `[0, w] x [0, h]` with radius `r`.
/// Negative inside, zero on the boundary, positive outside.
fn sdf_rounded_box(fx: f32, fy: f32, w: f32, h: f32, r: f32) -> f32 {
    let hx = w * 0.5;
    let hy = h * 0.5;
    let r = r.clamp(0.0, hx.min(hy));
    let qx = (fx - hx).abs() - (hx - r);
    let qy = (fy - hy).abs() - (hy - r);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

/// Anti-aliased coverage (`0.0..=1.0`) of a circle centered at `(cx, cy)` with `radius`.
fn sdf_circle_coverage(fx: f32, fy: f32, cx: f32, cy: f32, radius: f32) -> f32 {
    if radius <= 0.0 {
        return 0.0;
    }
    let d = (fx - cx).hypot(fy - cy) - radius;
    (0.5 - d).clamp(0.0, 1.0)
}

/// Paints an anti-aliased SDF circle of `diameter` at `(dx, dy)` onto a solid `bg` pixel buffer.
#[allow(clippy::too_many_arguments)]
fn paint_sdf_circle(
    pixels: &mut [u32],
    w: i32,
    h: i32,
    dx: i32,
    dy: i32,
    diameter: i32,
    fg: u32,
    bg: u32,
) {
    if diameter <= 0 || w <= 0 || h <= 0 {
        return;
    }
    let radius = diameter as f32 * 0.5;
    let cx = dx as f32 + radius;
    let cy = dy as f32 + radius;
    let x0 = (dx - 1).max(0);
    let y0 = (dy - 1).max(0);
    let x1 = (dx + diameter + 2).min(w);
    let y1 = (dy + diameter + 2).min(h);
    for y in y0..y1 {
        for x in x0..x1 {
            let cov = sdf_circle_coverage(x as f32 + 0.5, y as f32 + 0.5, cx, cy, radius);
            if cov > 0.0 {
                pixels[(y * w + x) as usize] = blend_rgb(bg, fg, cov);
            }
        }
    }
}

/// Applies the rounded-box SDF outer alpha, seamless 1 logical-px border ring around all edges
/// and corners, subtle 1 px top inner highlight, and premultiplied alpha to `pixels`.
fn finish_card_pixels(pixels: &mut [u32], w: i32, h: i32, scale: f32, border: u32) {
    if w <= 0 || h <= 0 {
        return;
    }
    let fw = w as f32;
    let fh = h as f32;
    let r = RADIUS * scale;
    let border_w = (1.0 * scale).max(1.0);
    let highlight_start = border_w;
    let highlight_end = border_w + (1.0 * scale).max(1.0);

    for y in 0..h {
        let y_lo = y as f32;
        let y_hi = y_lo + 1.0;
        let top_overlap = (y_hi.min(highlight_end) - y_lo.max(highlight_start)).clamp(0.0, 1.0);
        let fy = y_lo + 0.5;
        for x in 0..w {
            let fx = x as f32 + 0.5;
            let d = sdf_rounded_box(fx, fy, fw, fh, r);
            let outer_cov = (0.5 - d).clamp(0.0, 1.0);
            let inner_cov = (-border_w - d + 0.5).clamp(0.0, 1.0);
            let p = &mut pixels[(y * w + x) as usize];
            let lit = if top_overlap > 0.0 && inner_cov > 0.0 {
                blend_rgb(*p, 0xFFFFFF, 0.06 * top_overlap * inner_cov)
            } else {
                *p
            };
            let bordered = blend_rgb(lit, border, 1.0 - inner_cov);
            *p = premultiply_bgra(bordered, outer_cov);
        }
    }
}

struct TargetMonitor {
    origin: POINT,
    scale: f32,
}

/// Finds the monitor holding the foreground window and reads its effective DPI and origin.
fn foreground_monitor_target() -> TargetMonitor {
    // SAFETY: queries the foreground window, its nearest monitor, that monitor's bounds, and
    // its effective DPI; all out-pointers live on the stack for the duration of each call.
    unsafe {
        let fg = GetForegroundWindow();
        let monitor = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        let mut info =
            MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let (left, top) = if GetMonitorInfoW(monitor, &mut info).as_bool() {
            (info.rcMonitor.left, info.rcMonitor.top)
        } else {
            (0, 0)
        };
        let mut dpi_x = 0u32;
        let mut dpi_y = 0u32;
        let dpi = if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok()
            && dpi_x > 0
        {
            dpi_x
        } else {
            let win_dpi = if !fg.0.is_null() { GetDpiForWindow(fg) } else { 0 };
            if win_dpi > 0 { win_dpi } else { GetDpiForSystem() }
        };
        let scale = (dpi as f32 / 96.0).max(1.0);
        let (x, y) = toast_origin(left, top, MARGIN, scale);
        TargetMonitor { origin: POINT { x, y }, scale }
    }
}

/// Draws the card into a new bitmap.
fn render(toast: &Toast, target: TargetMonitor) -> Option<Live> {
    let scale = target.scale;
    let (cw, ch) = if toast.alert { (ALERT_W, ALERT_H) } else { (CARD_W, CARD_H) };
    let (w, h) = ((cw * scale).round() as i32, (ch * scale).round() as i32);
    // SAFETY: GDI calls on handles made here; the bitmap's pixels are read and written only
    // between `CreateDIBSection` and `DeleteObject`, within its `w * h` size, and flushed before
    // and after GDI text rendering so no Rust slice aliases GDI calls.
    unsafe {
        let screen = GetDC(None);
        let dc = CreateCompatibleDC((!screen.is_invalid()).then_some(screen));
        if dc.is_invalid() {
            if !screen.is_invalid() {
                ReleaseDC(None, screen);
            }
            return None;
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let made = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0);
        if !screen.is_invalid() {
            ReleaseDC(None, screen);
        }
        let Ok(bitmap) = made else {
            let _ = DeleteDC(dc);
            return None;
        };
        if bits.is_null() {
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(dc);
            return None;
        }
        let old = SelectObject(dc, bitmap.into());
        let _ = GdiFlush();

        let dot = ((if toast.alert { 28.0 } else { 10.0 }) * scale).round() as i32;
        let (dx, dy) = ((16.0 * scale).round() as i32, (h - dot) / 2);
        {
            let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), (w * h) as usize);
            pixels.fill(toast.background & 0x00FF_FFFF);
            paint_sdf_circle(pixels, w, h, dx, dy, dot, toast.accent, toast.background);
        }

        SetBkMode(dc, TRANSPARENT);
        let font_for = |px: f32, weight: i32| {
            CreateFontW(
                -((px * scale).round() as i32),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                OUT_DEFAULT_PRECIS,
                CLIP_DEFAULT_PRECIS,
                ANTIALIASED_QUALITY,
                0,
                w!("Segoe UI"),
            )
        };
        let centered = |dc: HDC, text: &str, px: f32, rgb: u32, mut rect: RECT| {
            let font = font_for(px, 700);
            let before = SelectObject(dc, font.into());
            SetTextColor(dc, colorref(rgb));
            let mut wide: Vec<u16> = text.encode_utf16().collect();
            DrawTextW(
                dc,
                &mut wide,
                &mut rect,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
            SelectObject(dc, before);
            let _ = DeleteObject(font.into());
        };
        let mut close = None;
        let mut right_pad = (12.0 * scale).round() as i32;
        if toast.alert {
            let glyph = RECT { left: dx, top: dy, right: dx + dot, bottom: dy + dot };
            centered(dc, "!", 17.0, toast.background, glyph);
            let pad_edge = (4.0 * scale).round() as i32;
            let side = (CLOSE_SIZE * scale).round() as i32;
            let hit = RECT {
                left: w - side - pad_edge,
                top: pad_edge,
                right: w - pad_edge,
                bottom: pad_edge + side,
            };
            centered(dc, "×", 22.0, toast.muted, hit);
            close = Some(hit);
            right_pad = side + pad_edge * 2;
        }

        // The text: a semibold title, and a smaller muted line under it.
        let left = dx + dot + (12.0 * scale).round() as i32;
        let line = |dc: HDC, text: &str, px: f32, weight: i32, rgb: u32, top: i32, bottom: i32| {
            let font = font_for(px, weight);
            let before = SelectObject(dc, font.into());
            SetTextColor(dc, colorref(rgb));
            let mut rect = RECT { left, top, right: w - right_pad, bottom };
            let mut wide: Vec<u16> = text.encode_utf16().collect();
            DrawTextW(
                dc,
                &mut wide,
                &mut rect,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
            );
            SelectObject(dc, before);
            let _ = DeleteObject(font.into());
        };
        let pad = (8.0 * scale).round() as i32;
        match &toast.detail {
            Some(detail) => {
                line(dc, &toast.title, 15.0, 600, toast.text, pad, h / 2 + (2.0 * scale) as i32);
                line(dc, detail, 12.0, 400, toast.muted, h / 2, h - pad);
            }
            None => line(dc, &toast.title, 15.0, 600, toast.text, 0, h),
        }
        let _ = GdiFlush();

        {
            let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), (w * h) as usize);
            finish_card_pixels(pixels, w, h, scale, toast.border);
        }

        Some(Live {
            dc,
            bitmap,
            old,
            size: SIZE { cx: w, cy: h },
            at: target.origin,
            scale,
            started: Instant::now(),
            hold: toast.hold,
            fade: toast.fade,
            ticks: 0,
            close,
            alert: toast.alert,
        })
    }
}

/// Puts the card on screen at constant alpha `alpha` and vertical settle offset fraction.
fn present(hwnd: HWND, target: PresentTarget, alpha: u8, y_offset_frac: f32) {
    let at = POINT {
        x: target.at.x,
        y: target.at.y + (y_offset_frac * SETTLE_PX * target.scale).round() as i32,
    };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: alpha,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };
    // SAFETY: `hwnd` is our window; the pointers are to locals and `target.dc` is owned by the
    // live bitmap on this thread; the screen DC is released right after when valid.
    unsafe {
        let screen = GetDC(None);
        let _ = UpdateLayeredWindow(
            hwnd,
            (!screen.is_invalid()).then_some(screen),
            Some(&at),
            Some(&target.size),
            Some(target.dc),
            Some(&POINT::default()),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );
        if !screen.is_invalid() {
            ReleaseDC(None, screen);
        }
    }
}

fn raise(hwnd: HWND) {
    // SAFETY: `hwnd` is our window; no move, resize or activation, only the z-order changes.
    let _ = unsafe {
        SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE)
    };
}

/// Hides the card and frees its bitmap.
fn dismiss(hwnd: HWND) {
    // SAFETY: `hwnd` is our window.
    unsafe {
        let _ = KillTimer(Some(hwnd), TICK);
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
    if let Some(old) = LIVE.with(|cell| cell.try_borrow_mut().ok().and_then(|mut l| l.take())) {
        old.free();
    }
}

/// Window procedure for the overlay toast window.
///
/// # Safety
/// Invoked by Win32 message dispatch on the `zc-toast` thread with a valid window handle and
/// message parameters. Never panics across the FFI boundary.
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_SHOW => {
            let toast = PENDING.lock().ok().and_then(|mut p| p.take());
            let Some(toast) = toast else { return LRESULT(0) };
            // A plain card never knocks an alert off the screen.
            let alert_up = LIVE.with(|cell| {
                cell.try_borrow()
                    .ok()
                    .is_some_and(|l| l.as_ref().is_some_and(|l| l.alert && l.frame().is_some()))
            });
            if alert_up && !toast.alert {
                return LRESULT(0);
            }
            let target = foreground_monitor_target();
            let Some(live) = render(&toast, target) else { return LRESULT(0) };
            // An alert takes clicks only on its close button; a card passes everything through.
            // SAFETY: reads and writes our own window's extended style and flushes frame change.
            unsafe {
                let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                let clicks = WS_EX_TRANSPARENT.0 as isize;
                let ex = if toast.alert { ex & !clicks } else { ex | clicks };
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            }
            let (alpha, y_off) = live.frame().unwrap_or((255, 0.0));
            present(hwnd, live.present_target(), alpha, y_off);
            // SAFETY: `hwnd` is our window. SW_SHOWNOACTIVATE shows it without taking focus.
            unsafe {
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                SetTimer(Some(hwnd), TICK, 16, None);
            }
            raise(hwnd);
            let old = LIVE.with(|cell| match cell.try_borrow_mut() {
                Ok(mut slot) => slot.replace(live),
                Err(_) => {
                    live.free();
                    None
                }
            });
            if let Some(old) = old {
                old.free();
            }
            LRESULT(0)
        }
        WM_TIMER if wp.0 == TICK => {
            // Compute the step and release the `LIVE` borrow BEFORE calling `UpdateLayeredWindow`
            // or `SetWindowPos`, either of which can synchronously re-enter `wndproc`.
            let step = LIVE.with(|cell| {
                let Ok(mut slot) = cell.try_borrow_mut() else { return None };
                let Some(live) = slot.as_mut() else { return Some((true, None, false)) };
                live.ticks += 1;
                match live.frame() {
                    Some((alpha, y_off)) => {
                        let frame = (live.present_target(), alpha, y_off);
                        // Some games take the top-most place back; get above them again.
                        let should_raise = live.ticks.is_multiple_of(RAISE_EVERY);
                        Some((false, Some(frame), should_raise))
                    }
                    None => Some((true, None, false)),
                }
            });
            if let Some((done, frame, should_raise)) = step {
                if let Some((target, alpha, y_off)) = frame {
                    present(hwnd, target, alpha, y_off);
                }
                if should_raise {
                    raise(hwnd);
                }
                if done {
                    dismiss(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => {
            let (sx, sy) = decode_lparam_point(lp);
            let on_close = LIVE.with(|cell| {
                cell.try_borrow().ok().is_some_and(|l| {
                    l.as_ref().is_some_and(|live| {
                        live.alert
                            && live.frame().is_some()
                            && hit_test_close(sx, sy, live.at, live.close)
                    })
                })
            });
            LRESULT(if on_close { HTCLIENT as isize } else { HTTRANSPARENT as isize })
        }
        WM_LBUTTONDOWN => {
            // The click's position is the low and high words of `lp`, in client pixels.
            let (x, y) = decode_lparam_point(lp);
            let hit = LIVE.with(|cell| {
                cell.try_borrow().ok().is_some_and(|l| {
                    l.as_ref().and_then(|l| l.close).is_some_and(|r| point_in_rect(x, y, r))
                })
            });
            if hit {
                dismiss(hwnd);
            }
            LRESULT(0)
        }
        // SAFETY: the default handling of a message this window doesn't deal with.
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_toast(alert: bool) -> Toast {
        Toast {
            title: "Test".into(),
            detail: None,
            accent: 0x2DD4BF,
            background: 0x18181E,
            border: 0x3E3E4C,
            text: 0xF3F3F6,
            muted: 0x8A8A98,
            hold: Duration::from_secs(2),
            fade: Duration::from_millis(200),
            alert,
        }
    }

    #[test]
    fn toast_origin_places_card_on_target_monitor_with_dpi_scale() {
        assert_eq!(toast_origin(0, 0, 24.0, 1.0), (24, 24));
        assert_eq!(toast_origin(1920, 0, 24.0, 1.5), (1956, 36));
        assert_eq!(toast_origin(-2560, -1440, 24.0, 2.0), (-2512, -1392));
    }

    #[test]
    fn hit_test_close_only_accepts_close_rect_relative_to_origin() {
        let origin = POINT { x: 1944, y: 24 };
        let close = Some(RECT { left: 320, top: 4, right: 356, bottom: 40 });
        assert!(hit_test_close(1944 + 320, 24 + 4, origin, close));
        assert!(hit_test_close(1944 + 355, 24 + 39, origin, close));
        assert!(!hit_test_close(1944 + 356, 24 + 40, origin, close));
        assert!(!hit_test_close(1944 + 100, 24 + 20, origin, close));
        assert!(!hit_test_close(1944 + 330, 24 + 20, origin, None));
    }

    #[test]
    fn sdf_rounded_box_and_circle_coverage_are_smooth() {
        // Center of box is strictly inside (negative distance).
        assert!(sdf_rounded_box(150.0, 30.0, 300.0, 60.0, 10.0) < -10.0);
        // Far outside corner is positive.
        assert!(sdf_rounded_box(0.5, 0.5, 300.0, 60.0, 10.0) > 1.0);
        // Circle center has full coverage; outside has zero; boundary is anti-aliased.
        assert_eq!(sdf_circle_coverage(10.0, 10.0, 10.0, 10.0, 5.0), 1.0);
        assert_eq!(sdf_circle_coverage(20.0, 10.0, 10.0, 10.0, 5.0), 0.0);
        let edge = sdf_circle_coverage(15.0, 10.0, 10.0, 10.0, 5.0);
        assert!((edge - 0.5).abs() < 1e-4, "edge={edge}");
    }

    #[test]
    fn finish_card_pixels_preserves_rounded_corner_border_and_transparent_outside() {
        let (w, h) = (60, 40);
        let bg = 0x101018;
        let border = 0xFF0000;
        let mut pixels = vec![bg; (w * h) as usize];
        finish_card_pixels(&mut pixels, w, h, 1.0, border);

        // Outer corner (0, 0) lies outside the rounded corner arc -> alpha == 0.
        assert_eq!(pixels[0] >> 24, 0);
        // Straight top border pixel (w / 2, 0) has full alpha and border color.
        let top_mid = pixels[(w / 2) as usize];
        assert_eq!(top_mid >> 24, 255);
        assert_eq!(top_mid & 0x00FF_FFFF, border);
        // Top inner highlight row (w / 2, 1) is subtly brighter than base bg.
        let highlight = pixels[(w + w / 2) as usize];
        assert_eq!(highlight >> 24, 255);
        assert!((highlight & 0xFF) > (bg & 0xFF));
        // Outer rounded corner pixel (2, 3) has partial anti-aliased alpha and border tint.
        let arc = pixels[(3 * w + 2) as usize];
        assert!((arc >> 24) > 0 && (arc >> 24) < 255, "alpha={}", arc >> 24);
        assert!(((arc >> 16) & 0xFF) > 0);
        // Inner rounded corner border pixel (3, 3) keeps the border ring around the curve.
        let corner_border = pixels[(3 * w + 3) as usize];
        assert_eq!(corner_border >> 24, 255);
        assert!(((corner_border >> 16) & 0xFF) > 0);
        // Interior pixel has full alpha and untouched background.
        let center = pixels[((h / 2) * w + w / 2) as usize];
        assert_eq!(center, 0xFF00_0000 | bg);
    }

    #[test]
    fn paint_sdf_circle_blends_without_black_outline() {
        let (w, h) = (30, 30);
        let bg = 0x202020;
        let fg = 0x2DD4BF;
        let mut pixels = vec![bg; (w * h) as usize];
        paint_sdf_circle(&mut pixels, w, h, 10, 10, 10, fg, bg);

        let center = pixels[(15 * w + 15) as usize];
        assert_eq!(center, fg);
        // Outside circle stays background, never blackened.
        assert_eq!(pixels[0], bg);
    }

    #[test]
    fn animation_frame_handles_motion_reduced_motion_and_zero_durations() {
        let hold = Duration::from_millis(1000);
        let fade = Duration::from_millis(200);

        // Enter start: alpha 0, full settle offset 1.0.
        assert_eq!(animation_frame(Duration::ZERO, hold, fade), Some((0, 1.0)));
        // Enter midpoint (t = 0.5): cubic ease-out 1 - 0.5^3 = 0.875.
        let (mid_a, mid_y) = animation_frame(Duration::from_millis(100), hold, fade).unwrap();
        assert_eq!(mid_a, 223);
        assert!((mid_y - 0.125).abs() < 1e-4, "mid_y={mid_y}");
        // Hold: full opacity, settled.
        assert_eq!(animation_frame(Duration::from_millis(500), hold, fade), Some((255, 0.0)));
        // Exit midpoint (rem = 0.5): quadratic snappy fade 0.25 * 255 = 64.
        assert_eq!(animation_frame(Duration::from_millis(1300), hold, fade), Some((64, 0.0)));
        // Complete.
        assert_eq!(animation_frame(Duration::from_millis(1400), hold, fade), None);

        // Reduced motion (fade == ZERO): instant 255 and zero offset, no NaN.
        assert_eq!(animation_frame(Duration::ZERO, hold, Duration::ZERO), Some((255, 0.0)));
        assert_eq!(animation_frame(hold, hold, Duration::ZERO), None);

        // Zero hold & zero fade: immediately done, no division by zero.
        assert_eq!(animation_frame(Duration::ZERO, Duration::ZERO, Duration::ZERO), None);
    }

    #[test]
    fn enqueue_toast_does_not_let_plain_toast_clobber_pending_alert() {
        let mut slot = None;
        assert!(enqueue_toast(&mut slot, sample_toast(true)));
        assert!(!enqueue_toast(&mut slot, sample_toast(false)));
        assert!(slot.as_ref().is_some_and(|t| t.alert));

        // A newer alert can replace an older pending alert.
        let mut newer_alert = sample_toast(true);
        newer_alert.title = "Newer".into();
        assert!(enqueue_toast(&mut slot, newer_alert));
        assert_eq!(slot.as_ref().map(|t| t.title.as_str()), Some("Newer"));
    }
}
