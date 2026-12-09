//! Primary-monitor screen capture for the meeting video track (#76).
//!
//! Windows-only (`#[cfg(windows)]`): one BGRA frame per call from the
//! primary monitor via GDI (`GetDC(NULL)` + `BitBlt` + `GetDIBits`) - the
//! same technique as `watcher-screen`'s capture engine, but local to this
//! plugin because plugins must not depend on other plugins (ADR #16). The
//! meeting video only wants the primary screen (issue #76), so there is
//! no monitor-selection surface here: enumerate, pick the primary, blit
//! its rect.
//!
//! Monitors are re-enumerated on every capture so hotplugged or changed
//! displays are picked up immediately; a failed capture is an `Err` the
//! caller logs and survives (the recording continues).

use windows::core::BOOL;
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject,
    EnumDisplayMonitors, GetDC, GetDIBits, GetMonitorInfoW, ReleaseDC, SelectObject, BITMAPINFO,
    BITMAPINFOHEADER, CAPTUREBLT, DIB_RGB_COLORS, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
    SRCCOPY,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwareness, SetProcessDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, PROCESS_PER_MONITOR_DPI_AWARE,
};
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

use watcher_video::Frame;

use crate::win_capture::ScreenIn;

/// Captures the primary monitor on every call. Handles are acquired and
/// released per capture so a changed session never wedges the worker.
pub struct PrimaryScreenSource {
    dpi_done: bool,
}

impl PrimaryScreenSource {
    pub fn new() -> PrimaryScreenSource {
        PrimaryScreenSource { dpi_done: false }
    }
}

impl Default for PrimaryScreenSource {
    fn default() -> Self {
        Self::new()
    }
}

impl ScreenIn for PrimaryScreenSource {
    fn capture(&mut self) -> anyhow::Result<Frame> {
        // One-time, best-effort: blit coordinates and GetDIBits must share
        // the same (physical) pixel space; failure is ignored (e.g. the
        // awareness is already set elsewhere).
        if !self.dpi_done {
            ensure_dpi_awareness();
            self.dpi_done = true;
        }

        // SAFETY: user32/gdi32 screen capture calls; every handle is
        // checked, released on all paths, and no pointers escape.
        unsafe {
            let screen_dc = GetDC(None);
            anyhow::ensure!(!screen_dc.is_invalid(), "GetDC(NULL) failed");
            let result = capture_primary(screen_dc);
            ReleaseDC(None, screen_dc);
            result
        }
    }
}

/// Best-effort per-monitor-v2 DPI awareness (falls back to the older
/// `SetProcessDpiAwareness`); both fail when awareness is already fixed,
/// which is fine - consistency is what matters, not the exact mode.
fn ensure_dpi_awareness() {
    // SAFETY: plain Win32 awareness queries; no resources involved.
    unsafe {
        if SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2).is_ok() {
            return;
        }
        let _ = SetProcessDpiAwareness(PROCESS_PER_MONITOR_DPI_AWARE);
    }
}

/// The primary monitor's virtual-desktop rect, re-enumerated per capture.
fn primary_rect() -> anyhow::Result<RECT> {
    let mut found: Option<RECT> = None;
    let lparam = LPARAM(&mut found as *mut Option<RECT> as isize);
    // SAFETY: the callback only writes through `found`, which outlives the
    // call; Win32 invokes it synchronously on this thread. The return
    // value is irrelevant here: the callback always keeps enumerating.
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(enum_proc), lparam);
    }
    anyhow::ensure!(found.is_some(), "no primary monitor found");
    Ok(found.expect("checked above"))
}

/// Callback: remember the rect of the primary monitor. Always returns
/// TRUE (keep enumerating) - early stopping makes
/// `EnumDisplayMonitors` report failure, and full enumeration is cheap.
///
/// SAFETY: `lparam` points at a live `Option<RECT>` set up by
/// [`primary_rect`]; `info` is a correctly sized caller-owned struct
/// passed to `GetMonitorInfoW`.
unsafe extern "system" fn enum_proc(
    _hmonitor: HMONITOR,
    _hdc: HDC,
    rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let found = &mut *(lparam.0 as *mut Option<RECT>);
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if GetMonitorInfoW(
        _hmonitor,
        &mut info as *mut MONITORINFOEXW as *mut MONITORINFO,
    )
    .as_bool()
        && info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0
    {
        *found = Some(*rect);
    }
    BOOL(1) // keep enumerating
}

/// Blit the primary monitor rect into a compatible bitmap and read it
/// back as tightly packed top-down BGRA.
///
/// SAFETY: caller owns `screen_dc` and keeps it valid for the call.
unsafe fn capture_primary(screen_dc: HDC) -> anyhow::Result<Frame> {
    let rect = primary_rect()?;
    let (x, y) = (rect.left, rect.top);
    let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
    anyhow::ensure!(w > 0 && h > 0, "primary monitor has invalid size {w}x{h}");
    anyhow::ensure!(
        w <= i32::from(u16::MAX) && h <= i32::from(u16::MAX),
        "primary monitor {w}x{h} exceeds the frame dimension limit"
    );

    let mem_dc = CreateCompatibleDC(Some(screen_dc));
    anyhow::ensure!(!mem_dc.is_invalid(), "CreateCompatibleDC failed");
    let bmp = CreateCompatibleBitmap(screen_dc, w, h);
    anyhow::ensure!(!bmp.is_invalid(), "CreateCompatibleBitmap failed");
    let prev = SelectObject(mem_dc, bmp.into());

    let blit_ok = BitBlt(
        mem_dc,
        0,
        0,
        w,
        h,
        Some(screen_dc),
        x,
        y,
        SRCCOPY | CAPTUREBLT, // include layered windows (CAPTUREBLT)
    )
    .is_ok();

    // GetDIBits requires the bitmap NOT to be selected into a DC.
    SelectObject(mem_dc, prev);

    let mut frame = None;
    let mut error = None;
    if blit_ok {
        let mut buf = vec![0u8; w as usize * h as usize * 4];
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // negative: top-down rows, no flip needed
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let lines = GetDIBits(
            screen_dc,
            bmp,
            0,
            h as u32,
            Some(buf.as_mut_ptr().cast()),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        if lines == h {
            frame = Some(Frame {
                width: w as u16,
                height: h as u16,
                bgra: buf,
            });
        } else {
            error = Some(format!("GetDIBits copied {lines} of {h} lines"));
        }
    } else {
        error = Some(format!("BitBlt of the primary monitor at ({x},{y}) failed"));
    }

    let _ = DeleteObject(bmp.into());
    let _ = DeleteDC(mem_dc);

    match frame {
        Some(frame) => Ok(frame),
        None => Err(anyhow::anyhow!(
            error.unwrap_or_else(|| "primary screen capture failed".into())
        )),
    }
}
