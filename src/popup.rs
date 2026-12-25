use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::{self, null, null_mut};
use std::time::{Duration, Instant};

use chrono::Utc;
use tiny_skia::{Color, FillRule, Paint, Path, PathBuilder, Pixmap, Transform};
use windows_sys::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    DwmSetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, BeginPaint, CLEARTYPE_QUALITY,
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DEFAULT_CHARSET, DIB_RGB_COLORS,
    DT_END_ELLIPSIS, DT_LEFT, DT_RIGHT, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject,
    DrawTextW, EndPaint, FW_BOLD, FW_NORMAL, FW_SEMIBOLD, GetMonitorInfoW, HBITMAP, HDC, HFONT,
    HGDIOBJ, InvalidateRect, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, PAINTSTRUCT,
    SRCCOPY, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CS_DROPSHADOW, CreateWindowExW, DefWindowProcW, DestroyWindow, HWND_TOPMOST, IsWindowVisible,
    KillTimer, PostMessageW, RegisterClassW, SW_HIDE, SW_SHOW, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOZORDER, SetForegroundWindow, SetTimer, SetWindowPos, ShowWindow, WA_INACTIVE,
    WM_ACTIVATE, WM_ERASEBKGND, WM_KEYDOWN, WM_PAINT, WM_TIMER, WNDCLASSW, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_POPUP,
};

use crate::icon::{quota_display_rgba, render_rings_pixmap};
use crate::quota::{QuotaBucket, QuotaSnapshot, format_countdown, format_duration_short, format_reset_clock};

/// Custom Win32 message used to wake the main message loop when events arrive.
pub const WM_APP_WAKE: u32 = 0x8000 + 1; // WM_APP + 1

const TIMER_REFRESH_COUNTDOWN: usize = 1;
const COUNTDOWN_REFRESH_MS: u32 = 15_000;
const DEBOUNCE_MS: u64 = 250;

const CARD_WIDTH_LOGICAL: f32 = 292.0;
const CARD_HEIGHT_NORMAL_LOGICAL: f32 = 172.0;
const CARD_HEIGHT_STALE_LOGICAL: f32 = 194.0;
const TASKBAR_MARGIN_LOGICAL: f32 = 10.0;
const SCREEN_MARGIN_LOGICAL: f32 = 8.0;

struct Palette {
    bg: (u8, u8, u8),
    border: (u8, u8, u8),
    track: (u8, u8, u8),
    text_primary: (u8, u8, u8),
    text_muted: (u8, u8, u8),
    accent_stale: (u8, u8, u8),
}

impl Palette {
    fn for_theme(light: bool) -> Self {
        if light {
            Self {
                bg: (249, 250, 251),
                border: (226, 229, 234),
                track: (229, 231, 235),
                text_primary: (24, 24, 27),
                text_muted: (100, 108, 120),
                accent_stale: (180, 105, 9),
            }
        } else {
            Self {
                bg: (30, 31, 34),
                border: (52, 55, 62),
                track: (50, 53, 60),
                text_primary: (243, 244, 246),
                text_muted: (156, 163, 175),
                accent_stale: (245, 158, 11),
            }
        }
    }
}

struct PopupState {
    snapshot: QuotaSnapshot,
    last_inactive_hide: Option<Instant>,
    last_anchor: Option<(i32, i32)>,
    light_theme: bool,
}

thread_local! {
    static POPUP_STATE: RefCell<Option<PopupState>> = const { RefCell::new(None) };
}

pub struct PopupWindow {
    hwnd: HWND,
}

