//! Edge cursor worker: the Win32 half of [`crate::edge_cursor`].
//!
//! While the pointer comes within reach of an edge shared with another screen:
//! - **drawn** (mode 2, default): every handled system pointer is replaced (`SetSystemCursor`)
//!   by a blank one, and the worker draws the pointer in one click-through layered window, on
//!   the tip's screen and cut at its edge, so nothing of it shows past the edge at Windows'
//!   unmapped place. With `EdgeCursorSplit` = 1 it also draws the piece past the edge on the
//!   neighbour where it physically belongs (same link mapping as a crossing), both pieces in the
//!   same frame; across the edge the pointer then keeps the physical size of the screen it was
//!   last wholly on, and takes the new screen's size once wholly across.
//! - **crop** (mode 1): the current system pointer is replaced by a copy whose pixels past the
//!   edge are transparent, so Windows draws nothing at the wrong place; nothing is drawn.
//!
//! Leaving the band (after `LINGER`) restores the user's pointer scheme with `SPI_SETCURSORS`.
//!
//! Pointers built here are pixel-exact: by default Windows 11 rescales a pointer created from
//! memory for the monitor it is shown on, which changes its size near an edge and moves the cut
//! off the edge. The worker opts out with `SetThreadCursorCreationScaling(NONE)` and picks the
//! per-monitor size itself.
//!
//! Design constraints:
//! - **Its own thread.** The hook callback only stores the position and, at most once until it
//!   is handled, posts a message here; it never waits on this thread, and this thread never
//!   touches the engine lock (a contended lock makes the hook pass moves natively).
//! - **Quiet box.** While the tip is far from every edge of its screen, the hook does not even
//!   post: 4 relaxed loads per move.
//! - **Pointer thread.** Blanking the system pointers is quick, but giving Windows' back
//!   (`SPI_SETCURSORS` reloads the scheme) took ~20 ms on a 240 Hz test setup: 5 frames in which
//!   the worker could not draw. A second thread applies blank/restore requests in order; the
//!   worker keeps drawing the pointer until Windows' is back, then hides its window.
//! - **Reach.** The drawn band starts half a pointer from the edge, or 12 ms of travel ahead for
//!   a fast pointer (at most 64 px), so a crossing never happens with Windows' pointer still
//!   up; it ends at twice that, so hovering at its border does not flip between the two.
//!   Windows' pointers come back only 1 s after leaving it (also when an application's own
//!   pointer takes over meanwhile): going back and forth across an edge then finds them still
//!   blank, instead of queuing the blank behind a reload (measured: Windows' pointer still up
//!   25 ms on average, up to 157 ms, after the drawn one appeared). The shape on screen is
//!   blanked first.
//! - **Always restorable.** The original scheme comes back on leaving the band, on unhook, pause,
//!   quit, a worker panic, and on the next start if the process died with a crop installed (a
//!   registry marker remembers that).
//!
//! Settings (HKCU\Software\Mgth\LittleBigMouse\Enhanced, DWORD):
//! - `EdgeCursor`: 0 off, 1 crop only, 2 drawn (default 2);
//! - `EdgeCursorSplit` (mode 2): 0 draw only on the tip's screen, cut at its edge, so nothing
//!   is left on the far side of the bezels while the pointer passes (default); 1 also draw the
//!   part past the edge on the neighbour, where it physically belongs (across the bezels it
//!   showed as a stray mark for a frame or two at each crossing);
//! - `EdgeCursorSize`: 0 size the pointer by the DPI of the tip's screen (default), 1 by the
//!   system DPI (for setups where Windows draws one pointer size on every screen);
//! - `EdgeCursorLog`: 1 appends state changes to `%LOCALAPPDATA%\Mgth\LittleBigMouse\edge-cursor.log`,
//!   with how long each blank/restore waited and took on the pointer thread.

