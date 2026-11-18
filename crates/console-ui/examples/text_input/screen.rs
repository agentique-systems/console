//! The desktop the driver works on: screenshots and the list of top-level windows (to find the
//! app's window and the input method's candidate window).

use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

use serde_json::{Value, json};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, ClientToScreen,
    CreateCompatibleBitmap, CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC,
    GetDIBits, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetSystemMetrics, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, IsWindowVisible, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};
use windows::core::BOOL;

/// A top-level window of the desktop.
#[derive(Clone, Debug)]
pub(crate) struct TopWindow {
    pub(crate) hwnd: isize,
    pub(crate) pid: u32,
    pub(crate) class: String,
    pub(crate) title: String,
    /// left, top, right, bottom in screen pixels.
    pub(crate) rect: [i32; 4],
    pub(crate) visible: bool,
}

impl TopWindow {
    pub(crate) fn json(&self) -> Value {
        json!({
            "hwnd": format!("0x{:X}", self.hwnd),
            "pid": self.pid,
            "class": self.class,
            "title": self.title,
            "rect": self.rect,
        })
    }
}

unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` is the `&mut Vec<HWND>` that `top_level_windows` passes to `EnumWindows`;
    // it outlives the enumeration, and only this callback touches it meanwhile.
    let handles = unsafe { &mut *(lparam.0 as *mut Vec<HWND>) };
    handles.push(hwnd);
    BOOL(1)
}

/// Every top-level window, in Z order.
pub(crate) fn top_level_windows() -> Vec<TopWindow> {
    let mut handles: Vec<HWND> = Vec::new();
    // SAFETY: the callback only pushes into `handles`, which lives across the call.
    let _ = unsafe { EnumWindows(Some(collect), LPARAM(&mut handles as *mut Vec<HWND> as isize)) };
    handles.into_iter().map(describe).collect()
}

fn describe(hwnd: HWND) -> TopWindow {
    let mut pid = 0u32;
    let mut class = [0u16; 256];
    let mut title = [0u16; 256];
    let mut rect = RECT::default();
    // SAFETY: queries about a window handle with output buffers owned here; a window that went
    // away in the meantime yields empty values.
    let (class_len, title_len, visible) = unsafe {
        GetWindowThreadProcessId(hwnd, Some(&raw mut pid));
        let class_len = GetClassNameW(hwnd, &mut class);
        let title_len = GetWindowTextW(hwnd, &mut title);
        let _ = GetWindowRect(hwnd, &mut rect);
        (class_len, title_len, IsWindowVisible(hwnd).as_bool())
    };
    let text = |buffer: &[u16], len: i32| {
        String::from_utf16_lossy(&buffer[..usize::try_from(len).unwrap_or(0).min(buffer.len())])
    };
    TopWindow {
        hwnd: hwnd.0 as isize,
        pid,
        class: text(&class, class_len),
        title: text(&title, title_len),
        rect: [rect.left, rect.top, rect.right, rect.bottom],
        visible,
    }
}

/// Visible windows in `after` that were not visible in `before`, or that moved or resized.
pub(crate) fn new_or_moved(before: &[TopWindow], after: &[TopWindow]) -> Vec<TopWindow> {
    after
        .iter()
        .filter(|window| window.visible)
        .filter(|window| {
            !before
                .iter()
                .any(|old| old.hwnd == window.hwnd && old.visible && old.rect == window.rect)
        })
        .cloned()
        .collect()
}

/// The screen position of the window's client-area origin.
pub(crate) fn client_origin(hwnd: HWND) -> (i32, i32) {
    let mut point = POINT { x: 0, y: 0 };
    // SAFETY: converts a point owned here for a window handle.
    let _ = unsafe { ClientToScreen(hwnd, &mut point) };
    (point.x, point.y)
}

/// Captures the whole virtual screen (what DWM composed, with layered windows such as candidate
/// lists) and writes it as a PNG.
pub(crate) fn screenshot(path: &Path) -> Result<(), String> {
    // SAFETY: plain metric queries.
    let (x, y, width, height) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    if width <= 0 || height <= 0 {
        return Err(format!("no screen: {width}x{height}"));
    }
    let bgra = capture(x, y, width, height)?;
    let mut rgb = Vec::with_capacity(bgra.len() / 4 * 3);
    for pixel in bgra.chunks_exact(4) {
        rgb.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
    }
    let file = File::create(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let mut encoder = png::Encoder::new(BufWriter::new(file), width as u32, height as u32);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|error| error.to_string())?;
    writer.write_image_data(&rgb).map_err(|error| error.to_string())?;
    writer.finish().map_err(|error| error.to_string())
}

fn capture(x: i32, y: i32, width: i32, height: i32) -> Result<Vec<u8>, String> {
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            // Negative: rows top to bottom.
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut pixels = vec![0u8; width as usize * height as usize * 4];
    // SAFETY: every GDI object created here is selected out and released before returning; the
    // pixel buffer has room for `height` rows of `width` 32-bit pixels, as `info` describes.
    let (copied, lines) = unsafe {
        let screen = GetDC(None);
        if screen.is_invalid() {
            return Err("GetDC failed".into());
        }
        let memory = CreateCompatibleDC(Some(screen));
        let bitmap = CreateCompatibleBitmap(screen, width, height);
        let previous = SelectObject(memory, bitmap.into());
        let copied = BitBlt(memory, 0, 0, width, height, Some(screen), x, y, SRCCOPY | CAPTUREBLT);
        SelectObject(memory, previous);
        let lines = GetDIBits(
            memory,
            bitmap,
            0,
            height as u32,
            Some(pixels.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        );
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(memory);
        ReleaseDC(None, screen);
        (copied, lines)
    };
    copied.map_err(|error| format!("BitBlt: {error}"))?;
    if lines == 0 {
        return Err("GetDIBits copied nothing".into());
    }
    Ok(pixels)
}