impl PopupWindow {
    pub fn new(initial_snapshot: QuotaSnapshot) -> Result<Self, String> {
        let light_theme = is_light_theme();
        POPUP_STATE.with(|cell| {
            *cell.borrow_mut() = Some(PopupState {
                snapshot: initial_snapshot,
                last_inactive_hide: None,
                last_anchor: None,
                light_theme,
            });
        });

        let class_name = to_wide("AgyQuotaTrayPopupClass");
        let hinstance = unsafe { GetModuleHandleW(null()) };

        let wc = WNDCLASSW {
            style: CS_DROPSHADOW,
            lpfnWndProc: Some(popup_wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: null_mut(),
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: class_name.as_ptr(),
        };

        let atom = unsafe { RegisterClassW(&wc) };
        if atom == 0 {
            return Err("RegisterClassW failed for popup window".to_string());
        }

        let title = to_wide("Antigravity Quota");
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                class_name.as_ptr(),
                title.as_ptr(),
                WS_POPUP,
                0,
                0,
                CARD_WIDTH_LOGICAL as i32,
                CARD_HEIGHT_NORMAL_LOGICAL as i32,
                null_mut(),
                null_mut(),
                hinstance,
                null(),
            )
        };

        if hwnd.is_null() {
            return Err("CreateWindowExW failed for popup window".to_string());
        }

        apply_dwm_attributes(hwnd, light_theme);

