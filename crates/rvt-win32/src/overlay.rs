use anyhow::{anyhow, Result};
use rvt_protocol::PillPosition;
use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use windows::core::{w, GUID, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, AC_SRC_ALPHA,
    AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP,
    HDC,
};
use windows::Win32::Graphics::GdiPlus::{
    FontStyleBold, FontStyleRegular, GdipAddPathArc, GdipClosePathFigure, GdipCreateBitmapFromScan0,
    GdipCreateFont, GdipCreateFontFamilyFromName, GdipCreatePath, GdipCreatePen1,
    GdipCreateSolidFill, GdipCreateStringFormat, GdipDeleteBrush, GdipDeleteFont,
    GdipDeleteFontFamily, GdipDeleteGraphics, GdipDeletePath, GdipDeletePen,
    GdipDeleteStringFormat, GdipDisposeImage, GdipDrawLine, GdipDrawPath, GdipDrawString,
    GdipFillEllipse, GdipFillPath, GdipFillPolygon, GdipFillRectangle, GdipGetImageGraphicsContext,
    GdipGraphicsClear, GdipResetWorldTransform, GdipRotateWorldTransform, GdipSaveImageToFile,
    GdipSetSmoothingMode, GdipSetStringFormatFlags, GdipSetStringFormatTrimming,
    GdipSetTextRenderingHint, GdipTranslateWorldTransform, GdiplusShutdown, GdiplusStartup,
    GdiplusStartupInput, GpBitmap, GpBrush, GpFont, GpFontFamily, GpGraphics, GpPath, GpPen,
    PointF, GpSolidFill, GpStringFormat, FillModeAlternate, MatrixOrderPrepend, RectF,
    SmoothingModeAntiAlias, StringFormatFlagsNoWrap, StringTrimmingEllipsisCharacter,
    TextRenderingHintAntiAliasGridFit, UnitPixel,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, GetWindowLongPtrW, KillTimer, LoadCursorW,
    PostMessageW, PostQuitMessage, RegisterClassW, SetTimer, SetWindowLongPtrW, SetWindowPos,
    ShowWindow, SystemParametersInfoW, TrackPopupMenu, TranslateMessage, UpdateLayeredWindow,
    CS_HREDRAW, CS_VREDRAW, GWLP_USERDATA, HWND_TOPMOST, IDC_ARROW, IDC_HAND, MF_CHECKED,
    MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, SPI_GETWORKAREA, SWP_NOACTIVATE, SWP_NOSIZE,
    SWP_NOZORDER, SW_HIDE, SW_SHOWNOACTIVATE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, TPM_BOTTOMALIGN,
    TPM_LEFTALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON, ULW_ALPHA, WM_APP, WM_DESTROY, WM_LBUTTONUP,
    WM_MOUSEMOVE, WM_RBUTTONUP, WM_SETCURSOR, WM_TIMER, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::to_wide_null;

const PIXEL_FORMAT_32BPP_PARGB: i32 = 0x000E_200B;

const CLSID_PNG_ENCODER: GUID = GUID::from_u128(0x557CF406_1A04_11D3_9A73_0000F81EF32E);

const ALIOVA_PINK: u32 = 0xFFE5_6997;
const ALIOVA_YELLOW: u32 = 0xFFFB_C740;
const ALIOVA_BLUE: u32 = 0xFF04_76E8;
const ALIOVA_CYAN: u32 = 0xFF66_D2D6;

const PILL_BG: u32 = 0xF211_1114;
const PILL_BORDER_IDLE: u32 = 0xFF2B_2B33;
const PILL_BORDER_HOVER: u32 = 0xFF44_444F;
const PILL_BORDER_BUSY: u32 = 0xFF04_76E8;
const PILL_BORDER_WARN: u32 = 0xFFFB_C740;
const PILL_BORDER_BLOCKED: u32 = 0xFFE5_6997;

const TEXT_PRIMARY: u32 = 0xFFFF_FFFF;
const TEXT_SECONDARY: u32 = 0xFFA6_A6B2;
const BTN_BG_IDLE: u32 = 0xFF1F_1F26;
const BTN_BG_HOVER: u32 = 0xFF2E_2E38;
const BTN_BG_STOP_HOVER: u32 = 0xFFE5_6997;
const BTN_ICON_IDLE: u32 = 0xFFC4_C4CE;
const BTN_ICON_HOVER: u32 = 0xFFFF_FFFF;

const PILL_WIDTH: i32 = 372;
const PILL_HEIGHT: i32 = 50;
const PILL_MARGIN: i32 = 14;
const ANIM_TIMER_ID: usize = 1;
const ANIM_INTERVAL_MS: u32 = 55;
const WM_RVT_SYNC: u32 = WM_APP + 1;
const WM_MOUSELEAVE: u32 = 0x02A3;

const CMD_POS_TOP: u32 = 1001;
const CMD_POS_RIGHT_MID: u32 = 1002;
const CMD_POS_LEFT_MID: u32 = 1003;
const CMD_POS_TRAY: u32 = 1004;
const CMD_POS_OFF: u32 = 1005;
const CMD_STOP_HIDDEN: u32 = 1006;

#[derive(Debug, Clone)]
pub struct OverlaySnapshot {
    pub position: PillPosition,
    pub visible: bool,
    pub busy: bool,
    pub blocked: bool,
    pub pressure_warn: bool,
    pub headline: String,
    pub detail: String,
    pub active_instances: usize,
    pub managed_pids: Vec<u32>,
}

impl Default for OverlaySnapshot {
    fn default() -> Self {
        Self {
            position: PillPosition::Tray,
            visible: false,
            busy: false,
            blocked: false,
            pressure_warn: false,
            headline: "Revit idle".to_string(),
            detail: "Waiting for agent activity".to_string(),
            active_instances: 0,
            managed_pids: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum OverlayAction {
    SetPosition(PillPosition),
    StopManagedInstances,
}

pub struct OverlayHandle {
    state: Arc<Mutex<OverlaySnapshot>>,
    hwnd_raw: Arc<Mutex<isize>>,
    running: Arc<AtomicBool>,
}

impl OverlayHandle {
    pub fn start<F>(initial: OverlaySnapshot, on_action: F) -> Self
    where
        F: Fn(OverlayAction) + Send + Sync + 'static,
    {
        let state = Arc::new(Mutex::new(initial));
        let hwnd_raw = Arc::new(Mutex::new(0isize));
        let running = Arc::new(AtomicBool::new(true));

        let st_clone = state.clone();
        let hw_clone = hwnd_raw.clone();
        let run_clone = running.clone();
        let cb: Arc<dyn Fn(OverlayAction) + Send + Sync> = Arc::new(on_action);

        std::thread::Builder::new()
            .name("rvt-activity-pill".to_string())
            .spawn(move || {
                let _ = run_overlay_thread(st_clone, hw_clone, run_clone, cb);
            })
            .ok();

        Self {
            state,
            hwnd_raw,
            running,
        }
    }

    pub fn update(&self, snap: OverlaySnapshot) {
        if let Ok(mut guard) = self.state.lock() {
            *guard = snap;
        }
        if let Ok(raw) = self.hwnd_raw.lock() {
            if *raw != 0 {
                unsafe {
                    let _ = PostMessageW(HWND(*raw as *mut c_void), WM_RVT_SYNC, WPARAM(0), LPARAM(0));
                }
            }
        }
    }

    pub fn shutdown(&self) {
        self.running.store(false, Ordering::SeqCst);
        if let Ok(raw) = self.hwnd_raw.lock() {
            if *raw != 0 {
                unsafe {
                    let _ = PostMessageW(
                        HWND(*raw as *mut c_void),
                        WM_DESTROY,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        }
    }
}

impl Drop for OverlayHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub fn compute_pill_coords(work: RECT, position: PillPosition, w: i32, h: i32, margin: i32) -> (i32, i32) {
    let work_w = work.right - work.left;
    let work_h = work.bottom - work.top;
    match position {
        PillPosition::Top => (work.left + (work_w - w) / 2, work.top + margin),
        PillPosition::RightMiddle => (work.right - w - margin, work.top + (work_h - h) / 2),
        PillPosition::LeftMiddle => (work.left + margin, work.top + (work_h - h) / 2),
        PillPosition::Tray | PillPosition::Off => (work.right - w - margin, work.bottom - h - margin),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoverZone {
    None,
    Body,
    MoveButton,
    StopButton,
}

fn hit_test_zone(x: i32, y: i32) -> HoverZone {
    if x < 0 || y < 0 || x >= PILL_WIDTH || y >= PILL_HEIGHT {
        return HoverZone::None;
    }
    let cy = PILL_HEIGHT / 2;
    let stop_cx = PILL_WIDTH - 23;
    let dx_s = x - stop_cx;
    let dy_s = y - cy;
    if dx_s * dx_s + dy_s * dy_s <= 14 * 14 {
        return HoverZone::StopButton;
    }
    let move_cx = PILL_WIDTH - 53;
    let dx_m = x - move_cx;
    let dy_m = y - cy;
    if dx_m * dx_m + dy_m * dy_m <= 14 * 14 {
        return HoverZone::MoveButton;
    }
    HoverZone::Body
}

struct WindowCtx {
    state: Arc<Mutex<OverlaySnapshot>>,
    on_action: Arc<dyn Fn(OverlayAction) + Send + Sync>,
    phase: f32,
    hover: HoverZone,
    tracking_mouse: bool,
    currently_visible: bool,
    last_position: PillPosition,
    mem_dc: HDC,
    dib_bmp: HBITMAP,
    dib_bits: *mut c_void,
}

impl WindowCtx {
    fn free_surface(&mut self) {
        unsafe {
            if !self.dib_bmp.is_invalid() {
                let _ = DeleteObject(self.dib_bmp);
                self.dib_bmp = HBITMAP::default();
            }
            if !self.mem_dc.is_invalid() {
                let _ = DeleteDC(self.mem_dc);
                self.mem_dc = HDC::default();
            }
            self.dib_bits = std::ptr::null_mut();
        }
    }
}

fn run_overlay_thread(
    state: Arc<Mutex<OverlaySnapshot>>,
    hwnd_slot: Arc<Mutex<isize>>,
    running: Arc<AtomicBool>,
    on_action: Arc<dyn Fn(OverlayAction) + Send + Sync>,
) -> Result<()> {
    unsafe {
        let mut gdip_token: usize = 0;
        let startup = GdiplusStartupInput {
            GdiplusVersion: 1,
            DebugEventCallback: 0,
            SuppressBackgroundThread: false.into(),
            SuppressExternalCodecs: false.into(),
        };
        if GdiplusStartup(&mut gdip_token, &startup, std::ptr::null_mut()).0 != 0 {
            return Err(anyhow!("GdiplusStartup failed"));
        }

        let hinstance: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let class_name = w!("RvtAliovaActivityPillClass");

        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(overlay_wnd_proc),
            hInstance: hinstance,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let initial_snap = state.lock().map(|s| s.clone()).unwrap_or_default();
        let work = get_work_area();
        let (x, y) = compute_pill_coords(work, initial_snap.position, PILL_WIDTH, PILL_HEIGHT, PILL_MARGIN);

        let mem_dc = CreateCompatibleDC(HDC::default());
        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: PILL_WIDTH,
            biHeight: -PILL_HEIGHT,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        let dib_bmp = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
            .map_err(|e| anyhow!("CreateDIBSection failed: {e}"))?;
        let _ = SelectObject(mem_dc, dib_bmp);

        let ctx_box = Box::new(WindowCtx {
            state: state.clone(),
            on_action,
            phase: 0.0,
            hover: HoverZone::None,
            tracking_mouse: false,
            currently_visible: false,
            last_position: initial_snap.position,
            mem_dc,
            dib_bmp,
            dib_bits: bits,
        });
        let ctx_ptr = Box::into_raw(ctx_box);

        let hwnd = match CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class_name,
            w!("rvt activity"),
            WS_POPUP,
            x,
            y,
            PILL_WIDTH,
            PILL_HEIGHT,
            None,
            None,
            hinstance,
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                let mut boxed = Box::from_raw(ctx_ptr);
                boxed.free_surface();
                GdiplusShutdown(gdip_token);
                return Err(anyhow!("CreateWindowExW failed: {e}"));
            }
        };

        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx_ptr as isize);
        if let Ok(mut slot) = hwnd_slot.lock() {
            *slot = hwnd.0 as isize;
        }

        SetTimer(hwnd, ANIM_TIMER_ID, ANIM_INTERVAL_MS, None);
        sync_and_render(hwnd, &mut *ctx_ptr);

        let mut msg = MSG::default();
        while running.load(Ordering::SeqCst) && GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = KillTimer(hwnd, ANIM_TIMER_ID);
        if let Ok(mut slot) = hwnd_slot.lock() {
            *slot = 0;
        }
        let _ = DestroyWindow(hwnd);

        let mut boxed = Box::from_raw(ctx_ptr);
        boxed.free_surface();
        GdiplusShutdown(gdip_token);
        Ok(())
    }
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut WindowCtx;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let ctx = &mut *ptr;

    match msg {
        WM_TIMER => {
            if wparam.0 == ANIM_TIMER_ID {
                let snap = ctx.state.lock().map(|s| s.clone()).unwrap_or_default();
                let step = if snap.busy { 0.14 } else { 0.045 };
                ctx.phase = (ctx.phase + step) % (std::f32::consts::TAU * 60.0);
                sync_and_render(hwnd, ctx);
            }
            LRESULT(0)
        }
        WM_RVT_SYNC => {
            sync_and_render(hwnd, ctx);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let zone = hit_test_zone(x, y);
            if !ctx.tracking_mouse {
                let mut tme = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut tme);
                ctx.tracking_mouse = true;
            }
            if zone != ctx.hover {
                ctx.hover = zone;
                sync_and_render(hwnd, ctx);
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            ctx.tracking_mouse = false;
            if ctx.hover != HoverZone::None {
                ctx.hover = HoverZone::None;
                sync_and_render(hwnd, ctx);
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let cursor_id = match ctx.hover {
                HoverZone::MoveButton | HoverZone::StopButton => IDC_HAND,
                _ => IDC_ARROW,
            };
            if let Ok(hcur) = LoadCursorW(None, cursor_id) {
                windows::Win32::UI::WindowsAndMessaging::SetCursor(hcur);
                return LRESULT(1);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_LBUTTONUP => {
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            match hit_test_zone(x, y) {
                HoverZone::MoveButton => {
                    let next_pos = ctx
                        .state
                        .lock()
                        .map(|s| s.position.next_visible())
                        .unwrap_or(PillPosition::Top);
                    (ctx.on_action)(OverlayAction::SetPosition(next_pos));
                }
                HoverZone::StopButton => {
                    (ctx.on_action)(OverlayAction::StopManagedInstances);
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            show_context_menu(hwnd, ctx);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn show_context_menu(hwnd: HWND, ctx: &WindowCtx) {
    let snap = ctx.state.lock().map(|s| s.clone()).unwrap_or_default();
    let Ok(menu) = CreatePopupMenu() else {
        return;
    };

    let add_pos = |id: u32, label: PCWSTR, pos: PillPosition| {
        let mut flags = MF_STRING;
        if snap.position == pos {
            flags |= MF_CHECKED;
        }
        let _ = AppendMenuW(menu, flags, id as usize, label);
    };

    add_pos(CMD_POS_TOP, w!("Position: Top"), PillPosition::Top);
    add_pos(CMD_POS_RIGHT_MID, w!("Position: Right middle"), PillPosition::RightMiddle);
    add_pos(CMD_POS_LEFT_MID, w!("Position: Left middle"), PillPosition::LeftMiddle);
    add_pos(CMD_POS_TRAY, w!("Position: Tray (bottom right)"), PillPosition::Tray);
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MF_STRING, CMD_POS_OFF as usize, w!("Hide activity pill"));
    let stop_flags = if snap.managed_pids.is_empty() {
        MF_STRING | MF_GRAYED
    } else {
        MF_STRING
    };
    let _ = AppendMenuW(
        menu,
        stop_flags,
        CMD_STOP_HIDDEN as usize,
        w!("Stop hidden Revit instances"),
    );

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let cmd = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_LEFTALIGN | TPM_BOTTOMALIGN,
        pt.x,
        pt.y,
        0,
        hwnd,
        None,
    );
    let _ = DestroyMenu(menu);

    match cmd.0 as u32 {
        CMD_POS_TOP => (ctx.on_action)(OverlayAction::SetPosition(PillPosition::Top)),
        CMD_POS_RIGHT_MID => (ctx.on_action)(OverlayAction::SetPosition(PillPosition::RightMiddle)),
        CMD_POS_LEFT_MID => (ctx.on_action)(OverlayAction::SetPosition(PillPosition::LeftMiddle)),
        CMD_POS_TRAY => (ctx.on_action)(OverlayAction::SetPosition(PillPosition::Tray)),
        CMD_POS_OFF => (ctx.on_action)(OverlayAction::SetPosition(PillPosition::Off)),
        CMD_STOP_HIDDEN => (ctx.on_action)(OverlayAction::StopManagedInstances),
        _ => {}
    }
}

unsafe fn get_work_area() -> RECT {
    let mut work = RECT::default();
    let _ = SystemParametersInfoW(
        SPI_GETWORKAREA,
        0,
        Some((&mut work as *mut RECT).cast()),
        SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
    );
    if work.right <= work.left || work.bottom <= work.top {
        work.right = 1920;
        work.bottom = 1040;
    }
    work
}

unsafe fn sync_and_render(hwnd: HWND, ctx: &mut WindowCtx) {
    let snap = ctx.state.lock().map(|s| s.clone()).unwrap_or_default();
    let should_show = snap.visible && snap.position != PillPosition::Off;

    if !should_show {
        if ctx.currently_visible {
            let _ = ShowWindow(hwnd, SW_HIDE);
            ctx.currently_visible = false;
        }
        return;
    }

    let work = get_work_area();
    let (x, y) = compute_pill_coords(work, snap.position, PILL_WIDTH, PILL_HEIGHT, PILL_MARGIN);

    if snap.position != ctx.last_position || !ctx.currently_visible {
        let _ = SetWindowPos(
            hwnd,
            HWND_TOPMOST,
            x,
            y,
            PILL_WIDTH,
            PILL_HEIGHT,
            SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER,
        );
        ctx.last_position = snap.position;
    }

    let mut gp_bmp: *mut GpBitmap = std::ptr::null_mut();
    if GdipCreateBitmapFromScan0(
        PILL_WIDTH,
        PILL_HEIGHT,
        PILL_WIDTH * 4,
        PIXEL_FORMAT_32BPP_PARGB,
        Some(ctx.dib_bits.cast()),
        &mut gp_bmp,
    )
    .0 == 0
        && !gp_bmp.is_null()
    {
        let mut g: *mut GpGraphics = std::ptr::null_mut();
        if GdipGetImageGraphicsContext(gp_bmp.cast(), &mut g).0 == 0 && !g.is_null() {
            draw_pill(g, &snap, ctx.phase, ctx.hover);
            let _ = GdipDeleteGraphics(g);
        }
        let _ = GdipDisposeImage(gp_bmp.cast());
    }

    let dst_pt = POINT { x, y };
    let src_pt = POINT { x: 0, y: 0 };
    let sz = SIZE {
        cx: PILL_WIDTH,
        cy: PILL_HEIGHT,
    };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        BlendFlags: 0,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
    };

    let _ = UpdateLayeredWindow(
        hwnd,
        HDC::default(),
        Some(&dst_pt),
        Some(&sz),
        ctx.mem_dc,
        Some(&src_pt),
        COLORREF(0),
        Some(&blend),
        ULW_ALPHA,
    );

    if !ctx.currently_visible {
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        ctx.currently_visible = true;
    }
}

pub fn render_pill_preview_png(snap: &OverlaySnapshot, phase: f32, out_path: &Path) -> Result<()> {
    unsafe {
        let mut gdip_token: usize = 0;
        let startup = GdiplusStartupInput {
            GdiplusVersion: 1,
            DebugEventCallback: 0,
            SuppressBackgroundThread: false.into(),
            SuppressExternalCodecs: false.into(),
        };
        if GdiplusStartup(&mut gdip_token, &startup, std::ptr::null_mut()).0 != 0 {
            return Err(anyhow!("GdiplusStartup failed"));
        }

        let mut buf = vec![0u8; (PILL_WIDTH * PILL_HEIGHT * 4) as usize];
        let mut gp_bmp: *mut GpBitmap = std::ptr::null_mut();
        let res = (|| -> Result<()> {
            let st = GdipCreateBitmapFromScan0(
                PILL_WIDTH,
                PILL_HEIGHT,
                PILL_WIDTH * 4,
                PIXEL_FORMAT_32BPP_PARGB,
                Some(buf.as_mut_ptr()),
                &mut gp_bmp,
            );
            if st.0 != 0 || gp_bmp.is_null() {
                return Err(anyhow!("GdipCreateBitmapFromScan0 failed: {}", st.0));
            }
            let mut g: *mut GpGraphics = std::ptr::null_mut();
            let stg = GdipGetImageGraphicsContext(gp_bmp.cast(), &mut g);
            if stg.0 != 0 || g.is_null() {
                return Err(anyhow!("GdipGetImageGraphicsContext failed: {}", stg.0));
            }
            draw_pill(g, snap, phase, HoverZone::None);
            let _ = GdipDeleteGraphics(g);

            if let Some(parent) = out_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let out_w = to_wide_null(out_path.as_os_str());
            let sts = GdipSaveImageToFile(
                gp_bmp.cast(),
                PCWSTR(out_w.as_ptr()),
                &CLSID_PNG_ENCODER,
                std::ptr::null(),
            );
            if sts.0 != 0 {
                return Err(anyhow!("GdipSaveImageToFile failed: {}", sts.0));
            }
            Ok(())
        })();

        if !gp_bmp.is_null() {
            let _ = GdipDisposeImage(gp_bmp.cast());
        }
        GdiplusShutdown(gdip_token);
        res
    }
}

unsafe fn draw_pill(g: *mut GpGraphics, snap: &OverlaySnapshot, phase: f32, hover: HoverZone) {
    let _ = GdipGraphicsClear(g, 0x0000_0000);
    let _ = GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
    let _ = GdipSetTextRenderingHint(g, TextRenderingHintAntiAliasGridFit);

    let w = PILL_WIDTH as f32;
    let h = PILL_HEIGHT as f32;

    let pill_path = create_rounded_rect_path(1.0, 1.0, w - 2.0, h - 2.0, (h - 2.0) / 2.0);
    if !pill_path.is_null() {
        let mut bg_brush: *mut GpSolidFill = std::ptr::null_mut();
        if GdipCreateSolidFill(PILL_BG, &mut bg_brush).0 == 0 && !bg_brush.is_null() {
            let _ = GdipFillPath(g, bg_brush as *mut GpBrush, pill_path);
            let _ = GdipDeleteBrush(bg_brush as *mut GpBrush);
        }

        let border_color = if snap.blocked {
            PILL_BORDER_BLOCKED
        } else if snap.pressure_warn {
            PILL_BORDER_WARN
        } else if snap.busy {
            PILL_BORDER_BUSY
        } else if hover != HoverZone::None {
            PILL_BORDER_HOVER
        } else {
            PILL_BORDER_IDLE
        };

        let mut border_pen: *mut GpPen = std::ptr::null_mut();
        if GdipCreatePen1(border_color, 1.25, UnitPixel, &mut border_pen).0 == 0
            && !border_pen.is_null()
        {
            let _ = GdipDrawPath(g, border_pen, pill_path);
            let _ = GdipDeletePen(border_pen);
        }
        let _ = GdipDeletePath(pill_path);
    }

    draw_aliova_four_shapes(g, 29.0, h / 2.0, phase, snap.busy, snap.blocked, snap.pressure_warn);

    if snap.busy {
        let bar_w = 56.0f32;
        let track_left = 60.0f32;
        let track_w = w - 140.0;
        let t = (phase * 0.65).sin() * 0.5 + 0.5;
        let bx = track_left + t * (track_w - bar_w);
        let seg_w = bar_w / 4.0;
        let seg_colors = [ALIOVA_PINK, ALIOVA_YELLOW, ALIOVA_BLUE, ALIOVA_CYAN];
        for (i, &col) in seg_colors.iter().enumerate() {
            let mut b: *mut GpSolidFill = std::ptr::null_mut();
            if GdipCreateSolidFill(col, &mut b).0 == 0 && !b.is_null() {
                let _ = GdipFillRectangle(g, b as *mut GpBrush, bx + i as f32 * seg_w, h - 3.5, seg_w - 0.5, 2.0);
                let _ = GdipDeleteBrush(b as *mut GpBrush);
            }
        }
    }

    let family = create_aliova_font_family();
    if !family.is_null() {
        let mut fmt: *mut GpStringFormat = std::ptr::null_mut();
        let _ = GdipCreateStringFormat(0, 0, &mut fmt);
        if !fmt.is_null() {
            let _ = GdipSetStringFormatFlags(fmt, StringFormatFlagsNoWrap.0);
            let _ = GdipSetStringFormatTrimming(fmt, StringTrimmingEllipsisCharacter);

            let text_left = 56.0f32;
            let text_width = w - 130.0;

            let mut f_head: *mut GpFont = std::ptr::null_mut();
            if GdipCreateFont(family, 12.0, FontStyleBold.0, UnitPixel, &mut f_head).0 == 0
                && !f_head.is_null()
            {
                let mut b: *mut GpSolidFill = std::ptr::null_mut();
                if GdipCreateSolidFill(TEXT_PRIMARY, &mut b).0 == 0 && !b.is_null() {
                    let head_w: Vec<u16> = snap.headline.encode_utf16().collect();
                    let rect = RectF {
                        X: text_left,
                        Y: 8.5,
                        Width: text_width,
                        Height: 17.0,
                    };
                    let _ = GdipDrawString(
                        g,
                        PCWSTR(head_w.as_ptr()),
                        head_w.len() as i32,
                        f_head,
                        &rect,
                        fmt,
                        b as *mut GpBrush,
                    );
                    let _ = GdipDeleteBrush(b as *mut GpBrush);
                }
                let _ = GdipDeleteFont(f_head);
            }

            let mut f_sub: *mut GpFont = std::ptr::null_mut();
            if GdipCreateFont(family, 10.5, FontStyleRegular.0, UnitPixel, &mut f_sub).0 == 0
                && !f_sub.is_null()
            {
                let sub_col = if snap.blocked {
                    ALIOVA_PINK
                } else if snap.pressure_warn {
                    ALIOVA_YELLOW
                } else {
                    TEXT_SECONDARY
                };
                let mut b: *mut GpSolidFill = std::ptr::null_mut();
                if GdipCreateSolidFill(sub_col, &mut b).0 == 0 && !b.is_null() {
                    let sub_w: Vec<u16> = snap.detail.encode_utf16().collect();
                    let rect = RectF {
                        X: text_left,
                        Y: 25.5,
                        Width: text_width,
                        Height: 16.0,
                    };
                    let _ = GdipDrawString(
                        g,
                        PCWSTR(sub_w.as_ptr()),
                        sub_w.len() as i32,
                        f_sub,
                        &rect,
                        fmt,
                        b as *mut GpBrush,
                    );
                    let _ = GdipDeleteBrush(b as *mut GpBrush);
                }
                let _ = GdipDeleteFont(f_sub);
            }
            let _ = GdipDeleteStringFormat(fmt);
        }
        let _ = GdipDeleteFontFamily(family);
    }

    draw_move_button(g, (PILL_WIDTH - 53) as f32, h / 2.0, hover == HoverZone::MoveButton);
    draw_stop_button(
        g,
        (PILL_WIDTH - 23) as f32,
        h / 2.0,
        hover == HoverZone::StopButton,
        !snap.managed_pids.is_empty(),
    );
}

unsafe fn draw_aliova_four_shapes(
    g: *mut GpGraphics,
    cx: f32,
    cy: f32,
    phase: f32,
    busy: bool,
    blocked: bool,
    warn: bool,
) {
    let orbit_r = if busy { 8.6f32 } else { 7.6f32 };
    let pulse = if busy {
        1.0 + (phase * 2.0).sin() * 0.12
    } else if blocked || warn {
        1.0 + (phase * 2.5).sin() * 0.16
    } else {
        1.0 + phase.sin() * 0.05
    };
    let base_angle = if busy { phase * 0.85 } else { phase * 0.25 };

    let a0 = base_angle;
    let x0 = cx + a0.cos() * orbit_r;
    let y0 = cy + a0.sin() * orbit_r;
    draw_regular_polygon(g, x0, y0, 5.2 * pulse, 5, phase * 18.0, ALIOVA_PINK);

    let a1 = base_angle + std::f32::consts::FRAC_PI_2;
    let x1 = cx + a1.cos() * orbit_r;
    let y1 = cy + a1.sin() * orbit_r;
    let r1 = 4.5 * pulse;
    let mut b_yel: *mut GpSolidFill = std::ptr::null_mut();
    if GdipCreateSolidFill(ALIOVA_YELLOW, &mut b_yel).0 == 0 && !b_yel.is_null() {
        let _ = GdipFillEllipse(g, b_yel as *mut GpBrush, x1 - r1, y1 - r1, r1 * 2.0, r1 * 2.0);
        let _ = GdipDeleteBrush(b_yel as *mut GpBrush);
    }

    let a2 = base_angle + std::f32::consts::PI;
    let x2 = cx + a2.cos() * orbit_r;
    let y2 = cy + a2.sin() * orbit_r;
    draw_regular_polygon(g, x2, y2, 5.4 * pulse, 3, -phase * 22.0, ALIOVA_BLUE);

    let a3 = base_angle + 3.0 * std::f32::consts::FRAC_PI_2;
    let x3 = cx + a3.cos() * orbit_r;
    let y3 = cy + a3.sin() * orbit_r;
    draw_rotated_square(g, x3, y3, 7.6 * pulse, phase * 20.0, ALIOVA_CYAN);
}

unsafe fn draw_regular_polygon(
    g: *mut GpGraphics,
    cx: f32,
    cy: f32,
    radius: f32,
    sides: usize,
    rot_deg: f32,
    color: u32,
) {
    let mut pts = Vec::with_capacity(sides);
    let rot_rad = rot_deg.to_radians() - std::f32::consts::FRAC_PI_2;
    for i in 0..sides {
        let theta = rot_rad + std::f32::consts::TAU * (i as f32) / (sides as f32);
        pts.push(PointF {
            X: cx + radius * theta.cos(),
            Y: cy + radius * theta.sin(),
        });
    }
    let mut brush: *mut GpSolidFill = std::ptr::null_mut();
    if GdipCreateSolidFill(color, &mut brush).0 == 0 && !brush.is_null() {
        let _ = GdipFillPolygon(
            g,
            brush as *mut GpBrush,
            pts.as_ptr(),
            pts.len() as i32,
            FillModeAlternate,
        );
        let _ = GdipDeleteBrush(brush as *mut GpBrush);
    }
}

unsafe fn draw_rotated_square(
    g: *mut GpGraphics,
    cx: f32,
    cy: f32,
    side: f32,
    rot_deg: f32,
    color: u32,
) {
    let _ = GdipTranslateWorldTransform(g, cx, cy, MatrixOrderPrepend);
    let _ = GdipRotateWorldTransform(g, rot_deg, MatrixOrderPrepend);
    let mut brush: *mut GpSolidFill = std::ptr::null_mut();
    if GdipCreateSolidFill(color, &mut brush).0 == 0 && !brush.is_null() {
        let _ = GdipFillRectangle(g, brush as *mut GpBrush, -side / 2.0, -side / 2.0, side, side);
        let _ = GdipDeleteBrush(brush as *mut GpBrush);
    }
    let _ = GdipResetWorldTransform(g);
}

unsafe fn draw_move_button(g: *mut GpGraphics, cx: f32, cy: f32, hovered: bool) {
    let r = 12.0f32;
    let bg = if hovered { BTN_BG_HOVER } else { BTN_BG_IDLE };
    let mut b: *mut GpSolidFill = std::ptr::null_mut();
    if GdipCreateSolidFill(bg, &mut b).0 == 0 && !b.is_null() {
        let _ = GdipFillEllipse(g, b as *mut GpBrush, cx - r, cy - r, r * 2.0, r * 2.0);
        let _ = GdipDeleteBrush(b as *mut GpBrush);
    }

    let icon_col = if hovered { BTN_ICON_HOVER } else { BTN_ICON_IDLE };
    let mut pen: *mut GpPen = std::ptr::null_mut();
    if GdipCreatePen1(icon_col, 1.4, UnitPixel, &mut pen).0 == 0 && !pen.is_null() {
        let _ = GdipDrawLine(g, pen, cx - 5.0, cy, cx + 5.0, cy);
        let _ = GdipDrawLine(g, pen, cx, cy - 5.0, cx, cy + 5.0);
        let _ = GdipDeletePen(pen);
    }
    let mut dot: *mut GpSolidFill = std::ptr::null_mut();
    if GdipCreateSolidFill(if hovered { ALIOVA_CYAN } else { icon_col }, &mut dot).0 == 0
        && !dot.is_null()
    {
        let _ = GdipFillEllipse(g, dot as *mut GpBrush, cx - 1.8, cy - 1.8, 3.6, 3.6);
        let _ = GdipDeleteBrush(dot as *mut GpBrush);
    }
}

unsafe fn draw_stop_button(g: *mut GpGraphics, cx: f32, cy: f32, hovered: bool, enabled: bool) {
    let r = 12.0f32;
    let bg = if hovered && enabled {
        BTN_BG_STOP_HOVER
    } else if hovered {
        BTN_BG_HOVER
    } else {
        BTN_BG_IDLE
    };
    let mut b: *mut GpSolidFill = std::ptr::null_mut();
    if GdipCreateSolidFill(bg, &mut b).0 == 0 && !b.is_null() {
        let _ = GdipFillEllipse(g, b as *mut GpBrush, cx - r, cy - r, r * 2.0, r * 2.0);
        let _ = GdipDeleteBrush(b as *mut GpBrush);
    }

    let sq_col = if !enabled {
        0xFF55_5560
    } else if hovered {
        BTN_ICON_HOVER
    } else {
        BTN_ICON_IDLE
    };
    let mut sq: *mut GpSolidFill = std::ptr::null_mut();
    if GdipCreateSolidFill(sq_col, &mut sq).0 == 0 && !sq.is_null() {
        let _ = GdipFillRectangle(g, sq as *mut GpBrush, cx - 3.6, cy - 3.6, 7.2, 7.2);
        let _ = GdipDeleteBrush(sq as *mut GpBrush);
    }
}

unsafe fn create_rounded_rect_path(x: f32, y: f32, w: f32, h: f32, radius: f32) -> *mut GpPath {
    let mut path: *mut GpPath = std::ptr::null_mut();
    if GdipCreatePath(FillModeAlternate, &mut path).0 != 0 || path.is_null() {
        return std::ptr::null_mut();
    }
    let d = (radius * 2.0).min(w).min(h);
    let _ = GdipAddPathArc(path, x, y, d, d, 180.0, 90.0);
    let _ = GdipAddPathArc(path, x + w - d, y, d, d, 270.0, 90.0);
    let _ = GdipAddPathArc(path, x + w - d, y + h - d, d, d, 0.0, 90.0);
    let _ = GdipAddPathArc(path, x, y + h - d, d, d, 90.0, 90.0);
    let _ = GdipClosePathFigure(path);
    path
}

unsafe fn create_aliova_font_family() -> *mut GpFontFamily {
    let mut fam: *mut GpFontFamily = std::ptr::null_mut();
    if GdipCreateFontFamilyFromName(w!("Avenir Next LT Pro"), std::ptr::null_mut(), &mut fam).0 == 0
        && !fam.is_null()
    {
        return fam;
    }
    if GdipCreateFontFamilyFromName(w!("Segoe UI"), std::ptr::null_mut(), &mut fam).0 == 0
        && !fam.is_null()
    {
        return fam;
    }
    let _ = GdipCreateFontFamilyFromName(w!("Arial"), std::ptr::null_mut(), &mut fam);
    fam
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pill_positions_compute_within_work_area() {
        let work = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        };
        assert_eq!(compute_pill_coords(work, PillPosition::Top, 372, 50, 14), (774, 14));
        assert_eq!(
            compute_pill_coords(work, PillPosition::RightMiddle, 372, 50, 14),
            (1534, 495)
        );
        assert_eq!(
            compute_pill_coords(work, PillPosition::LeftMiddle, 372, 50, 14),
            (14, 495)
        );
        assert_eq!(
            compute_pill_coords(work, PillPosition::Tray, 372, 50, 14),
            (1534, 976)
        );
    }

    #[test]
    fn renders_aliova_activity_pill_png() {
        let out = std::env::temp_dir().join(format!("rvt-pill-test-{}.png", std::process::id()));
        let snap = OverlaySnapshot {
            position: PillPosition::Tray,
            visible: true,
            busy: true,
            blocked: false,
            pressure_warn: false,
            headline: "Revit 2026 hidden · 1.1 GB".to_string(),
            detail: "Running: Export screenshot Level 1".to_string(),
            active_instances: 1,
            managed_pids: vec![12345],
        };
        render_pill_preview_png(&snap, 0.8, &out).unwrap();
        let meta = std::fs::metadata(&out).unwrap();
        assert!(meta.len() > 1000, "Expected non-trivial PNG, got {} bytes", meta.len());
        let _ = std::fs::remove_file(&out);
    }
}