use std::collections::HashMap;
use std::io::Write as _;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use windows::core::{s, w, PCWSTR};
use windows::Win32::Foundation::{
    COLORREF, FALSE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CreateBitmap, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, GetDIBits,
    GetObjectW, MonitorFromPoint, ReleaseDC, SelectObject, AC_SRC_ALPHA, AC_SRC_OVER, BITMAP,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC,
    MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Registry::{
    RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_DWORD, RRF_RT_REG_DWORD, RRF_RT_REG_SZ,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForSystem, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    CopyIcon, CreateIconIndirect, CreateWindowExW, DefWindowProcW, DestroyCursor, DestroyIcon,
    CURSOR_CREATION_SCALING_NONE, DispatchMessageW, GetClipCursor, GetCursorInfo, GetCursorPos, GetIconInfo, GetMessageW, LoadCursorW, LoadImageW, MsgWaitForMultipleObjects,
    PeekMessageW, PostThreadMessageW, RegisterClassExW, SetSystemCursor, SetWindowPos, ShowWindow,
    SystemParametersInfoW, TranslateMessage, UpdateLayeredWindow, CURSORINFO, CURSOR_SHOWING,
    HCURSOR, HICON, HWND_TOPMOST, ICONINFO, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_HELP, IDC_IBEAM,
    IDC_NO, IDC_PERSON, IDC_PIN, IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE,
    IDC_UPARROW, IMAGE_CURSOR, IMAGE_FLAGS, LR_LOADFROMFILE, MSG, PM_NOREMOVE, PM_REMOVE,
    QS_ALLINPUT, SPI_SETCURSORS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW, SW_HIDE,
    SYSTEM_CURSOR_ID, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, ULW_ALPHA, WM_APP, WM_QUIT,
    WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::edge_cursor::{self, GhostBitmap, Image, Ink};
use crate::geometry::Point;
use crate::shared::Shared;
use crate::zones::{ZoneId, ZonesLayout};

/// Posted by the hook: the pointer moved outside the quiet box.
const WM_EDGE_MOVED: u32 = WM_APP + 3;
/// To the pointer thread: apply `WANT_BLANK`.
const WM_POINTERS_APPLY: u32 = WM_APP + 4;
/// To the worker: the pointer thread caught up with a request.
const WM_POINTERS_DONE: u32 = WM_APP + 5;
/// How far ahead the drawn band reaches for a fast pointer: its speed times this.
const LEAD_MS: f64 = 12.0;
/// Upper bound for that reach, in pixels of the tip's screen (doubled while drawing).
const MAX_MARGIN: i32 = 64;
/// Windows' pointers come back only after this long clear of every shared edge. Giving them
/// back is a 20-130 ms reload on the pointer thread; a pointer that turns back to the edge
/// before it ends waits behind it for the blank, with Windows' pointer showing across the edge.
const LINGER: Duration = Duration::from_millis(1000);

const SETTINGS_KEY: PCWSTR = w!("Software\\Mgth\\LittleBigMouse\\Enhanced");
const CURSORS_KEY: PCWSTR = w!("Control Panel\\Cursors");
const GHOST_CLASS: PCWSTR = w!("LbmEdgeCursorGhost");

/// While a crop or a ghost is up, re-read the real pointer this often: catches a shape change
/// without a move, a clip correcting the last position, and an unhook.
const POLL: u32 = 30;
/// Settings are re-read at most this often, on entering an edge band.
const SETTINGS_EVERY: Duration = Duration::from_secs(1);
/// Distinct crops kept for reuse before the cache is dropped.
const CROP_CACHE: usize = 512;

/// The system pointers handled: (shape, `SetSystemCursor` id, value under Control Panel\Cursors).
/// Animated ones (working, busy) and the pen are left alone.
const KINDS: [(PCWSTR, u32, PCWSTR); 14] = [
    (IDC_ARROW, 32512, w!("Arrow")),
    (IDC_IBEAM, 32513, w!("IBeam")),
    (IDC_HAND, 32649, w!("Hand")),
    (IDC_SIZEWE, 32644, w!("SizeWE")),
    (IDC_SIZENS, 32645, w!("SizeNS")),
    (IDC_SIZENWSE, 32642, w!("SizeNWSE")),
    (IDC_SIZENESW, 32643, w!("SizeNESW")),
    (IDC_SIZEALL, 32646, w!("SizeAll")),
    (IDC_CROSS, 32515, w!("Crosshair")),
    (IDC_NO, 32648, w!("No")),
    (IDC_HELP, 32651, w!("Help")),
    (IDC_UPARROW, 32516, w!("UpArrow")),
    (IDC_PIN, 32671, w!("Pin")),
    (IDC_PERSON, 32672, w!("Person")),
];

static TID: AtomicU32 = AtomicU32::new(0);
/// The hook posts only while this is set (mode != 0).
static ENABLED: AtomicBool = AtomicBool::new(false);
/// A `WM_EDGE_MOVED` is queued and not yet handled: the hook does not post another.
static PENDING: AtomicBool = AtomicBool::new(false);
/// Last position from the hook, `(x << 32) | y` as two `u32`.
static LAST_POS: AtomicU64 = AtomicU64::new(0);
/// Quiet box `[left, top, right, bottom)`. Empty while `left > right`; `left` is written last
/// (Release) and read first (Acquire), so a reader never sees a half-written box.
static QUIET: [AtomicI32; 4] = [
    AtomicI32::new(i32::MAX),
    AtomicI32::new(0),
    AtomicI32::new(i32::MIN),
    AtomicI32::new(0),
];
/// Bumped on every layout load; the worker re-parses when it changes.
static LAYOUT_GEN: AtomicU32 = AtomicU32::new(0);
/// A cropped pointer is installed right now.
static CROPPED: AtomicBool = AtomicBool::new(false);
/// The worker left its loop.
static STOPPED: AtomicBool = AtomicBool::new(false);

// Blanking and restoring the system pointers runs on its own thread: reloading the scheme
// (`SPI_SETCURSORS`) takes ~20 ms, during which the worker keeps drawing the pointer.
static POINTERS_TID: AtomicU32 = AtomicU32::new(0);
/// The worker wants the system pointers blank.
static WANT_BLANK: AtomicBool = AtomicBool::new(false);
/// The system pointers are blank right now.
static BLANK_APPLIED: AtomicBool = AtomicBool::new(false);
/// Bumped by the worker on every change of `WANT_BLANK`; the pointer thread stores the last
/// value it fully applied in `DONE_GEN`.
static REQ_GEN: AtomicU32 = AtomicU32::new(0);
static DONE_GEN: AtomicU32 = AtomicU32::new(0);
/// When the last request was made (ms since the Unix epoch), for the log.
static REQ_AT: AtomicU64 = AtomicU64::new(0);
/// The shape on screen when the blank was asked for: blanked first.
static FIRST_KIND: AtomicUsize = AtomicUsize::new(0);
/// `EdgeCursorLog`, for the threads that have no settings of their own.
static LOG: AtomicBool = AtomicBool::new(false);

/// Called by the mouse hook for every deduplicated move: `(x, y)` is where LBM put the pointer
/// (`placed`), or else the move Windows is about to apply. Windows stops that move at the clip,
/// which LBM sets to hold the pointer at an edge (border resistance, no screen beyond), so the
/// hook's point can lie past the edge, even on the neighbour's pixels where the pointer never
/// goes: drawn there, it showed for a frame beside the edge.
#[inline]
pub fn notify(x: i32, y: i32, placed: bool) {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let left = QUIET[0].load(Ordering::Acquire);
    if x >= left
        && x < QUIET[2].load(Ordering::Relaxed)
        && y >= QUIET[1].load(Ordering::Relaxed)
        && y < QUIET[3].load(Ordering::Relaxed)
    {
        return;
    }
    let (x, y) = if placed { (x, y) } else { inside_clip(x, y) };
    LAST_POS.store(pack(x, y), Ordering::Relaxed);
    if !PENDING.swap(true, Ordering::AcqRel) {
        let tid = TID.load(Ordering::Relaxed);
        if tid != 0 {
            let posted = unsafe { PostThreadMessageW(tid, WM_EDGE_MOVED, WPARAM(0), LPARAM(0)) };
            if posted.is_err() {
                PENDING.store(false, Ordering::Release);
            }
        }
    }
}

/// Where Windows stops a move to `(x, y)`: inside the current cursor clip.
fn inside_clip(x: i32, y: i32) -> (i32, i32) {
    let mut r = RECT::default();
    if unsafe { GetClipCursor(&mut r) }.is_err() || r.right <= r.left || r.bottom <= r.top {
        return (x, y);
    }
    (x.clamp(r.left, r.right - 1), y.clamp(r.top, r.bottom - 1))
}

/// Called after a layout load: drop the quiet box (it was computed for the old geometry).
pub fn layout_changed() {
    LAYOUT_GEN.fetch_add(1, Ordering::AcqRel);
    QUIET[0].store(i32::MAX, Ordering::Release);
}

/// Stop the worker and make sure the user's pointer scheme is back. Called on the way out.
pub fn shutdown() {
    ENABLED.store(false, Ordering::SeqCst);
    let tid = TID.load(Ordering::SeqCst);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        let start = Instant::now();
        while !STOPPED.load(Ordering::SeqCst) && start.elapsed() < Duration::from_millis(300) {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    // The pointer thread must be gone first, or it could blank the pointers after the restore.
    let tid = POINTERS_TID.load(Ordering::SeqCst);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        let start = Instant::now();
        while !POINTERS_STOPPED.load(Ordering::SeqCst) && start.elapsed() < Duration::from_millis(300) {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    if CROPPED.load(Ordering::SeqCst) {
        restore_system_cursors();
    }
}

static POINTERS_STOPPED: AtomicBool = AtomicBool::new(false);

/// The pointer thread: applies `WANT_BLANK` in request order, then tells the worker.
fn pointers_thread() {
    let mut msg = MSG::default();
    unsafe {
        // Create the message queue before anyone can post to it.
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        POINTERS_TID.store(GetCurrentThreadId(), Ordering::SeqCst);
    }
    // The blank pointer is created here: never rescale it either.
    let _ = disable_cursor_scaling();
    let mut blank: Option<HICON> = None;
    loop {
        let got = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if got.0 <= 0 {
            break; // WM_QUIT or an error
        }
        if msg.message != WM_POINTERS_APPLY {
            continue;
        }
        loop {
            let generation = REQ_GEN.load(Ordering::Acquire);
            let want = WANT_BLANK.load(Ordering::Acquire);
            if want != BLANK_APPLIED.load(Ordering::Acquire) {
                let start = now_ms();
                let waited = start.saturating_sub(REQ_AT.load(Ordering::Acquire));
                if want {
                    blank_all(&mut blank);
                } else {
                    restore_system_cursors();
                }
                BLANK_APPLIED.store(want, Ordering::Release);
                log(&format!(
                    "pointers {}: waited {waited} ms, took {} ms",
                    if want { "blank" } else { "back" },
                    now_ms().saturating_sub(start)
                ));
            }
            if REQ_GEN.load(Ordering::Acquire) == generation {
                DONE_GEN.store(generation, Ordering::Release);
                break;
            }
        }
        let tid = TID.load(Ordering::Relaxed);
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_POINTERS_DONE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// Every handled system pointer becomes blank: same position and hotspot, nothing drawn, so
/// an application can switch shapes near an edge without Windows drawing its own pointer.
fn blank_all(blank: &mut Option<HICON>) {
    let b = match *blank {
        Some(b) => b,
        None => {
            let img = Image {
                width: 32,
                height: 32,
                hotspot: (0, 0),
                px: vec![0; 32 * 32],
            };
            let Some(b) = (unsafe { make_cursor(&img) }) else {
                return;
            };
            *blank = Some(b);
            b
        }
    };
    set_marker(true);
    CROPPED.store(true, Ordering::SeqCst);
    // The shape on screen first: it is the one Windows would draw across the edge meanwhile.
    let first = FIRST_KIND.load(Ordering::Acquire).min(KINDS.len() - 1);
    let order = std::iter::once(first).chain((0..KINDS.len()).filter(|&i| i != first));
    for id in order.map(|i| KINDS[i].1) {
        // SetSystemCursor takes ownership of (and destroys) what it is given: hand it a copy.
        if let Ok(copy) = unsafe { CopyIcon(b) } {
            if unsafe { SetSystemCursor(HCURSOR(copy.0), SYSTEM_CURSOR_ID(id)) }.is_err() {
                unsafe {
                    let _ = DestroyIcon(copy);
                }
            }
        }
    }
}

pub fn spawn(shared: &'static Shared) {
    let _ = std::thread::Builder::new()
        .name("edge-cursor-pointers".into())
        .spawn(|| {
            if catch_unwind(pointers_thread).is_err() {
                restore_system_cursors();
                BLANK_APPLIED.store(false, Ordering::SeqCst);
                eprintln!("[LittleBigMouse.Hook] edge cursor: pointer thread panicked");
            }
            POINTERS_STOPPED.store(true, Ordering::SeqCst);
        });
    let _ = std::thread::Builder::new()
        .name("edge-cursor".into())
        .spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(|| Worker::new(shared).run()));
            if result.is_err() {
                // The feature is off until the next start; the pointer must not stay cut.
                ENABLED.store(false, Ordering::SeqCst);
                QUIET[0].store(i32::MAX, Ordering::Release);
                // Tell the pointer thread too, so it does not blank them again afterwards.
                WANT_BLANK.store(false, Ordering::Release);
                REQ_GEN.fetch_add(1, Ordering::AcqRel);
                let tid = POINTERS_TID.load(Ordering::Acquire);
                if tid != 0 {
                    unsafe {
                        let _ = PostThreadMessageW(tid, WM_POINTERS_APPLY, WPARAM(0), LPARAM(0));
                    }
                }
                restore_system_cursors();
                eprintln!("[LittleBigMouse.Hook] edge cursor: worker panicked, disabled");
            }
            STOPPED.store(true, Ordering::SeqCst);
        });
}

fn pack(x: i32, y: i32) -> u64 {
    ((x as u32 as u64) << 32) | (y as u32 as u64)
}

fn unpack(v: u64) -> (i32, i32) {
    ((v >> 32) as u32 as i32, v as u32 as i32)
}

fn set_quiet(r: Option<(i32, i32, i32, i32)>) {
    QUIET[0].store(i32::MAX, Ordering::Release);
    if let Some((l, t, rt, b)) = r {
        QUIET[1].store(t, Ordering::Relaxed);
        QUIET[2].store(rt, Ordering::Relaxed);
        QUIET[3].store(b, Ordering::Relaxed);
        QUIET[0].store(l, Ordering::Release);
    }
}

/// Reload the whole pointer scheme from the registry: undoes every `SetSystemCursor`.
fn restore_system_cursors() {
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_SETCURSORS,
            0,
            None,
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
    }
    CROPPED.store(false, Ordering::SeqCst);
    set_marker(false);
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// With `EdgeCursorLog` = 1: one line to `edge-cursor.log`, stamped in ms since the Unix epoch.
fn log(line: &str) {
    if !LOG.load(Ordering::Relaxed) {
        return;
    }
    if let Some(path) = crate::platform::paths::lbm_data_file("edge-cursor.log") {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            // One write per line: two threads log, and split writes interleaved their lines.
            let _ = f.write_all(format!("{} {line}\n", now_ms()).as_bytes());
        }
    }
}

/// Pointers created on this thread from now on are never rescaled per monitor. Returns the
/// previous setting, or `None` before Windows 11 (no such API: nothing is rescaled there).
fn disable_cursor_scaling() -> Option<u32> {
    type SetScaling = unsafe extern "system" fn(u32) -> u32;
    unsafe {
        let user32 = GetModuleHandleW(w!("user32.dll")).ok()?;
        let f = GetProcAddress(user32, s!("SetThreadCursorCreationScaling"))?;
        let f = std::mem::transmute::<unsafe extern "system" fn() -> isize, SetScaling>(f);
        Some(f(CURSOR_CREATION_SCALING_NONE))
    }
}

/// The middle pixel of a screen (to ask Windows for its DPI).
fn middle(b: crate::geometry::Rect<i32>) -> (i32, i32) {
    ((b.left() + b.right()) / 2, (b.top() + b.bottom()) / 2)
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn read_dword(key: PCWSTR, name: PCWSTR) -> Option<u32> {
    let mut value = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    let err = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key,
            name,
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut u32 as *mut _),
            Some(&mut size as *mut u32),
        )
    };
    (err.0 == 0).then_some(value)
}