        Ok(Self { hwnd })
    }

    /// Returns the raw window handle as `usize` so background threads can safely
    /// post `WM_APP_WAKE` notifications.
    pub fn wake_handle(&self) -> usize {
        self.hwnd as usize
    }

    /// Updates the cached snapshot and repaints immediately if the popup is visible.
    pub fn update_snapshot(&self, snapshot: QuotaSnapshot) {
        let needs_footer_old = POPUP_STATE.with(|cell| {
            cell.borrow()
                .as_ref()
                .is_some_and(|s| has_footer(&s.snapshot))
        });
        let needs_footer_new = has_footer(&snapshot);

        POPUP_STATE.with(|cell| {
            if let Some(state) = cell.borrow_mut().as_mut() {
                state.snapshot = snapshot;
            }
        });

        if unsafe { IsWindowVisible(self.hwnd) } != 0 {
            if needs_footer_old != needs_footer_new {
                let scale = dpi_scale(self.hwnd);
                let (w, h) = card_pixel_size(needs_footer_new, scale);
                let anchor = POPUP_STATE.with(|cell| cell.borrow().as_ref().and_then(|s| s.last_anchor));
                if let Some((ax, ay)) = anchor {
                    let (x, y) = compute_popup_pos(ax, ay, w, h, scale);
                    unsafe {
                        SetWindowPos(self.hwnd, HWND_TOPMOST, x, y, w, h, SWP_NOACTIVATE);
                    }
                } else {
                    unsafe {
                        SetWindowPos(
                            self.hwnd,
                            HWND_TOPMOST,
                            0,
                            0,
                            w,
                            h,
                            SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                }
            }
            unsafe {
                InvalidateRect(self.hwnd, null(), 0);
            }
        }
    }

    /// Shows the popup near `(anchor_x, anchor_y)` in physical screen coordinates,
    /// or hides it if already visible.
    pub fn toggle_at(&self, anchor_x: i32, anchor_y: i32, snapshot: &QuotaSnapshot) {
        if unsafe { IsWindowVisible(self.hwnd) } != 0 {
            hide_popup(self.hwnd, false);
            return;
        }

        let debounced = POPUP_STATE.with(|cell| {
            cell.borrow()
                .as_ref()
                .and_then(|s| s.last_inactive_hide)
                .is_some_and(|t| t.elapsed() < Duration::from_millis(DEBOUNCE_MS))
        });
        if debounced {
            return;
        }

        let light_theme = is_light_theme();
        apply_dwm_attributes(self.hwnd, light_theme);

        POPUP_STATE.with(|cell| {
            if let Some(state) = cell.borrow_mut().as_mut() {
                state.snapshot = snapshot.clone();
                state.last_anchor = Some((anchor_x, anchor_y));
                state.light_theme = light_theme;
            }
        });

        let scale = dpi_scale(self.hwnd);
        let (w, h) = card_pixel_size(has_footer(snapshot), scale);
        let (x, y) = compute_popup_pos(anchor_x, anchor_y, w, h, scale);

        unsafe {
            SetWindowPos(self.hwnd, HWND_TOPMOST, x, y, w, h, SWP_NOACTIVATE);
            InvalidateRect(self.hwnd, null(), 0);
            ShowWindow(self.hwnd, SW_SHOW);
            SetForegroundWindow(self.hwnd);
            SetTimer(self.hwnd, TIMER_REFRESH_COUNTDOWN, COUNTDOWN_REFRESH_MS, None);
        }
    }

    pub fn hide(&self) {
        hide_popup(self.hwnd, false);
    }
}

impl Drop for PopupWindow {
    fn drop(&mut self) {
        if !self.hwnd.is_null() {
            unsafe {
                KillTimer(self.hwnd, TIMER_REFRESH_COUNTDOWN);
                DestroyWindow(self.hwnd);
            }
            self.hwnd = null_mut();
        }
    }
}

pub fn post_wake(wake_handle: usize) {
    if wake_handle != 0 {
        unsafe {
            PostMessageW(wake_handle as HWND, WM_APP_WAKE, 0, 0);
        }
    }
}

fn hide_popup(hwnd: HWND, from_deactivate: bool) {
    unsafe {
        KillTimer(hwnd, TIMER_REFRESH_COUNTDOWN);
        ShowWindow(hwnd, SW_HIDE);
    }
    if from_deactivate {
        POPUP_STATE.with(|cell| {
            if let Some(state) = cell.borrow_mut().as_mut() {
                state.last_inactive_hide = Some(Instant::now());
            }
        });
    }
}

fn has_footer(snapshot: &QuotaSnapshot) -> bool {
    snapshot.stale && snapshot.data.is_some()
}

fn card_pixel_size(show_footer: bool, scale: f32) -> (i32, i32) {
    let logical_h = if show_footer {
        CARD_HEIGHT_STALE_LOGICAL
    } else {
        CARD_HEIGHT_NORMAL_LOGICAL
    };
    (
        (CARD_WIDTH_LOGICAL * scale).round() as i32,
        (logical_h * scale).round() as i32,
    )
}

fn compute_popup_pos(anchor_x: i32, anchor_y: i32, w: i32, h: i32, scale: f32) -> (i32, i32) {
    let mut work = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    };
    let pt = POINT {
        x: anchor_x,
        y: anchor_y,
    };
    let monitor = unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) };
    if !monitor.is_null() {
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            rcMonitor: work,
            rcWork: work,
            dwFlags: 0,
        };
        if unsafe { GetMonitorInfoW(monitor, &mut info) } != 0 {
            work = info.rcWork;
        }
    }

    let screen_margin = (SCREEN_MARGIN_LOGICAL * scale).round() as i32;
    let taskbar_margin = (TASKBAR_MARGIN_LOGICAL * scale).round() as i32;

    let min_x = work.left + screen_margin;
    let max_x = (work.right - w - screen_margin).max(min_x);
    let x = (anchor_x - w / 2).clamp(min_x, max_x);

    let mid_y = (work.top + work.bottom) / 2;
    let min_y = work.top + screen_margin;
    let max_y = (work.bottom - h - screen_margin).max(min_y);
    let y = if anchor_y >= mid_y {
        // Bottom taskbar: place card just above work area bottom.
        (work.bottom - h - taskbar_margin).clamp(min_y, max_y)
    } else {
        // Top taskbar: place card just below work area top.
        (work.top + taskbar_margin).clamp(min_y, max_y)
    };

    (x, y)
}

fn dpi_scale(hwnd: HWND) -> f32 {
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 }
}

fn is_light_theme() -> bool {
    let subkey = to_wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let value_name = to_wide("AppsUseLightTheme");
    let mut data: u32 = 0;
    let mut size: u32 = size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            value_name.as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&mut data as *mut u32).cast::<c_void>(),
            &mut size,
        )
    };
    status == 0 && data == 1
}

fn apply_dwm_attributes(hwnd: HWND, light_theme: bool) {
    let dark_mode: i32 = if light_theme { 0 } else { 1 };
    let corner_pref: u32 = DWMWCP_ROUND as u32;
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            (&dark_mode as *const i32).cast::<c_void>(),
            size_of::<i32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            (&corner_pref as *const u32).cast::<c_void>(),
            size_of::<u32>() as u32,
        );
    }
}

