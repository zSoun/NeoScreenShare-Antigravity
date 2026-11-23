use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::mem::size_of;
use windows::core::BOOL;
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, MonitorFromWindow, HDC, HMONITOR, MONITORINFOEXW,
    MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindow, GetWindowLongW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, GWL_EXSTYLE, GW_OWNER, WS_EX_APPWINDOW,
    WS_EX_TOOLWINDOW,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    Screen,
    Window,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl ScreenRect {
    pub fn width(&self) -> u32 {
        (self.right - self.left).max(0) as u32
    }

    pub fn height(&self) -> u32 {
        (self.bottom - self.top).max(0) as u32
    }

    /// Verifica se este retângulo cobre completamente `other` (com tolerância de 2 px).
    pub fn covers(&self, other: &ScreenRect) -> bool {
        const TOL: i32 = 2;
        self.left <= other.left + TOL
            && self.top <= other.top + TOL
            && self.right >= other.right - TOL
            && self.bottom >= other.bottom - TOL
    }
}

impl From<RECT> for ScreenRect {
    fn from(r: RECT) -> Self {
        Self {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaptureSource {
    /// Identificador estável ("monitor:<hmonitor>" ou "window:<hwnd>").
    pub id: String,
    pub kind: SourceKind,
    pub title: String,
    pub handle: isize,
    pub pid: Option<u32>,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
    pub rect: ScreenRect,
    /// Miniatura JPEG em data URL (preenchida sob demanda apenas quando o seletor está aberto).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview_jpeg: Option<String>,
}

/// Lista todos os monitores ativos no sistema.
pub fn list_monitors() -> Result<Vec<CaptureSource>> {
    let mut monitors: Vec<CaptureSource> = Vec::new();
    unsafe {
        let ptr = &mut monitors as *mut Vec<CaptureSource>;
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitor_proc),
            LPARAM(ptr as isize),
        );
    }
    // Ordena monitor principal primeiro
    monitors.sort_by_key(|m| (!m.primary, m.rect.left, m.rect.top));
    for (idx, mon) in monitors.iter_mut().enumerate() {
        let suffix = if mon.primary { " (Principal)" } else { "" };
        mon.title = format!("Monitor {}{} — {}×{}", idx + 1, suffix, mon.width, mon.height);
    }
    Ok(monitors)
}

unsafe extern "system" fn enum_monitor_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let list = &mut *(lparam.0 as *mut Vec<CaptureSource>);
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    if GetMonitorInfoW(hmonitor, &mut info.monitorInfo as *mut _ as *mut _).as_bool() {
        let rect = ScreenRect::from(info.monitorInfo.rcMonitor);
        let primary = (info.monitorInfo.dwFlags & 1) != 0;
        let handle = hmonitor.0 as isize;
        list.push(CaptureSource {
            id: format!("monitor:{handle}"),
            kind: SourceKind::Screen,
            title: String::new(),
            handle,
            pid: None,
            width: rect.width(),
            height: rect.height(),
            primary,
            rect,
            preview_jpeg: None,
        });
    }
    BOOL(1)
}

/// Lista janelas visíveis capturáveis (exclui janelas ocultas, minimizadas, cloaked e do próprio app).
pub fn list_windows(exclude_pid: Option<u32>) -> Result<Vec<CaptureSource>> {
    struct Ctx {
        list: Vec<CaptureSource>,
        exclude_pid: Option<u32>,
    }

    let mut ctx = Ctx {
        list: Vec::new(),
        exclude_pid,
    };

    unsafe extern "system" fn enum_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut Ctx);
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return BOOL(1);
        }

        // Ignora tool windows (tooltips, overlays sem barra de tarefas)
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
            return BOOL(1);
        }

        // Ignora janelas UWP suspensas / em outra área de trabalho virtual (DWM cloaked)
        let mut cloaked: u32 = 0;
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            size_of::<u32>() as u32,
        );
        if cloaked != 0 {
            return BOOL(1);
        }

        // Mantém janelas de topo (ou com WS_EX_APPWINDOW explícito, comum em apps Electron/jogos)
        let owner = GetWindow(hwnd, GW_OWNER).unwrap_or_default();
        if !owner.0.is_null() && (ex_style & WS_EX_APPWINDOW.0) == 0 && IsWindowVisible(owner).as_bool() {
            return BOOL(1);
        }

        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return BOOL(1);
        }

        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || ctx.exclude_pid == Some(pid) {
            return BOOL(1);
        }

        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return BOOL(1);
        }
        let srect = ScreenRect::from(rect);
        if srect.width() < 64 || srect.height() < 64 {
            return BOOL(1);
        }

        let mut buf = vec![0u16; (len + 1) as usize];
        let copied = GetWindowTextW(hwnd, &mut buf);
        if copied <= 0 {
            return BOOL(1);
        }
        let title = String::from_utf16_lossy(&buf[..copied as usize]).trim().to_string();
        if title.is_empty() || title == "Program Manager" {
            return BOOL(1);
        }

        let handle = hwnd.0 as isize;
        ctx.list.push(CaptureSource {
            id: format!("window:{handle}"),
            kind: SourceKind::Window,
            title,
            handle,
            pid: Some(pid),
            width: srect.width(),
            height: srect.height(),
            primary: false,
            rect: srect,
            preview_jpeg: None,
        });

        BOOL(1)
    }

    unsafe {
        let ptr = &mut ctx as *mut Ctx;
        let _ = EnumWindows(Some(enum_window_proc), LPARAM(ptr as isize));
    }

    Ok(ctx.list)
}

/// Retorna o monitor (`HMONITOR` e retângulo) onde uma janela está localizada.
pub fn monitor_for_window(hwnd_raw: isize) -> Option<(isize, ScreenRect)> {
    unsafe {
        let hwnd = HWND(hwnd_raw as *mut _);
        let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if hmon.0.is_null() {
            return None;
        }
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmon, &mut info.monitorInfo as *mut _ as *mut _).as_bool() {
            Some((hmon.0 as isize, ScreenRect::from(info.monitorInfo.rcMonitor)))
        } else {
            None
        }
    }
}

/// Retorna o PID e retângulo da janela atualmente em primeiro plano.
pub fn foreground_window_info() -> Option<(isize, u32, ScreenRect)> {
    unsafe {
        let hwnd = windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow();
        if hwnd.0.is_null() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return None;
        }
        Some((hwnd.0 as isize, pid, ScreenRect::from(rect)))
    }
}

/// Lista monitores e janelas combinados.
pub fn list_all_sources(exclude_pid: Option<u32>) -> Result<Vec<CaptureSource>> {
    let mut all = list_monitors()?;
    all.extend(list_windows(exclude_pid)?);
    Ok(all)
}