/// A string value, environment variables expanded (`RRF_RT_REG_SZ` covers `REG_EXPAND_SZ`).
fn read_string(key: PCWSTR, name: PCWSTR) -> Option<String> {
    let mut size = 0u32;
    let err = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, key, name, RRF_RT_REG_SZ, None, None, Some(&mut size as *mut u32))
    };
    if err.0 != 0 || size < 2 {
        return None;
    }
    let mut buf = vec![0u16; (size as usize).div_ceil(2) + 1];
    let mut size = (buf.len() * 2) as u32;
    let err = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key,
            name,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut size as *mut u32),
        )
    };
    if err.0 != 0 {
        return None;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// Remembers across a crash that a cropped pointer may still be installed.
fn set_marker(on: bool) {
    let v: u32 = on as u32;
    unsafe {
        let _ = RegSetKeyValueW(
            HKEY_CURRENT_USER,
            SETTINGS_KEY,
            w!("EdgeCursorActive"),
            REG_DWORD.0,
            Some(&v as *const u32 as *const _),
            4,
        );
    }
}

fn cursor_pos() -> (i32, i32) {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    (p.x, p.y)
}

fn bitmap_info(width: i32, height: i32) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// 32bpp top-down pixels of a bitmap, `0xAARRGGBB`.
unsafe fn read_bits(hdc: HDC, bmp: HBITMAP, width: i32, height: i32) -> Option<Vec<u32>> {
    let mut px = vec![0u32; (width * height) as usize];
    let mut bmi = bitmap_info(width, height);
    let lines = unsafe {
        GetDIBits(
            hdc,
            bmp,
            0,
            height as u32,
            Some(px.as_mut_ptr() as *mut _),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    (lines == height).then_some(px)
}

/// The pixels and hotspot of a pointer. `None` for a monochrome pointer (no colour bitmap).
unsafe fn read_cursor(cursor: HICON) -> Option<Image> {
    let mut ii = ICONINFO::default();
    unsafe { GetIconInfo(cursor, &mut ii) }.ok()?;
    let image = unsafe { image_from(&ii) };
    unsafe {
        if !ii.hbmColor.is_invalid() {
            let _ = DeleteObject(ii.hbmColor);
        }
        if !ii.hbmMask.is_invalid() {
            let _ = DeleteObject(ii.hbmMask);
        }
    }
    image
}

unsafe fn image_from(ii: &ICONINFO) -> Option<Image> {
    if ii.hbmColor.is_invalid() {
        return None;
    }
    let mut bm = BITMAP::default();
    let got = unsafe {
        GetObjectW(
            ii.hbmColor,
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut bm as *mut BITMAP as *mut _),
        )
    };
    if got == 0 || !(1..=1024).contains(&bm.bmWidth) || !(1..=1024).contains(&bm.bmHeight) {
        return None;
    }
    let (w, h) = (bm.bmWidth, bm.bmHeight);
    let hdc = unsafe { GetDC(None) };
    let color = unsafe { read_bits(hdc, ii.hbmColor, w, h) };
    let mask = unsafe { read_bits(hdc, ii.hbmMask, w, h) };
    unsafe { ReleaseDC(None, hdc) };
    let mut px = color?;
    // No alpha at all: transparency lives in the AND mask (1 = transparent).
    if px.iter().all(|p| p >> 24 == 0) {
        for (p, m) in px.iter_mut().zip(mask?) {
            let a = if m & 0x00ff_ffff != 0 { 0 } else { 0xff };
            *p = (a << 24) | (*p & 0x00ff_ffff);
        }
    }
    Some(Image {
        width: w,
        height: h,
        hotspot: (ii.xHotspot as i32, ii.yHotspot as i32),
        px,
    })
}

/// A pointer built from `img` (straight alpha), with a 1bpp AND mask matching its transparency.
unsafe fn make_cursor(img: &Image) -> Option<HICON> {
    let (w, h) = (img.width, img.height);
    let bmi = bitmap_info(w, h);
    let hdc = unsafe { GetDC(None) };
    let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
    let color = unsafe { CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) };
    unsafe { ReleaseDC(None, hdc) };
    let color = color.ok()?;
    if bits.is_null() {
        unsafe {
            let _ = DeleteObject(color);
        }
        return None;
    }
    unsafe { std::ptr::copy_nonoverlapping(img.px.as_ptr(), bits as *mut u32, img.px.len()) };

    let stride = (((w + 15) / 16) * 2) as usize;
    let mut mask = vec![0u8; stride * h as usize];
    for y in 0..h as usize {
        for x in 0..w as usize {
            if img.px[y * w as usize + x] >> 24 == 0 {
                mask[y * stride + x / 8] |= 0x80 >> (x % 8);
            }
        }
    }
    let hmask = unsafe { CreateBitmap(w, h, 1, 1, Some(mask.as_ptr() as *const _)) };
    let ii = ICONINFO {
        fIcon: FALSE,
        xHotspot: img.hotspot.0 as u32,
        yHotspot: img.hotspot.1 as u32,
        hbmMask: hmask,
        hbmColor: color,
    };
    let icon = unsafe { CreateIconIndirect(&ii) };
    unsafe {
        let _ = DeleteObject(color);
        let _ = DeleteObject(hmask);
    }
    icon.ok()
}

unsafe extern "system" fn ghost_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

struct Loaded {
    img: Image,
    ink: Ink,
}

type CropKey = (usize, i32, (i32, i32, i32, i32));

struct Worker {
    shared: &'static Shared,
    mode: u32,
    /// Mode 2: draw the part past the edge on the neighbour (`EdgeCursorSplit`).
    split: bool,
    size_mode: u32,
    base_size: i32,
    log: bool,
    settings_read: Option<Instant>,
    layout_gen: u32,
    layout_checked: bool,
    layout: Option<ZonesLayout>,
    /// Shared handle of each system pointer (stable for the session, content swapped by
    /// `SetSystemCursor`).
    handles: Vec<*mut core::ffi::c_void>,
    images: HashMap<(usize, i32), Option<Rc<Loaded>>>,
    crops: HashMap<CropKey, HICON>,
    current: Option<CropKey>,
    /// Mode 2: the worker wants the system pointers blank (the pointer thread applies it).
    hidden: bool,
    /// Last position seen, for the pointer speed.
    last_move: Option<(Instant, Point<i32>, ZoneId)>,
    /// Pointer speed in pixels per millisecond, smoothed.
    speed: f64,
    /// Blank pointer for when the pointer thread is not there.
    fallback_blank: Option<HICON>,
    /// The screen the pointer was last wholly on: its physical size is kept across an edge.
    origin: Option<ZoneId>,
    /// Since when the pointer is clear of every shared edge while still drawn (see `LINGER`).
    clear_since: Option<Instant>,
    /// The layered window that draws the pointer (mode 2).
    window: HWND,
    shown: bool,
    class_registered: bool,
}

impl Worker {
    fn new(shared: &'static Shared) -> Self {
        let handles = KINDS
            .iter()
            .map(|(idc, _, _)| unsafe { LoadCursorW(None, *idc) }.map(|h| h.0).unwrap_or(std::ptr::null_mut()))
            .collect();
        Worker {
            shared,
            mode: 2,
            split: false,
            size_mode: 0,
            base_size: 32,
            log: false,
            settings_read: None,
            layout_gen: 0,
            layout_checked: false,
            layout: None,
            handles,
            images: HashMap::new(),
            crops: HashMap::new(),
            current: None,
            hidden: false,
            last_move: None,
            speed: 0.0,
            fallback_blank: None,
            origin: None,
            clear_since: None,
            window: HWND::default(),
            shown: false,
            class_registered: false,
        }
    }

    fn run(&mut self) {
        let mut msg = MSG::default();
        unsafe {
            // Create the message queue before anyone can post to it.
            let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
            TID.store(GetCurrentThreadId(), Ordering::SeqCst);
        }
        if read_dword(SETTINGS_KEY, w!("EdgeCursorActive")) == Some(1) {
            // The last run ended with a cropped pointer installed.
            restore_system_cursors();
        }
        // Before any pointer is created on this thread (the crops and their CopyIcon copies).
        let scaling = disable_cursor_scaling();
        self.read_settings();
        self.log_line(&format!(
            "start: mode {} split {} size mode {} base {} cursor scaling {}",
            self.mode,
            self.split as u8,
            self.size_mode,
            self.base_size,
            match scaling {
                Some(previous) => format!("off (was {previous})"),
                None => "not available".to_string(),
            }
        ));

        let mut recheck = false;
        loop {
            let active = self.current.is_some() || self.drawing();
            let timeout = if active || recheck { POLL } else { u32::MAX };
            unsafe {
                let _ = MsgWaitForMultipleObjects(None, FALSE, timeout, QS_ALLINPUT);
            }
            let mut moved = false;
            while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                match msg.message {
                    WM_QUIT => {
                        self.deactivate("quit");
                        return;
                    }
                    WM_EDGE_MOVED => moved = true,
                    _ => unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    },
                }
            }
            let tip = if moved {
                // Cleared before reading, so a move after the read posts again.
                PENDING.store(false, Ordering::SeqCst);
                recheck = true;
                unpack(LAST_POS.load(Ordering::Relaxed))
            } else {
                // Timeout: the hook's last position may predate a clip or be one move early.
                recheck = false;
                cursor_pos()
            };
            self.update(tip);
        }
    }

    fn read_settings(&mut self) {
        let before = (self.mode, self.split);
        self.mode = read_dword(SETTINGS_KEY, w!("EdgeCursor")).unwrap_or(2).min(2);
        self.split = read_dword(SETTINGS_KEY, w!("EdgeCursorSplit")) == Some(1);
        self.size_mode = read_dword(SETTINGS_KEY, w!("EdgeCursorSize")).unwrap_or(0).min(1);
        self.log = read_dword(SETTINGS_KEY, w!("EdgeCursorLog")) == Some(1);
        LOG.store(self.log, Ordering::Relaxed);
        if self.settings_read.is_some() && before != (self.mode, self.split) {
            self.log_line(&format!("settings: mode {} split {}", self.mode, self.split as u8));
        }
        let base = read_dword(CURSORS_KEY, w!("CursorBaseSize")).unwrap_or(32) as i32;
        let base = base.clamp(16, 256);
        if base != self.base_size {
            self.images.clear();
            self.clear_crops();
        }
        self.base_size = base;
        self.settings_read = Some(Instant::now());
        ENABLED.store(self.mode != 0, Ordering::SeqCst);
    }

    fn log_line(&self, line: &str) {
        if self.log {
            log(line);
        }
    }

    fn refresh_layout(&mut self) {
        let generation = LAYOUT_GEN.load(Ordering::Acquire);
        if self.layout_checked && generation == self.layout_gen {
            return;
        }
        let xml = self
            .shared
            .last_layout_xml
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        self.layout = ZonesLayout::from_xml(&xml);
        self.layout_gen = generation;
        self.layout_checked = true;
        self.log_line(&format!(
            "layout {}: {} screens",
            generation,
            self.layout.as_ref().map_or(0, |l| l.main_zones.len())
        ));
    }

    fn update(&mut self, tip: (i32, i32)) {
        let off = self.mode == 0
            || !self.shared.hooked.load(Ordering::SeqCst)
            || self.shared.paused.load(Ordering::SeqCst)
            || self.shared.suspended.load(Ordering::SeqCst);
        if off {
            self.deactivate("hook off, paused or suspended");
            set_quiet(None);
            return;
        }
        self.refresh_layout();
        // A point on no screen (a push past a corner, where Windows keeps the pointer on the
        // nearest screen without a clip): take the real position rather than give up drawing,
        // which would hand the pointer back to Windows at the edge.
        let tip = match self.layout.as_ref() {
            Some(l) if l.containing_pixel(Point::new(tip.0, tip.1)).is_none() => cursor_pos(),
            _ => tip,
        };
        let point = Point::new(tip.0, tip.1);

        // Far from every edge of its screen: nothing can spill, and the hook can stay quiet.
        // (Room for the pointer plus the widest drawn band ahead of a fast one.)
        let margin = self.base_size * 3 + MAX_MARGIN + 8;
        let bounds = match self.layout.as_ref().and_then(|l| l.containing_pixel(point).map(|z| l.arena[z].pixels_bounds())) {
            Some(b) => b,
            None => {
                self.deactivate("tip on no screen");
                set_quiet(None);
                return;
            }
        };
        let quiet = (
            bounds.left() + margin,
            bounds.top() + margin,
            bounds.right() - margin,
            bounds.bottom() - margin,
        );
        // While the pointer is drawn (or Windows' is not back yet) every move must come here.
        let inside = tip.0 >= quiet.0 && tip.0 < quiet.2 && tip.1 >= quiet.1 && tip.1 < quiet.3;
        if inside && !self.drawing() {
            self.deactivate("quiet");
            // Wholly on this screen: the next edge starts from its size.
            self.origin = None;
            self.last_move = None;
            set_quiet(Some(quiet));
            return;
        }
        set_quiet(None);

        // Hidden (typing, touch) or a pointer of the application's own: leave it to Windows.
        let mut ci = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetCursorInfo(&mut ci) }.is_err() || ci.flags != CURSOR_SHOWING {
            self.hide_window();
            return;
        }
        let Some(kind) = self
            .handles
            .iter()
            .position(|&h| !h.is_null() && h == ci.hCursor.0)
        else {
            if self.mode == 2 && self.current.is_none() {
                self.pause_drawn(&format!("pointer {:?} not handled", ci.hCursor.0));
            } else {
                self.deactivate("pointer not handled");
            }
            return;
        };

        if self.settings_read.map_or(true, |t| t.elapsed() >= SETTINGS_EVERY) && !self.installed() {
            self.read_settings();
            if self.mode == 0 {
                self.deactivate("edge cursor off");
                return;
            }
        }

        if self.mode == 1 {
            self.update_crop(point, kind);
        } else {
            self.update_drawn(point, kind);
        }
    }

    /// Mode 1: the system pointer cropped at the edge, nothing drawn on the neighbour.
    fn update_crop(&mut self, point: Point<i32>, kind: usize) {
        if self.hidden {
            self.restore();
        }
        self.hide_window();
        let size = self.size_at((point.x(), point.y()));
        let Some(loaded) = self.image(kind, size) else {
            self.deactivate("crop: no image");
            return;
        };
        let plan = match self.layout.as_ref() {
            Some(layout) => edge_cursor::plan(layout, point, loaded.ink),
            None => None,
        };
        let Some(plan) = plan else {
            self.deactivate("crop: away from the edges");
            return;
        };
        let crop = loaded.img.crop_box(point, plan.keep);
        self.install_crop((kind, size, crop), &loaded.img);
    }

    /// Mode 2: near a shared edge the system pointers are blank and the worker draws the pointer
    /// in one layered window, cut at the edge of the tip's screen. With `split` every piece is
    /// drawn where it physically belongs, and while the pointer straddles two screens it keeps
    /// the physical size of the screen it was last wholly on.
    fn update_drawn(&mut self, point: Point<i32>, kind: usize) {
        if self.current.is_some() {
            self.restore();
        }
        if !self.hidden {
            // Every size this shape can need while blank, loaded while Windows' pointer is up.
            self.preload(kind);
        }
        let Some(zone) = self.layout.as_ref().and_then(|l| l.containing_pixel(point)) else {
            self.deactivate("tip on no screen");
            return;
        };
        self.track_speed(point, zone);
        // Twice at most: once more when the pointer turns out to be wholly on the tip's screen.
        for _ in 0..2 {
            let (origin, origin_middle, tip_bounds) = {
                let Some(layout) = self.layout.as_ref() else {
                    self.deactivate("no layout");
                    return;
                };
                // Drawn on the tip's screen only, the pointer simply has that screen's size.
                let origin = if self.split {
                    self.origin.filter(|o| layout.arena.get(*o).is_some()).unwrap_or(zone)
                } else {
                    zone
                };
                (
                    origin,
                    middle(layout.arena[origin].pixels_bounds()),
                    layout.arena[zone].pixels_bounds(),
                )
            };
            let size = self.size_at(origin_middle);
            let Some(loaded) = self.image(kind, size) else {
                self.deactivate("no image");
                return;
            };
            let margin = self.margin(self.size_at((point.x(), point.y())));
            let Some(layout) = self.layout.as_ref() else {
                self.deactivate("no layout");
                return;
            };
            let k = edge_cursor::physical_scale(layout, point, zone, origin);
            let ink = loaded.ink.scaled(k);
            let straddles = edge_cursor::plan(layout, point, ink).is_some();
            if !straddles && origin != zone {
                // Wholly on the tip's screen now: from here on it has that screen's size.
                self.set_origin(zone);
                continue;
            }
            let near = edge_cursor::parts(layout, point, ink.grown(margin), k);
            let in_band = near.is_some();
            let parts = match near {
                Some(parts) => {
                    self.clear_since = None;
                    parts
                }
                None => {
                    // Clear of every shared edge: after LINGER, Windows draws its own pointer
                    // again, once the pointer thread has reloaded it. Until then ours stays
                    // under the tip.
                    self.set_origin(zone);
                    let since = *self.clear_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= LINGER {
                        self.want_blank(false);
                    }
                    if self.restored() {
                        self.hide_window();
                        return;
                    }
                    vec![edge_cursor::Part {
                        zone,
                        hotspot: (point.x() as f64, point.y() as f64),
                        scale: k,
                        clip: tip_bounds,
                    }]
                }
            };
            // The first part is the tip's screen; the rest are the neighbours' pieces.
            let pieces = if self.split { parts.len() } else { 1 };
            let bitmaps: Vec<GhostBitmap> = parts
                .iter()
                .take(pieces)
                .filter_map(|p| edge_cursor::render_part(&loaded.img, p))
                .collect();
            match edge_cursor::compose(&bitmaps) {
                Some(bmp) => self.show_window(&bmp),
                None => self.hide_window(),
            }
            if in_band {
                if !self.hidden {
                    self.log_line(&format!(
                        "drawn on: kind {kind} size {size} origin {} split {} speed {:.1} px/ms margin {margin}",
                        self.zone_name(origin),
                        self.split as u8,
                        self.speed
                    ));
                }
                // After the drawn pointer is up, so there is no frame without a pointer.
                FIRST_KIND.store(kind, Ordering::Release);
                self.want_blank(true);
                self.set_origin(origin);
            }
            return;
        }
    }

    /// Smoothed speed of the tip on its screen (a crossing's jump is not a speed).
    fn track_speed(&mut self, point: Point<i32>, zone: ZoneId) {
        let now = Instant::now();
        if let Some((then, last, last_zone)) = self.last_move {
            let dt = now.duration_since(then).as_secs_f64() * 1000.0;
            if last_zone == zone && dt > 0.0 {
                let d = ((point.x() - last.x()) as f64).hypot((point.y() - last.y()) as f64);
                let v = d / dt.max(1.0);
                self.speed = if dt > 50.0 { v } else { 0.5 * self.speed + 0.5 * v };
            }
        }
        self.last_move = Some((now, point, zone));
    }

    /// How far ahead of the pointer the drawn band starts: half a pointer, or more for a fast
    /// pointer so a crossing never catches Windows' pointer still up. Doubled while drawing, so
    /// hovering at the border does not flip between the two.
    fn margin(&self, tip_size: i32) -> i32 {
        let ahead = (self.speed * LEAD_MS).round() as i32;
        let m = ahead.max(tip_size / 2).max(8).min(MAX_MARGIN);
        if self.hidden {
            m * 2
        } else {
            m
        }
    }

    fn preload(&mut self, kind: usize) {
        let middles: Vec<(i32, i32)> = match self.layout.as_ref() {
            Some(l) => l
                .main_zones
                .iter()
                .map(|&z| middle(l.arena[z].pixels_bounds()))
                .collect(),
            None => return,
        };
        for m in middles {
            let size = self.size_at(m);
            let _ = self.image(kind, size);
        }
    }

    fn set_origin(&mut self, zone: ZoneId) {
        if self.origin != Some(zone) {
            if self.hidden {
                self.log_line(&format!("origin {}", self.zone_name(zone)));
            }
            self.origin = Some(zone);
        }
    }

    fn zone_name(&self, zone: ZoneId) -> String {
        self.layout
            .as_ref()
            .and_then(|l| l.arena.get(zone))
            .map_or_else(|| "?".to_string(), |z| z.name.clone())
    }

    /// A pointer of ours is installed or wanted: a crop (mode 1) or the blank pointers (mode 2).
    fn installed(&self) -> bool {
        self.current.is_some() || self.hidden
    }

    /// Ask the pointer thread to blank the system pointers or give Windows' back.
    fn want_blank(&mut self, on: bool) {
        if self.hidden == on {
            return;
        }
        self.hidden = on;
        REQ_AT.store(now_ms(), Ordering::Release);
        WANT_BLANK.store(on, Ordering::Release);
        REQ_GEN.fetch_add(1, Ordering::AcqRel);
        let tid = POINTERS_TID.load(Ordering::Acquire);
        let posted = tid != 0
            && unsafe { PostThreadMessageW(tid, WM_POINTERS_APPLY, WPARAM(0), LPARAM(0)) }.is_ok();
        if !posted {
            // No pointer thread to do it: do it here, slow reload included.
            if on {
                blank_all(&mut self.fallback_blank);
            } else {
                restore_system_cursors();
            }
            BLANK_APPLIED.store(on, Ordering::Release);
            DONE_GEN.store(REQ_GEN.load(Ordering::Acquire), Ordering::Release);
        }
        if !on {
            self.log_line("drawn off");
        }
    }

    /// Windows' own pointers are back and nothing is pending.
    fn restored(&self) -> bool {
        !self.hidden
            && DONE_GEN.load(Ordering::Acquire) == REQ_GEN.load(Ordering::Acquire)
            && !BLANK_APPLIED.load(Ordering::Acquire)
    }

    /// The worker is responsible for what is on screen: blank wanted, not yet restored, or
    /// its window up.
    fn drawing(&self) -> bool {
        self.hidden || self.shown || !self.restored()
    }

    /// Pointer size in pixels on the tip's screen, as Windows picks it from the scheme.
    fn size_at(&self, tip: (i32, i32)) -> i32 {
        let dpi = unsafe {
            if self.size_mode == 1 {
                GetDpiForSystem()
            } else {
                let monitor = MonitorFromPoint(POINT { x: tip.0, y: tip.1 }, MONITOR_DEFAULTTONEAREST);
                let (mut x, mut y) = (96u32, 96u32);
                if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y).is_err() {
                    x = 96;
                }
                x
            }
        };
        ((self.base_size as u32 * dpi + 48) / 96) as i32
    }

    fn image(&mut self, kind: usize, size: i32) -> Option<Rc<Loaded>> {
        if let Some(cached) = self.images.get(&(kind, size)) {
            return cached.clone();
        }
        // A pointer from the scheme is read from its file. A built-in one is read from the live
        // pointer: never while ours is installed (a crop is undone first; blank pointers would
        // read as nothing, so that one waits, uncached, for Windows' pointer to be back).
        let from_file = read_string(CURSORS_KEY, KINDS[kind].2).is_some_and(|p| !p.trim().is_empty());
        if !from_file {
            if self.current.is_some() {
                self.restore();
            }
            if self.hidden || BLANK_APPLIED.load(Ordering::Acquire) {
                return None;
            }
        }
        let loaded = unsafe { self.load(kind, size) }.map(Rc::new);
        self.log_line(&format!(
            "image kind {kind} size {size}: {}",
            match &loaded {
                Some(l) => format!(
                    "{}x{} hotspot {:?} ink {:?}",
                    l.img.width, l.img.height, l.img.hotspot, l.ink
                ),
                None => "unusable".to_string(),
            }
        ));
        self.images.insert((kind, size), loaded.clone());
        loaded
    }

    unsafe fn load(&self, kind: usize, size: i32) -> Option<Loaded> {
        let (_, ocr, reg) = KINDS[kind];
        let path = read_string(CURSORS_KEY, reg).filter(|p| !p.trim().is_empty());
        if path.as_deref().is_some_and(|p| p.to_ascii_lowercase().ends_with(".ani")) {
            return None; // animated: cropping would freeze it
        }
        let handle = unsafe {
            match &path {
                Some(p) => {
                    let p = wide(p);
                    LoadImageW(None, PCWSTR(p.as_ptr()), IMAGE_CURSOR, size, size, LR_LOADFROMFILE)
                }
                None => LoadImageW(
                    None,
                    PCWSTR(ocr as usize as *const u16),
                    IMAGE_CURSOR,
                    size,
                    size,
                    IMAGE_FLAGS(0),
                ),
            }
        }
        .ok()?;
        let img = unsafe { read_cursor(HICON(handle.0)) };
        unsafe {
            let _ = DestroyCursor(HCURSOR(handle.0));
        }
        let img = img?;
        let ink = img.ink()?;
        Some(Loaded { img, ink })
    }

    fn install_crop(&mut self, key: CropKey, img: &Image) {
        if self.current == Some(key) {
            return;
        }
        if let Some(current) = self.current {
            if current.0 != key.0 {
                self.restore();
            }
        }
        if self.crops.len() >= CROP_CACHE {
            self.clear_crops();
        }
        let template = match self.crops.get(&key) {
            Some(&t) => t,
            None => match unsafe { make_cursor(&img.cropped(key.2)) } {
                Some(t) => {
                    self.crops.insert(key, t);
                    t
                }
                None => {
                    self.log_line("crop: CreateIconIndirect failed");
                    return;
                }
            },
        };
        // SetSystemCursor takes ownership of (and destroys) what it is given: hand it a copy.
        let Ok(copy) = (unsafe { CopyIcon(template) }) else {
            return;
        };
        if !CROPPED.load(Ordering::SeqCst) {
            set_marker(true);
            self.log_line(&format!("crop on: kind {} size {} box {:?}", key.0, key.1, key.2));
        }
        if unsafe { SetSystemCursor(HCURSOR(copy.0), SYSTEM_CURSOR_ID(KINDS[key.0].1)) }.is_err() {
            unsafe {
                let _ = DestroyIcon(copy);
            }
            self.log_line("crop: SetSystemCursor failed");
            if self.current.is_none() {
                set_marker(false);
            }
            return;
        }
        CROPPED.store(true, Ordering::SeqCst);
        self.current = Some(key);
    }

    /// Undo a crop now, and ask for Windows' pointers back if they are blank.
    fn restore(&mut self) {
        if self.current.take().is_some() {
            restore_system_cursors();
            self.log_line("crop off");
        }
        self.want_blank(false);
    }

    fn clear_crops(&mut self) {
        for (_, icon) in self.crops.drain() {
            unsafe {
                let _ = DestroyIcon(icon);
            }
        }
    }

    fn deactivate(&mut self, why: &str) {
        if self.installed() || self.shown {
            self.log_line(&format!("stop: {why}"));
        }
        self.clear_since = None;
        self.restore();
        self.hide_window();
    }

    /// Mode 2 with nothing of ours to draw (an application's own pointer is up): Windows draws
    /// that one, so the window goes, but the blank pointers stay for `LINGER`. Giving them back
    /// at once, then blanking again when a handled shape returns at the edge, queued the blank
    /// behind a 40-130 ms reload with Windows' pointer showing across the edge meanwhile.
    fn pause_drawn(&mut self, why: &str) {
        if self.shown {
            self.log_line(&format!("pause: {why}"));
        }
        self.hide_window();
        let since = *self.clear_since.get_or_insert_with(Instant::now);
        if since.elapsed() >= LINGER {
            self.want_blank(false);
        }
    }

    fn window(&mut self) -> Option<HWND> {
        if !self.window.is_invalid() {
            return Some(self.window);
        }
        unsafe {
            let hinstance = HINSTANCE(GetModuleHandleW(None).ok()?.0);
            if !self.class_registered {
                let wc = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: Some(ghost_proc),
                    hInstance: hinstance,
                    lpszClassName: GHOST_CLASS,
                    ..Default::default()
                };
                RegisterClassExW(&wc);
                self.class_registered = true;
            }
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
                GHOST_CLASS,
                w!(""),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                hinstance,
                None,
            )
            .ok()?;
            self.window = hwnd;
            Some(hwnd)
        }
    }

    fn show_window(&mut self, bmp: &GhostBitmap) {
        let Some(hwnd) = self.window() else {
            return;
        };
        let (w, h) = (bmp.rect.width(), bmp.rect.height());
        unsafe {
            let screen = GetDC(None);
            let mem = CreateCompatibleDC(screen);
            let bmi = bitmap_info(w, h);
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            if let Ok(dib) = CreateDIBSection(mem, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                if !bits.is_null() {
                    std::ptr::copy_nonoverlapping(bmp.px.as_ptr(), bits as *mut u32, bmp.px.len());
                    let old = SelectObject(mem, dib);
                    let pos = POINT {
                        x: bmp.rect.left(),
                        y: bmp.rect.top(),
                    };
                    let size = SIZE { cx: w, cy: h };
                    let src = POINT { x: 0, y: 0 };
                    let blend = BLENDFUNCTION {
                        BlendOp: AC_SRC_OVER as u8,
                        BlendFlags: 0,
                        SourceConstantAlpha: 255,
                        AlphaFormat: AC_SRC_ALPHA as u8,
                    };
                    let _ = UpdateLayeredWindow(
                        hwnd,
                        screen,
                        Some(&pos as *const POINT),
                        Some(&size as *const SIZE),
                        mem,
                        Some(&src as *const POINT),
                        COLORREF(0),
                        Some(&blend as *const BLENDFUNCTION),
                        ULW_ALPHA,
                    );
                    SelectObject(mem, old);
                }
                let _ = DeleteObject(dib);
            }
            let _ = DeleteDC(mem);
            ReleaseDC(None, screen);
            if !self.shown {
                // Above everything, including other topmost windows that came up meanwhile.
                let _ = SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                self.shown = true;
                self.log_line(&format!(
                    "window on: ({}, {})-({}, {})",
                    bmp.rect.left(),
                    bmp.rect.top(),
                    bmp.rect.right(),
                    bmp.rect.bottom()
                ));
            }
        }
    }

    fn hide_window(&mut self) {
        if self.shown {
            unsafe {
                let _ = ShowWindow(self.window, SW_HIDE);
            }
            self.shown = false;
            self.log_line("window off");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn positions_survive_packing() {
        for (x, y) in [(0, 0), (-1, -1), (3839, -1080), (i32::MIN, i32::MAX), (4521, 2163)] {
            assert_eq!(unpack(pack(x, y)), (x, y));
        }
    }

    #[test]
    fn the_middle_of_a_screen_is_inside_it() {
        // A tall screen right of the main one (Zone::center_pixel would give x = 6101 here).
        let b = crate::geometry::Rect::new(3840, -396, 682, 2560);
        assert_eq!(middle(b), (4181, 884));
    }
}