unsafe extern "system" fn popup_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            paint_popup(hwnd);
            0
        }
        WM_ACTIVATE => {
            if (wparam & 0xFFFF) == WA_INACTIVE as usize {
                hide_popup(hwnd, true);
            }
            0
        }
        WM_KEYDOWN => {
            if wparam == VK_ESCAPE as usize {
                hide_popup(hwnd, false);
            }
            0
        }
        WM_TIMER => {
            if wparam == TIMER_REFRESH_COUNTDOWN && unsafe { IsWindowVisible(hwnd) } != 0 {
                unsafe {
                    InvalidateRect(hwnd, null(), 0);
                }
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn paint_popup(hwnd: HWND) {
    let (snapshot, light_theme) = POPUP_STATE.with(|cell| {
        cell.borrow()
            .as_ref()
            .map(|s| (s.snapshot.clone(), s.light_theme))
            .unwrap_or_else(|| (QuotaSnapshot::initial_loading(), false))
    });

    let scale = dpi_scale(hwnd);
    let show_footer = has_footer(&snapshot);
    let (w, h) = card_pixel_size(show_footer, scale);
    let w_u32 = w.max(1) as u32;
    let h_u32 = h.max(1) as u32;
    let palette = Palette::for_theme(light_theme);

    let mut ps = PAINTSTRUCT::default();
    let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
    if hdc.is_null() {
        return;
    }

    let pixmap = render_card_background(w_u32, h_u32, scale, &snapshot, &palette);

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [unsafe { std::mem::zeroed() }],
    };

    let mem_dc = unsafe { CreateCompatibleDC(hdc) };
    let mut bits: *mut c_void = null_mut();
    let hbmp: HBITMAP =
        unsafe { CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0) };

    if !mem_dc.is_null() && !hbmp.is_null() && !bits.is_null() {
        let old_bmp: HGDIOBJ = unsafe { SelectObject(mem_dc, hbmp.cast::<c_void>()) };
        let src = pixmap.data();
        let pixel_count = (w_u32 * h_u32) as usize;
        let dst = unsafe { std::slice::from_raw_parts_mut(bits.cast::<u8>(), pixel_count * 4) };
        for i in 0..pixel_count {
            let si = i * 4;
            dst[si] = src[si + 2]; // B
            dst[si + 1] = src[si + 1]; // G
            dst[si + 2] = src[si]; // R
            dst[si + 3] = 255; // opaque card
        }

        draw_card_text(mem_dc, w, scale, &snapshot, &palette);

        unsafe {
            BitBlt(hdc, 0, 0, w, h, mem_dc, 0, 0, SRCCOPY);
            SelectObject(mem_dc, old_bmp);
        }
    }

    unsafe {
        if !hbmp.is_null() {
            DeleteObject(hbmp.cast::<c_void>());
        }
        if !mem_dc.is_null() {
            DeleteDC(mem_dc);
        }
        EndPaint(hwnd, &ps);
    }
}

fn render_card_background(
    w: u32,
    h: u32,
    scale: f32,
    snapshot: &QuotaSnapshot,
    palette: &Palette,
) -> Pixmap {
    let mut pixmap = Pixmap::new(w, h).expect("valid popup pixmap");
    pixmap.fill(Color::from_rgba8(palette.bg.0, palette.bg.1, palette.bg.2, 255));

    // Crisp 1px inset border.
    let mut border_paint = Paint::default();
    border_paint.set_color(Color::from_rgba8(
        palette.border.0,
        palette.border.1,
        palette.border.2,
        255,
    ));
    let wf = w as f32;
    let hf = h as f32;
    let t = 1.0_f32;
    for rect in [
        tiny_skia::Rect::from_xywh(0.0, 0.0, wf, t),
        tiny_skia::Rect::from_xywh(0.0, hf - t, wf, t),
        tiny_skia::Rect::from_xywh(0.0, 0.0, t, hf),
        tiny_skia::Rect::from_xywh(wf - t, 0.0, t, hf),
    ]
    .into_iter()
    .flatten()
    {
        pixmap.fill_rect(rect, &border_paint, Transform::identity(), None);
    }

    let pad_x = (18.0 * scale).round();
    let bar_w = (wf - pad_x * 2.0).max(1.0);
    let bar_h = (8.0 * scale).round().max(4.0);
    let bar_radius = bar_h / 2.0;

    // Mini concentric rings in the header.
    let mini_size = (20.0 * scale).round().max(12.0) as u32;
    let weekly_pct = snapshot
        .data
        .as_ref()
        .and_then(|d| d.weekly.as_ref())
        .map(|b| b.remaining_pct);
    let five_hour_pct = snapshot
        .data
        .as_ref()
        .and_then(|d| d.five_hour.as_ref())
        .map(|b| b.remaining_pct);
    let mini_rings = render_rings_pixmap(mini_size, weekly_pct, five_hour_pct, snapshot.stale);
    composite_premul(
        &mut pixmap,
        &mini_rings,
        pad_x as i32,
        (16.0 * scale).round() as i32,
    );

    // Subtle header divider line.
    let divider_y = (46.0 * scale).round();
    if let Some(divider_rect) = tiny_skia::Rect::from_xywh(pad_x, divider_y, bar_w, 1.0) {
        let mut div_paint = Paint::default();
        div_paint.set_color(Color::from_rgba8(
            palette.border.0,
            palette.border.1,
            palette.border.2,
            255,
        ));
        pixmap.fill_rect(divider_rect, &div_paint, Transform::identity(), None);
    }

    // Progress bars for 5-Hour and Weekly quotas.
    if let Some(data) = &snapshot.data {
        draw_progress_bar(
            &mut pixmap,
            pad_x,
            (78.0 * scale).round(),
            bar_w,
            bar_h,
            bar_radius,
            data.five_hour.as_ref().map(|b| b.remaining_pct),
            snapshot.stale,
            palette.track,
        );
        draw_progress_bar(
            &mut pixmap,
            pad_x,
            (130.0 * scale).round(),
            bar_w,
            bar_h,
            bar_radius,
            data.weekly.as_ref().map(|b| b.remaining_pct),
            snapshot.stale,
            palette.track,
        );
    }

    pixmap
}

#[allow(clippy::too_many_arguments)]
fn draw_progress_bar(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    radius: f32,
    pct: Option<f32>,
    stale: bool,
    track_rgb: (u8, u8, u8),
) {
    if let Some(track) = rounded_rect_path(x, y, w, h, radius) {
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        paint.set_color(Color::from_rgba8(track_rgb.0, track_rgb.1, track_rgb.2, 255));
        pixmap.fill_path(&track, &paint, FillRule::Winding, Transform::identity(), None);
    }

    let Some(raw_pct) = pct else {
        return;
    };
    let frac = (raw_pct / 100.0).clamp(0.0, 1.0);
    if frac <= 0.005 {
        return;
    }

    let fill_w = (w * frac).max(h.min(w));
    if let Some(fill) = rounded_rect_path(x, y, fill_w, h, radius) {
        let (r, g, b, a) = quota_display_rgba(raw_pct, stale);
        let mut paint = Paint {
            anti_alias: true,
            ..Paint::default()
        };
        paint.set_color(Color::from_rgba8(r, g, b, a));
        pixmap.fill_path(&fill, &paint, FillRule::Winding, Transform::identity(), None);
    }
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<Path> {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let k = 0.552_284_8 * r;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

/// Alpha-composites a premultiplied source pixmap onto an opaque destination pixmap.
fn composite_premul(dst: &mut Pixmap, src: &Pixmap, dst_x: i32, dst_y: i32) {
    let dw = dst.width() as i32;
    let dh = dst.height() as i32;
    let sw = src.width() as i32;
    let sh = src.height() as i32;
    let src_data = src.data();
    let dst_data = dst.data_mut();

    for sy in 0..sh {
        let ty = dst_y + sy;
        if ty < 0 || ty >= dh {
            continue;
        }
        for sx in 0..sw {
            let tx = dst_x + sx;
            if tx < 0 || tx >= dw {
                continue;
            }
            let si = ((sy * sw + sx) * 4) as usize;
            let sa = src_data[si + 3] as u32;
            if sa == 0 {
                continue;
            }
            let inv = 255 - sa;
            let di = ((ty * dw + tx) * 4) as usize;
            dst_data[di] = (src_data[si] as u32 + (dst_data[di] as u32 * inv + 127) / 255).min(255) as u8;
            dst_data[di + 1] =
                (src_data[si + 1] as u32 + (dst_data[di + 1] as u32 * inv + 127) / 255).min(255) as u8;
            dst_data[di + 2] =
                (src_data[si + 2] as u32 + (dst_data[di + 2] as u32 * inv + 127) / 255).min(255) as u8;
            dst_data[di + 3] = 255;
        }
    }
}

fn draw_card_text(hdc: HDC, w: i32, scale: f32, snapshot: &QuotaSnapshot, palette: &Palette) {
    unsafe {
        SetBkMode(hdc, TRANSPARENT as i32);
    }

    let font_title = create_font((14.0 * scale).round() as i32, FW_SEMIBOLD as i32);
    let font_label = create_font((12.5 * scale).round() as i32, FW_SEMIBOLD as i32);
    let font_pct = create_font((13.0 * scale).round() as i32, FW_BOLD as i32);
    let font_sub = create_font((11.0 * scale).round() as i32, FW_NORMAL as i32);

    let pad_x = (18.0 * scale).round() as i32;
    let right_x = w - pad_x;
    let sx = |v: f32| (v * scale).round() as i32;

    // Header title
    draw_text_line(
        hdc,
        font_title,
        "Antigravity Quota",
        sx(46.0),
        sx(14.0),
        right_x - sx(68.0),
        sx(38.0),
        palette.text_primary,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
    );

    // Header right tag (group name or Stale)
    let (tag_text, tag_color) = if snapshot.stale {
        ("Stale".to_string(), palette.accent_stale)
    } else if let Some(data) = &snapshot.data {
        (data.group_label.clone(), palette.text_muted)
    } else {
        (String::new(), palette.text_muted)
    };
    if !tag_text.is_empty() {
        draw_text_line(
            hdc,
            font_sub,
            &tag_text,
            right_x - sx(76.0),
            sx(14.0),
            right_x,
            sx(38.0),
            tag_color,
            DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
        );
    }

    let now = Utc::now();
    if let Some(data) = &snapshot.data {
        draw_bucket_section(
            hdc,
            font_label,
            font_pct,
            font_sub,
            "5-Hour",
            data.five_hour.as_ref(),
            snapshot.stale,
            pad_x,
            right_x,
            sx(55.0),
            sx(90.0),
            scale,
            now,
            palette,
        );
        draw_bucket_section(
            hdc,
            font_label,
            font_pct,
            font_sub,
            "Weekly",
            data.weekly.as_ref(),
            snapshot.stale,
            pad_x,
            right_x,
            sx(107.0),
            sx(142.0),
            scale,
            now,
            palette,
        );

        if snapshot.stale {
            let footer = format!(
                "Stale data · retrying in {}",
                format_duration_short(snapshot.next_retry_secs)
            );
            draw_text_line(
                hdc,
                font_sub,
                &footer,
                pad_x,
                sx(166.0),
                right_x,
                sx(186.0),
                palette.accent_stale,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
        }
    } else if snapshot.loading {
        draw_text_line(
            hdc,
            font_label,
            "Fetching quota from agy...",
            pad_x,
            sx(78.0),
            right_x,
            sx(104.0),
            palette.text_primary,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
        draw_text_line(
            hdc,
            font_sub,
            "This usually takes a moment.",
            pad_x,
            sx(104.0),
            right_x,
            sx(126.0),
            palette.text_muted,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
    } else {
        let err_msg = snapshot
            .last_error
            .as_deref()
            .unwrap_or("Unable to fetch quota");
        draw_text_line(
            hdc,
            font_label,
            "Unable to load quota",
            pad_x,
            sx(74.0),
            right_x,
            sx(98.0),
            palette.accent_stale,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
        );
        draw_text_line(
            hdc,
            font_sub,
            err_msg,
            pad_x,
            sx(98.0),
            right_x,
            sx(120.0),
            palette.text_muted,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        let retry_msg = format!(
            "Retrying in {} · right-click to refresh",
            format_duration_short(snapshot.next_retry_secs)
        );
        draw_text_line(
            hdc,
            font_sub,
            &retry_msg,
            pad_x,
            sx(124.0),
            right_x,
            sx(146.0),
            palette.text_muted,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
    }

    for font in [font_title, font_label, font_pct, font_sub] {
        if !font.is_null() {
            unsafe {
                DeleteObject(font.cast::<c_void>());
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_bucket_section(
    hdc: HDC,
    font_label: HFONT,
    font_pct: HFONT,
    font_sub: HFONT,
    label: &str,
    bucket: Option<&QuotaBucket>,
    stale: bool,
    left_x: i32,
    right_x: i32,
    label_y: i32,
    sub_y: i32,
    scale: f32,
    now: chrono::DateTime<Utc>,
    palette: &Palette,
) {
    let row_h = (20.0 * scale).round() as i32;
    let sub_h = (18.0 * scale).round() as i32;

    draw_text_line(
        hdc,
        font_label,
        label,
        left_x,
        label_y,
        left_x + (120.0 * scale).round() as i32,
        label_y + row_h,
        palette.text_primary,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE,
    );

    let (pct_text, pct_color, reset_text) = match bucket {
        Some(b) => {
            let (r, g, bl, _) = quota_display_rgba(b.remaining_pct, stale);
            let sub = match b.reset_at {
                Some(dt) => format!(
                    "Resets in {} · {}",
                    format_countdown(dt, now),
                    format_reset_clock(dt, now)
                ),
                None => "Ready · 100% available".to_string(),
            };
            (format!("{:.0}%", b.remaining_pct.round()), (r, g, bl), sub)
        }
        None => ("N/A".to_string(), palette.text_muted, "Unavailable".to_string()),
    };

    draw_text_line(
        hdc,
        font_pct,
        &pct_text,
        right_x - (80.0 * scale).round() as i32,
        label_y,
        right_x,
        label_y + row_h,
        pct_color,
        DT_RIGHT | DT_VCENTER | DT_SINGLELINE,
    );

    draw_text_line(
        hdc,
        font_sub,
        &reset_text,
        left_x,
        sub_y,
        right_x,
        sub_y + sub_h,
        palette.text_muted,
        DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_text_line(
    hdc: HDC,
    font: HFONT,
    text: &str,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    rgb: (u8, u8, u8),
    flags: u32,
) {
    let wide: Vec<u16> = text.encode_utf16().collect();
    if wide.is_empty() {
        return;
    }
    let mut rect = RECT {
        left,
        top,
        right,
        bottom,
    };
    unsafe {
        let old_font = SelectObject(hdc, font.cast::<c_void>());
        SetTextColor(hdc, colorref(rgb));
        DrawTextW(hdc, wide.as_ptr(), wide.len() as i32, &mut rect, flags);
        SelectObject(hdc, old_font);
    }
}

fn create_font(height_px: i32, weight: i32) -> HFONT {
    let face = to_wide("Segoe UI");
    unsafe {
        CreateFontW(
            -height_px.max(8),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET as u32,
            0,
            0,
            CLEARTYPE_QUALITY as u32,
            0,
            face.as_ptr(),
        )
    }
}

fn colorref(rgb: (u8, u8, u8)) -> COLORREF {
    (rgb.0 as u32) | ((rgb.1 as u32) << 8) | ((rgb.2 as u32) << 16)
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// Keep ptr import clean if unused in future refactors.
const _: fn() = || {
    let _ = ptr::null::<u8>();
};
