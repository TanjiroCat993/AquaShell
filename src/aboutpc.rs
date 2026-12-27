//! «Об этом ПК» в духе About This Mac: стеклянное окно с нарисованным компьютером, именем ПК,
//! версией Windows, процессором, видеокартой, памятью, экранами, диском и временем работы.
//! Кнопка «Подробнее…» открывает ms-settings:about. Окно одно, перетаскивается за любое место,
//! закрывается Esc, Ctrl+W и красной кнопкой. Сведения собираются в фоновом потоке (реестр, DXGI,
//! диск), окно показывается сразу. Кадры только пока идут пружины, ввод или новый фон.

use std::cell::{Cell, RefCell};
use std::sync::Mutex;
use std::time::Instant;

use windows::core::{w, Result, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_numerics::{Matrix3x2, Vector2};

use crate::anim::Spring;
use crate::dockglass::{DockParams, WM_APP_BACKDROP};
use crate::gfx::{color, rect, Gfx};
use crate::settings::{GlassAppearance, GlassStyle, WindowGlass};

const CLASS: PCWSTR = w!("AquaShellAbout");
/// сведения о ПК собраны (фоновый поток)
const WM_ABOUT_INFO: u32 = 0x8000 + 0x3F4;
/// закрыть сразу (после паники)
const WM_ABOUT_KILL: u32 = 0x8000 + 0x3F5;
const WM_MOUSELEAVE: u32 = 0x02A3;
/// кадры во время перетаскивания (общий цикл стоит в модальном цикле Windows)
const T_DRAG: usize = 1;
const IDLE_FPS: u32 = 2;
const DRAG_FPS: u32 = 60;

// раскладка в логических пикселях панели
const PW: f32 = 380.0;
const PH: f32 = 590.0;
const MARGIN: f32 = 28.0;
const RADIUS: f32 = 24.0;
const LIGHT_Y: f32 = 20.0;
const LIGHT_R: f32 = 6.0;
const TABLE_Y: f32 = 284.0;
const LABEL_R: f32 = 132.0;
const VALUE_L: f32 = 144.0;
const BTN_W: f32 = 148.0;
const BTN_H: f32 = 28.0;
const BTN_Y: f32 = PH - 76.0;

// ---------------------------------------------------------------- сведения о ПК

#[derive(Clone, Debug, Default)]
pub struct PcInfo {
    pub name: String,
    pub os: String,
    pub version: String,
    pub cpu: String,
    pub gpu: String,
    pub ram: String,
    pub displays: String,
    pub disk: String,
    pub uptime: String,
}

impl PcInfo {
    fn rows(&self) -> [(&'static str, &str); 6] {
        [("Процессор", &self.cpu), ("Графика", &self.gpu), ("Память", &self.ram), ("Экраны", &self.displays), ("Диск", &self.disk), ("Работает", &self.uptime)]
    }
}

static INFO: Mutex<Option<PcInfo>> = Mutex::new(None);

fn wstr(b: &[u16]) -> String {
    let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf16_lossy(&b[..n])
}

fn reg_str(key: PCWSTR, name: PCWSTR) -> Option<String> {
    use windows::Win32::System::Registry::*;
    let mut buf = [0u16; 512];
    let mut size = (buf.len() * 2) as u32;
    let r = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, key, name, RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut size)) };
    (r == ERROR_SUCCESS).then(|| wstr(&buf)).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn reg_dword(key: PCWSTR, name: PCWSTR) -> Option<u32> {
    use windows::Win32::System::Registry::*;
    let mut v = 0u32;
    let mut size = 4u32;
    let r = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, key, name, RRF_RT_REG_DWORD, None, Some(&mut v as *mut u32 as *mut _), Some(&mut size)) };
    (r == ERROR_SUCCESS).then_some(v)
}

/// «15,9 ГБ», «476 ГБ» (двоичные гигабайты, как в Проводнике).
fn gb(bytes: u64) -> String {
    let v = bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    let s = if v >= 100.0 { format!("{v:.0}") } else { format!("{v:.1}") };
    let s = s.strip_suffix(".0").map(|x| x.to_string()).unwrap_or(s);
    format!("{} ГБ", s.replace('.', ","))
}

/// 1 поток, 2 потока, 5 потоков.
fn plural(n: u64, one: &str, few: &str, many: &str) -> String {
    let (m10, m100) = (n % 10, n % 100);
    let w = if m10 == 1 && m100 != 11 {
        one
    } else if (2..=4).contains(&m10) && !(12..=14).contains(&m100) {
        few
    } else {
        many
    };
    format!("{n} {w}")
}

fn uptime_text(ms: u64) -> String {
    let m = ms / 60_000;
    let (d, h, mi) = (m / 1440, (m / 60) % 24, m % 60);
    if d > 0 {
        format!("{d} дн. {h} ч {mi} мин")
    } else if h > 0 {
        format!("{h} ч {mi} мин")
    } else {
        format!("{mi} мин")
    }
}

fn os_info() -> (String, String) {
    let key = w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion");
    let build: u32 = reg_str(key, w!("CurrentBuildNumber")).and_then(|b| b.parse().ok()).unwrap_or(0);
    let mut name = reg_str(key, w!("ProductName")).unwrap_or_else(|| "Windows".into());
    // в реестре Windows 11 до сих пор пишет «Windows 10»
    if build >= 22000 {
        name = name.replace("Windows 10", "Windows 11");
    }
    let ubr = reg_dword(key, w!("UBR"));
    let disp = reg_str(key, w!("DisplayVersion"));
    let b = match ubr {
        Some(u) => format!("{build}.{u}"),
        None => build.to_string(),
    };
    let ver = match disp {
        Some(d) => format!("Версия {d} (сборка {b})"),
        None => format!("Сборка {b}"),
    };
    (name, ver)
}

fn cpu_info() -> String {
    use windows::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};
    let raw = reg_str(w!("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0"), w!("ProcessorNameString")).unwrap_or_else(|| "Неизвестный процессор".into());
    let clean = raw.replace("(R)", "").replace("(TM)", "").replace("(tm)", "").replace(" CPU ", " ");
    let name = clean.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut si = SYSTEM_INFO::default();
    unsafe { GetSystemInfo(&mut si) };
    let n = si.dwNumberOfProcessors as u64;
    if n > 0 {
        format!("{name}, {}", plural(n, "поток", "потока", "потоков"))
    } else {
        name
    }
}

fn ram_info() -> String {
    use windows::Win32::System::SystemInformation::*;
    let mut kb = 0u64;
    let installed = unsafe { GetPhysicallyInstalledSystemMemory(&mut kb) }.is_ok() && kb > 0;
    let mut ms = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    let st = unsafe { GlobalMemoryStatusEx(&mut ms) }.is_ok();
    let total = if installed { format!("{} ГБ", ((kb as f64) / 1024.0 / 1024.0).round() as u64) } else if st { gb(ms.ullTotalPhys) } else { "?".into() };
    if st {
        format!("{total}, свободно {}", gb(ms.ullAvailPhys))
    } else {
        total
    }
}

fn gpu_info() -> String {
    use windows::Win32::Graphics::Dxgi::*;
    let mut out: Vec<String> = Vec::new();
    unsafe {
        let Ok(f) = CreateDXGIFactory1::<IDXGIFactory1>() else { return "?".into() };
        let mut i = 0u32;
        while let Ok(a) = f.EnumAdapters1(i) {
            i += 1;
            if i > 16 {
                break;
            }
            let Ok(d) = a.GetDesc1() else { continue };
            if d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                continue;
            }
            let name = wstr(&d.Description).replace("(R)", "").replace("(TM)", "").trim().to_string();
            if name.is_empty() || name.contains("Basic Render") {
                continue;
            }
            let vram = d.DedicatedVideoMemory as u64;
            let line = if vram >= 512 * 1024 * 1024 { format!("{name}, {}", gb(vram)) } else { name };
            if !out.contains(&line) {
                out.push(line);
            }
        }
    }
    if out.is_empty() {
        "?".into()
    } else {
        out.join("\n")
    }
}

/// Имена мониторов из EDID: GDI-имя источника («\\.\DISPLAY1») -> «MONITOR MODEL».
fn monitor_names() -> Vec<(String, String)> {
    use windows::Win32::Devices::Display::*;
    let mut out = Vec::new();
    unsafe {
        let (mut np, mut nm) = (0u32, 0u32);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm) != ERROR_SUCCESS {
            return out;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        if QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None) != ERROR_SUCCESS {
            return out;
        }
        paths.truncate(np as usize);
        for p in &paths {
            let mut src = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            src.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            src.header.size = std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            src.header.adapterId = p.sourceInfo.adapterId;
            src.header.id = p.sourceInfo.id;
            let mut tgt = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
            tgt.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
            tgt.header.size = std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
            tgt.header.adapterId = p.targetInfo.adapterId;
            tgt.header.id = p.targetInfo.id;
            if DisplayConfigGetDeviceInfo(&mut src.header) == 0 && DisplayConfigGetDeviceInfo(&mut tgt.header) == 0 {
                let name = wstr(&tgt.monitorFriendlyDeviceName).trim().to_string();
                if !name.is_empty() {
                    out.push((wstr(&src.viewGdiDeviceName), name));
                }
            }
        }
    }
    out
}

unsafe extern "system" fn enum_mon(h: HMONITOR, _: HDC, _: *mut RECT, l: LPARAM) -> windows::core::BOOL {
    let v = &mut *(l.0 as *mut Vec<(String, RECT, bool)>);
    let mut mi = MONITORINFOEXW::default();
    mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if GetMonitorInfoW(h, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO).as_bool() {
        v.push((wstr(&mi.szDevice), mi.monitorInfo.rcMonitor, mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0));
    }
    windows::core::BOOL(1)
}

fn displays_info() -> String {
    let names = monitor_names();
    let mut mons: Vec<(String, RECT, bool)> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(enum_mon), LPARAM(&mut mons as *mut _ as isize));
    }
    mons.sort_by_key(|m| (!m.2, m.1.left, m.1.top));
    let mut lines = Vec::new();
    for (dev, rc, primary) in &mons {
        let mut dm = DEVMODEW { dmSize: std::mem::size_of::<DEVMODEW>() as u16, ..Default::default() };
        let devw: Vec<u16> = dev.encode_utf16().chain(std::iter::once(0)).collect();
        let ok = unsafe { EnumDisplaySettingsW(PCWSTR(devw.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm) }.as_bool();
        let (w, h) = if ok && dm.dmPelsWidth > 0 { (dm.dmPelsWidth as i32, dm.dmPelsHeight as i32) } else { (rc.right - rc.left, rc.bottom - rc.top) };
        let hz = if ok && dm.dmDisplayFrequency > 1 { format!(", {} Гц", dm.dmDisplayFrequency) } else { String::new() };
        let who = names.iter().find(|n| &n.0 == dev).map(|n| n.1.clone()).unwrap_or_else(|| if *primary { "Основной".into() } else { "Второй".into() });
        lines.push(format!("{who}: {w}\u{00D7}{h}{hz}"));
    }
    if lines.is_empty() {
        "?".into()
    } else {
        lines.join("\n")
    }
}

fn disk_info() -> String {
    use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let drive = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
    let root: Vec<u16> = format!("{drive}\\").encode_utf16().chain(std::iter::once(0)).collect();
    let (mut free, mut total) = (0u64, 0u64);
    if unsafe { GetDiskFreeSpaceExW(PCWSTR(root.as_ptr()), Some(&mut free), Some(&mut total), None) }.is_ok() && total > 0 {
        format!("{drive} свободно {} из {}", gb(free), gb(total))
    } else {
        format!("{drive} ?")
    }
}

fn computer_name() -> String {
    use windows::Win32::System::SystemInformation::{ComputerNameDnsHostname, GetComputerNameExW};
    let mut buf = [0u16; 256];
    let mut n = buf.len() as u32;
    if unsafe { GetComputerNameExW(ComputerNameDnsHostname, Some(PWSTR(buf.as_mut_ptr())), &mut n) }.is_ok() && n > 0 {
        return String::from_utf16_lossy(&buf[..n as usize]);
    }
    std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Этот компьютер".into())
}

/// Собрать сведения (обычно 20-80 мс: реестр, DXGI, диск). Вызывать не на UI-потоке.
pub fn gather() -> PcInfo {
    let (os, version) = os_info();
    PcInfo {
        name: computer_name(),
        os,
        version,
        cpu: cpu_info(),
        gpu: gpu_info(),
        ram: ram_info(),
        displays: displays_info(),
        disk: disk_info(),
        uptime: uptime_text(unsafe { windows::Win32::System::SystemInformation::GetTickCount64() }),
    }
}

// ---------------------------------------------------------------- окно

thread_local! {
    static STATE: RefCell<Option<St>> = const { RefCell::new(None) };
    static CLASS_OK: Cell<bool> = const { Cell::new(false) };
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hit {
    Close,
    More,
}

struct Fonts {
    title: IDWriteTextFormat,
    sub: IDWriteTextFormat,
    small: IDWriteTextFormat,
    label: IDWriteTextFormat,
    value: IDWriteTextFormat,
    button: IDWriteTextFormat,
}

struct Res {
    g: Gfx,
    glass: WindowGlass,
    brush: ID2D1SolidColorBrush,
    fonts: Fonts,
    shape: Option<ID2D1PathGeometry1>,
    rim: Option<ID2D1PathGeometry1>,
    bezel: ID2D1LinearGradientBrush,
    screen: ID2D1LinearGradientBrush,
    glow_a: ID2D1RadialGradientBrush,
    glow_b: ID2D1RadialGradientBrush,
    stand: ID2D1LinearGradientBrush,
    neck: Option<ID2D1PathGeometry1>,
}

struct St {
    hwnd: HWND,
    s: f32,
    hmon: HMONITOR,
    mon: RECT,
    res: Option<Res>,
    info: Option<PcInfo>,
    op: Spring,
    sc: Spring,
    hl_close: Spring,
    hl_btn: Spring,
    hover: Option<Hit>,
    press: Option<Hit>,
    tracking: bool,
    closing: bool,
    need_frame: bool,
    backdrop_fresh: bool,
    backdrop_pending: bool,
    appearance: GlassAppearance,
    in_move: bool,
    last_pos: (i32, i32),
    last_frame: Instant,
}

#[derive(Default)]
struct Post {
    capture: Option<bool>,
    destroy: bool,
    start_backdrop: bool,
    restart_backdrop: bool,
    stop_backdrop: bool,
    open_more: bool,
}

fn stop(position: f32, c: D2D1_COLOR_F) -> D2D1_GRADIENT_STOP {
    D2D1_GRADIENT_STOP { position, color: c }
}

fn stops(d: &ID2D1DeviceContext, s: &[D2D1_GRADIENT_STOP]) -> Result<ID2D1GradientStopCollection1> {
    unsafe { d.CreateGradientStopCollection(s, D2D1_COLOR_SPACE_SRGB, D2D1_COLOR_SPACE_SRGB, D2D1_BUFFER_PRECISION_8BPC_UNORM, D2D1_EXTEND_MODE_CLAMP, D2D1_COLOR_INTERPOLATION_MODE_STRAIGHT) }
}

fn linear(d: &ID2D1DeviceContext, a: Vector2, b: Vector2, s: &[D2D1_GRADIENT_STOP]) -> Result<ID2D1LinearGradientBrush> {
    let coll = stops(d, s)?;
    unsafe { d.CreateLinearGradientBrush(&D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: a, endPoint: b }, None, &coll) }
}

fn radial(d: &ID2D1DeviceContext, c: Vector2, rx: f32, ry: f32, s: &[D2D1_GRADIENT_STOP]) -> Result<ID2D1RadialGradientBrush> {
    let coll = stops(d, s)?;
    let p = D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES { center: c, gradientOriginOffset: Vector2 { x: 0.0, y: 0.0 }, radiusX: rx, radiusY: ry };
    unsafe { d.CreateRadialGradientBrush(&p, None, &coll) }
}

fn text_format(dw: &IDWriteFactory, family: PCWSTR, weight: DWRITE_FONT_WEIGHT, size: f32, align: DWRITE_TEXT_ALIGNMENT, wrap: bool) -> Result<IDWriteTextFormat> {
    unsafe {
        let f = dw.CreateTextFormat(family, None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("ru-ru"))?;
        f.SetTextAlignment(align)?;
        if wrap {
            f.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP)?;
            f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR)?;
        } else {
            f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
            let sign = dw.CreateEllipsisTrimmingSign(&f)?;
            let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
            f.SetTrimming(&trim, &sign)?;
        }
        Ok(f)
    }
}

/// Координаты: логические px панели -> пиксели окна.
#[derive(Clone, Copy)]
struct Map {
    m: f32,
    s: f32,
}

impl Map {
    fn x(&self, v: f32) -> f32 {
        self.m + v * self.s
    }
    fn p(&self, x: f32, y: f32) -> Vector2 {
        Vector2 { x: self.x(x), y: self.x(y) }
    }
    fn r(&self, l: f32, t: f32, r: f32, b: f32) -> D2D_RECT_F {
        rect(self.x(l), self.x(t), self.x(r), self.x(b))
    }
}

// рисунок компьютера (логические px): монитор, экран, подставка
const MON_W: f32 = 180.0;
const MON_H: f32 = 116.0;
const MON_Y: f32 = 46.0;

fn mon_rect() -> (f32, f32, f32, f32) {
    let l = (PW - MON_W) / 2.0;
    (l, MON_Y, l + MON_W, MON_Y + MON_H)
}

fn screen_rect() -> (f32, f32, f32, f32) {
    let (l, t, r, b) = mon_rect();
    (l + 6.0, t + 6.0, r - 6.0, b - 18.0)
}

impl Res {
    fn new(hwnd: HWND, s: f32) -> Result<Res> {
        let (w, h) = win_size(s);
        let g = Gfx::new(hwnd, w as u32, h as u32)?;
        let glass = WindowGlass::new(&g, "об этом ПК");
        let d = &g.d2d;
        let dw = &g.dwrite;
        let text = w!("Segoe UI Variable Text");
        let fonts = Fonts {
            title: text_format(dw, w!("Segoe UI Variable Display"), DWRITE_FONT_WEIGHT_BOLD, 22.0 * s, DWRITE_TEXT_ALIGNMENT_CENTER, false)?,
            sub: text_format(dw, text, DWRITE_FONT_WEIGHT_NORMAL, 13.0 * s, DWRITE_TEXT_ALIGNMENT_CENTER, false)?,
            small: text_format(dw, text, DWRITE_FONT_WEIGHT_NORMAL, 11.5 * s, DWRITE_TEXT_ALIGNMENT_CENTER, false)?,
            label: text_format(dw, text, DWRITE_FONT_WEIGHT_SEMI_BOLD, 12.5 * s, DWRITE_TEXT_ALIGNMENT_TRAILING, true)?,
            value: text_format(dw, text, DWRITE_FONT_WEIGHT_NORMAL, 12.5 * s, DWRITE_TEXT_ALIGNMENT_LEADING, true)?,
            button: text_format(dw, text, DWRITE_FONT_WEIGHT_NORMAL, 13.0 * s, DWRITE_TEXT_ALIGNMENT_CENTER, false)?,
        };
        let brush = unsafe { d.CreateSolidColorBrush(&color(1.0, 1.0, 1.0, 1.0), None)? };
        let mp = Map { m: MARGIN * s, s };
        let panel = mp.r(0.0, 0.0, PW, PH);
        let shape = crate::menu::squircle(&g.d2d_factory, panel, RADIUS * s);
        let rim = crate::menu::squircle(&g.d2d_factory, rect(panel.left + 0.5, panel.top + 0.5, panel.right - 0.5, panel.bottom - 0.5), RADIUS * s - 0.5);
        let (ml, mt, mr, mb) = mon_rect();
        let bezel = linear(d, mp.p(0.0, mt), mp.p(0.0, mb), &[stop(0.0, color(0.90, 0.91, 0.93, 1.0)), stop(0.82, color(0.70, 0.72, 0.76, 1.0)), stop(0.83, color(0.80, 0.82, 0.85, 1.0)), stop(1.0, color(0.66, 0.68, 0.72, 1.0))])?;
        let (sl, st, sr, sb) = screen_rect();
        let screen = linear(d, mp.p(sl, st), mp.p(sr, sb), &[stop(0.0, color(0.04, 0.10, 0.36, 1.0)), stop(0.55, color(0.18, 0.12, 0.52, 1.0)), stop(1.0, color(0.55, 0.16, 0.50, 1.0))])?;
        let glow_a = radial(d, mp.p(sl + 34.0, sb - 10.0), 80.0 * s, 54.0 * s, &[stop(0.0, color(0.20, 0.80, 1.0, 0.85)), stop(1.0, color(0.20, 0.80, 1.0, 0.0))])?;
        let glow_b = radial(d, mp.p(sr - 26.0, st + 14.0), 70.0 * s, 44.0 * s, &[stop(0.0, color(1.0, 0.45, 0.75, 0.75)), stop(1.0, color(1.0, 0.45, 0.75, 0.0))])?;
        let stand = linear(d, mp.p(0.0, mb), mp.p(0.0, mb + 22.0), &[stop(0.0, color(0.62, 0.64, 0.68, 1.0)), stop(1.0, color(0.84, 0.85, 0.88, 1.0))])?;
        let neck = unsafe {
            let cx = (ml + mr) / 2.0;
            let pts = [mp.p(cx - 18.0, mb), mp.p(cx + 18.0, mb), mp.p(cx + 26.0, mb + 18.0), mp.p(cx - 26.0, mb + 18.0)];
            g.d2d_factory.CreatePathGeometry().ok().and_then(|geo| {
                let sink = geo.Open().ok()?;
                sink.BeginFigure(pts[0], D2D1_FIGURE_BEGIN_FILLED);
                sink.AddLines(&pts[1..]);
                sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                sink.Close().ok()?;
                Some(geo)
            })
        };
        Ok(Res { g, glass, brush, fonts, shape, rim, bezel, screen, glow_a, glow_b, stand, neck })
    }
}

fn win_size(s: f32) -> (i32, i32) {
    (((PW + 2.0 * MARGIN) * s).round() as i32, ((PH + 2.0 * MARGIN) * s).round() as i32)
}

fn window_rect(hwnd: HWND) -> RECT {
    let mut wr = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut wr);
    }
    wr
}

fn monitor_info(hmon: HMONITOR) -> (RECT, RECT, f32) {
    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    let (mut dx, mut dy) = (96u32, 96u32);
    unsafe {
        let _ = GetMonitorInfoW(hmon, &mut mi);
        let _ = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
    }
    (mi.rcMonitor, mi.rcWork, (dx as f32 / 96.0).clamp(0.5, 4.0))
}

impl St {
    fn springs_mut(&mut self) -> [&mut Spring; 4] {
        [&mut self.op, &mut self.sc, &mut self.hl_close, &mut self.hl_btn]
    }

    fn settled(&self) -> bool {
        [&self.op, &self.sc, &self.hl_close, &self.hl_btn].iter().all(|s| s.settled())
    }

    fn wants_frames(&self) -> bool {
        self.need_frame || self.backdrop_fresh || self.closing || self.backdrop_pending || !self.settled()
    }

    fn to_logical(&self, x: i32, y: i32) -> (f32, f32) {
        let m = MARGIN * self.s;
        ((x as f32 - m) / self.s, (y as f32 - m) / self.s)
    }

    fn hit(&self, lx: f32, ly: f32) -> Option<Hit> {
        let (dx, dy) = (lx - LIGHT_Y, ly - LIGHT_Y);
        if dx * dx + dy * dy <= (LIGHT_R + 3.0) * (LIGHT_R + 3.0) {
            return Some(Hit::Close);
        }
        let bl = (PW - BTN_W) / 2.0;
        if lx >= bl && lx <= bl + BTN_W && ly >= BTN_Y && ly <= BTN_Y + BTN_H {
            return Some(Hit::More);
        }
        None
    }

    fn set_hover(&mut self, h: Option<Hit>) {
        if h == self.hover {
            return;
        }
        self.hover = h;
        self.hl_close.set(if h == Some(Hit::Close) { 1.0 } else { 0.0 });
        self.hl_btn.set(if h == Some(Hit::More) { 1.0 } else { 0.0 });
        self.need_frame = true;
    }

    fn close(&mut self, post: &mut Post) {
        if self.closing {
            return;
        }
        self.closing = true;
        self.op = retune(&self.op, 0.18, 1.0, 0.0);
        self.sc = retune(&self.sc, 0.18, 1.0, 0.97);
        post.capture = Some(false);
        self.need_frame = true;
    }

    fn frame(&mut self, post: &mut Post) {
        let now = Instant::now();
        let mut dt = now.duration_since(self.last_frame).as_secs_f32();
        if dt > 0.1 {
            dt = 1.0 / 60.0;
        }
        let dt = dt.clamp(0.001, 0.05);
        self.last_frame = now;
        for sp in self.springs_mut() {
            sp.step(dt);
        }
        if self.closing && (self.op.value <= 0.01 || self.op.settled()) {
            post.destroy = true;
            return;
        }
        if self.backdrop_pending && (self.in_move || (self.op.settled() && self.sc.settled())) {
            self.backdrop_pending = false;
            post.start_backdrop = true;
        }
        post.stop_backdrop = !self.appearance.live() && self.res.as_ref().is_some_and(|r| r.glass.capturing());
        self.pull_backdrop();
        self.need_frame = false;
        self.backdrop_fresh = false;
        if !self.render(true) {
            post.destroy = true;
        }
    }

    fn pull_backdrop(&mut self) {
        let Some(res) = self.res.as_mut() else { return };
        let wr = window_rect(self.hwnd);
        let moved = (wr.left, wr.top) != self.last_pos;
        self.last_pos = (wr.left, wr.top);
        if self.appearance.live() && (self.backdrop_fresh || moved) {
            res.glass.pull(&res.g, wr);
        } else if self.appearance.wallpaper() && moved {
            res.glass.pull_wallpaper(&res.g, self.hwnd, wr);
        }
    }

    /// Кадр. present=false: только в буфер (PNG в тестах). false: отрисовка сломалась.
    fn render(&self, present: bool) -> bool {
        let Some(res) = self.res.as_ref() else { return true };
        let s = self.s;
        let g = &res.g;
        let op = self.op.value.clamp(0.0, 1.0);
        let k = self.sc.value;
        let mp = Map { m: MARGIN * s, s };
        let panel = mp.r(0.0, 0.0, PW, PH);
        let (cx, cy) = ((panel.left + panel.right) / 2.0, (panel.top + panel.bottom) / 2.0);
        g.clear();
        let use_glass = self.appearance.style != GlassStyle::Plain && res.glass.available();
        if use_glass && op > 0.003 {
            let p = DockParams {
                view_size: [g.w as f32, g.h as f32],
                panel_center: [cx, cy],
                panel_half: [(panel.right - panel.left) / 2.0 * k, (panel.bottom - panel.top) / 2.0 * k],
                radius: RADIUS * s * k,
                liquid: 1.0,
                dpi: s,
                mouse: [-1.0, -1.0],
                opacity: op,
                ..Default::default()
            };
            res.glass.draw(g, &p, self.appearance.style);
        }
        let d = &g.d2d;
        let r = unsafe {
            d.BeginDraw();
            d.SetTransform(&Matrix3x2::identity());
            if op > 0.003 {
                d.SetTransform(&Matrix3x2 { m11: k, m12: 0.0, m21: 0.0, m22: k, m31: cx * (1.0 - k), m32: cy * (1.0 - k) });
                let layered = op < 0.999;
                if layered {
                    let lp = D2D1_LAYER_PARAMETERS1 {
                        contentBounds: rect(-1e6, -1e6, 1e6, 1e6),
                        geometricMask: std::mem::ManuallyDrop::new(None),
                        maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                        maskTransform: Matrix3x2::identity(),
                        opacity: op,
                        opacityBrush: std::mem::ManuallyDrop::new(None),
                        layerOptions: D2D1_LAYER_OPTIONS1_NONE,
                    };
                    d.PushLayer(&lp, None);
                }
                self.draw_body(res, mp, use_glass);
                if layered {
                    d.PopLayer();
                }
            }
            d.EndDraw(None, None)
        };
        if let Err(e) = r {
            crate::log(&format!("об этом ПК: EndDraw: {e}"));
            return false;
        }
        if present {
            g.present();
        }
        true
    }

    fn draw_body(&self, res: &Res, mp: Map, use_glass: bool) {
        let s = self.s;
        let d = &res.g.d2d;
        let b = &res.brush;
        let panel = mp.r(0.0, 0.0, PW, PH);
        let fill = |c: D2D1_COLOR_F, rc: D2D_RECT_F, rad: f32| unsafe {
            b.SetColor(&c);
            d.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: rc, radiusX: rad, radiusY: rad }, b);
        };
        let text = |t: &str, f: &IDWriteTextFormat, rc: D2D_RECT_F, c: D2D1_COLOR_F| {
            let w: Vec<u16> = t.encode_utf16().collect();
            unsafe {
                b.SetColor(&c);
                d.DrawText(&w, f, &rc, b, D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL);
            }
        };
        unsafe {
            // Подложка с тенью для режима без стекла.
            if !use_glass {
                for i in (1..=8).rev() {
                    let e = i as f32 * 2.4 * s;
                    fill(color(0.0, 0.0, 0.0, 0.035), rect(panel.left - e, panel.top - e + 4.0 * s, panel.right + e, panel.bottom + e + 4.0 * s), RADIUS * s + e);
                }
                let tint = color(0.11, 0.11, 0.12, 0.96);
                match &res.shape {
                    Some(geo) => {
                        b.SetColor(&tint);
                        d.FillGeometry(geo, b, None);
                    }
                    None => fill(tint, panel, RADIUS * s),
                }
            }

            // кнопки окна: красная закрывает, остальные неактивны (как в About This Mac)
            for (i, c) in [color(1.0, 0.37, 0.34, 1.0), color(1.0, 1.0, 1.0, 0.18), color(1.0, 1.0, 1.0, 0.18)].iter().enumerate() {
                let p = mp.p(LIGHT_Y + i as f32 * 20.0, LIGHT_Y);
                b.SetColor(c);
                d.FillEllipse(&D2D1_ELLIPSE { point: p, radiusX: LIGHT_R * s, radiusY: LIGHT_R * s }, b);
            }
            let hc = self.hl_close.value.clamp(0.0, 1.0);
            if hc > 0.01 {
                let p = mp.p(LIGHT_Y, LIGHT_Y);
                let e = 2.6 * s;
                b.SetColor(&color(0.35, 0.02, 0.0, 0.85 * hc));
                d.DrawLine(Vector2 { x: p.x - e, y: p.y - e }, Vector2 { x: p.x + e, y: p.y + e }, b, 1.4 * s, None);
                d.DrawLine(Vector2 { x: p.x - e, y: p.y + e }, Vector2 { x: p.x + e, y: p.y - e }, b, 1.4 * s, None);
            }

            self.draw_computer(res, mp);

            // имя и система
            let info = self.info.clone().unwrap_or_default();
            let name = if info.name.is_empty() { "Этот компьютер".to_string() } else { info.name.clone() };
            text(&name, &res.fonts.title, mp.r(20.0, 190.0, PW - 20.0, 222.0), color(1.0, 1.0, 1.0, 0.97));
            text(if info.os.is_empty() { "Windows" } else { &info.os }, &res.fonts.sub, mp.r(20.0, 224.0, PW - 20.0, 244.0), color(1.0, 1.0, 1.0, 0.80));
            text(&info.version, &res.fonts.small, mp.r(20.0, 244.0, PW - 20.0, 262.0), color(1.0, 1.0, 1.0, 0.50));

            // таблица: подпись справа налево, значение слева направо, длинное значение переносится
            let mut y = TABLE_Y;
            let have = self.info.is_some();
            for (label, val) in info.rows() {
                let v = if have { val } else { "…" };
                let vw: Vec<u16> = v.encode_utf16().collect();
                let maxw = (PW - 24.0 - VALUE_L) * s;
                let mut h = 17.0 * s;
                if let Ok(lay) = res.g.dwrite.CreateTextLayout(&vw, &res.fonts.value, maxw, 400.0 * s) {
                    let mut m = DWRITE_TEXT_METRICS::default();
                    if lay.GetMetrics(&mut m).is_ok() {
                        h = m.height.max(h);
                    }
                    b.SetColor(&color(1.0, 1.0, 1.0, 0.66));
                    d.DrawTextLayout(mp.p(VALUE_L, y), &lay, b, D2D1_DRAW_TEXT_OPTIONS_NONE);
                }
                text(label, &res.fonts.label, mp.r(16.0, y, LABEL_R, y + 20.0), color(1.0, 1.0, 1.0, 0.94));
                y += h / s + 9.0;
            }

            // «Подробнее…»
            let bl = (PW - BTN_W) / 2.0;
            let hb = self.hl_btn.value.clamp(0.0, 1.0);
            let pressed = self.press == Some(Hit::More) && self.hover == Some(Hit::More);
            let a = 0.13 + 0.08 * hb + if pressed { 0.06 } else { 0.0 };
            let brc = mp.r(bl, BTN_Y, bl + BTN_W, BTN_Y + BTN_H);
            fill(color(1.0, 1.0, 1.0, a), brc, 7.0 * s);
            b.SetColor(&color(1.0, 1.0, 1.0, 0.10));
            d.DrawRoundedRectangle(&D2D1_ROUNDED_RECT { rect: rect(brc.left + 0.5, brc.top + 0.5, brc.right - 0.5, brc.bottom - 0.5), radiusX: 7.0 * s, radiusY: 7.0 * s }, b, 1.0, None);
            text("Подробнее…", &res.fonts.button, brc, color(1.0, 1.0, 1.0, 0.95));
            text("AquaShell для Windows", &res.fonts.small, mp.r(20.0, PH - 38.0, PW - 20.0, PH - 20.0), color(1.0, 1.0, 1.0, 0.36));

            if !use_glass {
                b.SetColor(&color(1.0, 1.0, 1.0, 0.12));
                if let Some(geo) = &res.rim {
                    d.DrawGeometry(geo, b, 1.0, None);
                }
            }
        }
    }

    /// Нарисованный компьютер: монитор с серебристой рамкой, экран с сиянием, строка меню и док на нём, подставка.
    fn draw_computer(&self, res: &Res, mp: Map) {
        let s = self.s;
        let d = &res.g.d2d;
        let b = &res.brush;
        let (ml, mt, mr, mb) = mon_rect();
        let (sl, st, sr, sb) = screen_rect();
        let cx = (ml + mr) / 2.0;
        unsafe {
            // тень под подставкой
            b.SetColor(&color(0.0, 0.0, 0.0, 0.28));
            d.FillEllipse(&D2D1_ELLIPSE { point: mp.p(cx, mb + 22.0), radiusX: 54.0 * s, radiusY: 4.0 * s }, b);
            // подставка: ножка и основание
            if let Some(n) = &res.neck {
                d.FillGeometry(n, &res.stand, None);
            }
            d.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: mp.r(cx - 44.0, mb + 16.0, cx + 44.0, mb + 21.0), radiusX: 2.5 * s, radiusY: 2.5 * s }, &res.stand);
            // корпус монитора
            d.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: mp.r(ml, mt, mr, mb), radiusX: 9.0 * s, radiusY: 9.0 * s }, &res.bezel);
            // чёрная рамка вокруг экрана
            b.SetColor(&color(0.05, 0.05, 0.07, 1.0));
            d.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: mp.r(sl - 2.0, st - 2.0, sr + 2.0, sb + 2.0), radiusX: 5.0 * s, radiusY: 5.0 * s }, b);
            // экран: градиент и два мягких пятна света
            let scr = mp.r(sl, st, sr, sb);
            d.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: scr, radiusX: 3.0 * s, radiusY: 3.0 * s }, &res.screen);
            d.PushAxisAlignedClip(&scr, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            d.FillEllipse(&D2D1_ELLIPSE { point: mp.p(sl + 34.0, sb - 10.0), radiusX: 80.0 * s, radiusY: 54.0 * s }, &res.glow_a);
            d.FillEllipse(&D2D1_ELLIPSE { point: mp.p(sr - 26.0, st + 14.0), radiusX: 70.0 * s, radiusY: 44.0 * s }, &res.glow_b);
            // строка меню на экране
            b.SetColor(&color(0.0, 0.0, 0.0, 0.28));
            d.FillRectangle(&mp.r(sl, st, sr, st + 6.0), b);
            b.SetColor(&color(1.0, 1.0, 1.0, 0.85));
            d.FillEllipse(&D2D1_ELLIPSE { point: mp.p(sl + 5.0, st + 3.0), radiusX: 1.6 * s, radiusY: 1.6 * s }, b);
            for (i, wdt) in [10.0f32, 8.0, 9.0].iter().enumerate() {
                let x = sl + 11.0 + i as f32 * 13.0;
                b.SetColor(&color(1.0, 1.0, 1.0, 0.55));
                d.FillRectangle(&mp.r(x, st + 2.4, x + wdt, st + 3.6), b);
            }
            // чёлка по центру
            b.SetColor(&color(0.0, 0.0, 0.0, 0.9));
            d.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: mp.r(cx - 12.0, st, cx + 12.0, st + 6.0), radiusX: 3.0 * s, radiusY: 3.0 * s }, b);
            // окно на экране
            b.SetColor(&color(1.0, 1.0, 1.0, 0.16));
            d.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: mp.r(sl + 30.0, st + 16.0, sl + 100.0, st + 62.0), radiusX: 3.0 * s, radiusY: 3.0 * s }, b);
            b.SetColor(&color(1.0, 1.0, 1.0, 0.25));
            d.FillRectangle(&mp.r(sl + 30.0, st + 16.0, sl + 100.0, st + 21.0), b);
            // док
            let dock_w = 62.0;
            let (dl, dt) = (cx - dock_w / 2.0, sb - 13.0);
            b.SetColor(&color(1.0, 1.0, 1.0, 0.22));
            d.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: mp.r(dl, dt, dl + dock_w, sb - 3.0), radiusX: 3.0 * s, radiusY: 3.0 * s }, b);
            let cols = [color(0.25, 0.60, 1.0, 1.0), color(0.85, 0.47, 0.34, 1.0), color(0.35, 0.40, 0.95, 1.0), color(0.20, 0.65, 0.95, 1.0), color(1.0, 0.80, 0.20, 1.0)];
            for (i, c) in cols.iter().enumerate() {
                let x = dl + 4.0 + i as f32 * 11.6;
                b.SetColor(c);
                d.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: mp.r(x, dt + 1.8, x + 8.0, dt + 8.2), radiusX: 1.8 * s, radiusY: 1.8 * s }, b);
            }
            d.PopAxisAlignedClip();
            // блик стекла экрана
            b.SetColor(&color(1.0, 1.0, 1.0, 0.06));
            let geo = res.g.d2d_factory.CreatePathGeometry().ok();
            if let Some(geo) = geo {
                if let Ok(sink) = geo.Open() {
                    sink.BeginFigure(mp.p(sl, st), D2D1_FIGURE_BEGIN_FILLED);
                    sink.AddLines(&[mp.p(sl + 70.0, st), mp.p(sl + 30.0, sb), mp.p(sl, sb)]);
                    sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                    if sink.Close().is_ok() {
                        d.FillGeometry(&geo, b, None);
                    }
                }
            }
            // камера над экраном и подбородок
            b.SetColor(&color(0.15, 0.15, 0.18, 1.0));
            d.FillEllipse(&D2D1_ELLIPSE { point: mp.p(cx, mt + 3.0), radiusX: 1.1 * s, radiusY: 1.1 * s }, b);
            b.SetColor(&color(1.0, 1.0, 1.0, 0.35));
            d.FillRectangle(&mp.r(ml + 8.0, mb - 1.0, mr - 8.0, mb - 0.4), b);
        }
    }

    fn on_message(&mut self, msg: u32, wp: WPARAM, lp: LPARAM, post: &mut Post) -> Option<LRESULT> {
        let client = || ((lp.0 & 0xFFFF) as u16 as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as u16 as i16 as i32);
        match msg {
            WM_MOUSEMOVE => {
                if !self.tracking {
                    let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: self.hwnd, dwHoverTime: 0 };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                    self.tracking = true;
                }
                let (x, y) = client();
                let (lx, ly) = self.to_logical(x, y);
                let h = if self.closing { None } else { self.hit(lx, ly) };
                self.set_hover(h);
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE => {
                self.tracking = false;
                if self.press.is_none() {
                    self.set_hover(None);
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                let (x, y) = client();
                let (lx, ly) = self.to_logical(x, y);
                if let Some(h) = self.hit(lx, ly) {
                    self.press = Some(h);
                    self.set_hover(Some(h));
                    post.capture = Some(true);
                    self.need_frame = true;
                }
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let (x, y) = client();
                let (lx, ly) = self.to_logical(x, y);
                let pressed = self.press.take();
                post.capture = Some(false);
                if let (Some(p), Some(h)) = (pressed, self.hit(lx, ly)) {
                    if p == h {
                        match h {
                            Hit::Close => self.close(post),
                            Hit::More => post.open_more = true,
                        }
                    }
                }
                self.need_frame = true;
                Some(LRESULT(0))
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                let vk = wp.0 as u16;
                let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
                if vk == VK_ESCAPE.0 || (ctrl && vk == b'W' as u16) {
                    self.close(post);
                    return Some(LRESULT(0));
                }
                None
            }
            WM_NCHITTEST => {
                if self.closing {
                    return Some(LRESULT(HTNOWHERE as isize));
                }
                let mut pt = POINT { x: client().0, y: client().1 };
                unsafe {
                    let _ = ScreenToClient(self.hwnd, &mut pt);
                }
                let (lx, ly) = self.to_logical(pt.x, pt.y);
                let inside = lx >= 0.0 && ly >= 0.0 && lx <= PW && ly <= PH;
                let code = if !inside {
                    HTNOWHERE
                } else if self.hit(lx, ly).is_some() {
                    HTCLIENT
                } else {
                    HTCAPTION
                };
                Some(LRESULT(code as isize))
            }
            WM_NCMOUSEMOVE => {
                // над шапкой (HTCAPTION) клиентских WM_MOUSEMOVE нет: подсветку кнопок снимаем здесь
                self.set_hover(None);
                None
            }
            WM_ENTERSIZEMOVE => {
                self.in_move = true;
                if self.backdrop_pending {
                    self.backdrop_pending = false;
                    post.start_backdrop = true;
                }
                if let Some(res) = &self.res {
                    res.glass.set_fps(DRAG_FPS);
                }
                unsafe {
                    SetTimer(Some(self.hwnd), T_DRAG, 15, None);
                }
                None
            }
            WM_EXITSIZEMOVE => {
                self.in_move = false;
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), T_DRAG);
                }
                if let Some(res) = &self.res {
                    res.glass.set_fps(IDLE_FPS);
                }
                let hm = unsafe { MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST) };
                if hm != self.hmon {
                    // другой монитор: захват фона нужен с него (масштаб окна оставляем прежним)
                    self.hmon = hm;
                    self.mon = monitor_info(hm).0;
                    post.restart_backdrop = self.appearance.live();
                }
                self.backdrop_fresh = true;
                self.need_frame = true;
                None
            }
            WM_TIMER => {
                if wp.0 == T_DRAG {
                    self.backdrop_fresh = true;
                    self.frame(post);
                }
                Some(LRESULT(0))
            }
            WM_MOVE => {
                self.backdrop_fresh = true;
                self.need_frame = true;
                None
            }
            WM_DISPLAYCHANGE => {
                self.hmon = unsafe { MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST) };
                self.mon = monitor_info(self.hmon).0;
                self.last_pos = (i32::MIN, i32::MIN);
                self.need_frame = true;
                post.restart_backdrop = self.appearance.live();
                None
            }
            WM_APP_BACKDROP => {
                self.backdrop_fresh = true;
                Some(LRESULT(0))
            }
            WM_ABOUT_INFO => {
                if let Some(i) = INFO.lock().ok().and_then(|g| g.clone()) {
                    self.info = Some(i);
                    self.need_frame = true;
                }
                Some(LRESULT(0))
            }
            WM_ABOUT_KILL => {
                post.destroy = true;
                Some(LRESULT(0))
            }
            WM_ACTIVATE => {
                self.need_frame = true;
                None
            }
            WM_CLOSE => {
                self.close(post);
                Some(LRESULT(0))
            }
            WM_DPICHANGED => Some(LRESULT(0)),
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_PAINT => {
                unsafe {
                    let mut ps = PAINTSTRUCT::default();
                    let _ = BeginPaint(self.hwnd, &mut ps);
                    let _ = EndPaint(self.hwnd, &ps);
                }
                self.need_frame = true;
                Some(LRESULT(0))
            }
            _ => None,
        }
    }
}

fn retune(sp: &Spring, response: f32, damping: f32, target: f32) -> Spring {
    let mut n = Spring::unit(sp.value, response, damping);
    n.velocity = sp.velocity;
    n.target = target;
    n
}

fn register_class(hinst: HINSTANCE) -> bool {
    if CLASS_OK.with(|c| c.get()) {
        return true;
    }
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            crate::log("об этом ПК: RegisterClassExW не удался");
            return false;
        }
    }
    CLASS_OK.with(|c| c.set(true));
    true
}

/// Сведения в фоне; окно hwnd получит WM_ABOUT_INFO.
fn spawn_gather(hwnd: HWND) {
    let h = hwnd.0 as isize;
    let r = std::thread::Builder::new().name("aboutpc".into()).spawn(move || {
        let info = std::panic::catch_unwind(gather).unwrap_or_default();
        if let Ok(mut g) = INFO.lock() {
            *g = Some(info);
        }
        unsafe {
            let _ = PostMessageW(Some(HWND(h as *mut _)), WM_ABOUT_INFO, WPARAM(0), LPARAM(0));
        }
    });
    if r.is_err() {
        crate::log("об этом ПК: поток сведений не создан");
    }
}

/// Открыть окно «Об этом ПК» (уже открыто: вывести вперёд). Окно на мониторе под курсором, в центре.
pub fn open() {
    let r = std::panic::catch_unwind(open_inner);
    match r {
        Ok(Ok(())) => {}
        Ok(Err(e)) => crate::log(&format!("об этом ПК не открылось: {e}")),
        Err(_) => {
            crate::log("паника при открытии «Об этом ПК»");
            kill_now();
        }
    }
}

fn open_inner() -> Result<()> {
    let existing = STATE.with(|c| c.try_borrow().ok().map(|g| g.as_ref().map(|st| (st.hwnd, st.closing))));
    match existing {
        None => return Ok(()),
        Some(Some((h, false))) => {
            unsafe {
                let _ = ShowWindow(h, SW_SHOW);
                let _ = SetForegroundWindow(h);
            }
            return Ok(());
        }
        // закрывается: убираем сразу и открываем заново
        Some(Some((_, true))) => kill_now(),
        Some(None) => {}
    }
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None)?.into();
        if !register_class(hinst) {
            return Ok(());
        }
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let (mon, work, s) = monitor_info(hmon);
        let (w, h) = win_size(s);
        let x = work.left + (work.right - work.left - w) / 2;
        let y = (work.top + (work.bottom - work.top - h) / 2 - (40.0 * s) as i32).max(work.top - (MARGIN * s) as i32);
        let hwnd = CreateWindowExW(WS_EX_APPWINDOW | WS_EX_NOREDIRECTIONBITMAP, CLASS, w!("Об этом ПК"), WS_POPUP | WS_SYSMENU, x, y, w, h, None, None, Some(hinst), None)?;
        let pref = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &pref as *const _ as *const _, std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32);
        let appearance = GlassAppearance::load("about");
        let res = match Res::new(hwnd, s) {
            Ok(r) => r,
            Err(e) => {
                let _ = DestroyWindow(hwnd);
                return Err(e);
            }
        };
        let mut op = Spring::unit(0.0, 0.30, 0.85);
        op.set(1.0);
        let mut sc = Spring::unit(0.94, 0.32, 0.80);
        sc.set(1.0);
        // прошлые сведения показываем сразу (время работы и диск обновит фоновый поток)
        let cached = INFO.lock().ok().and_then(|g| g.clone());
        let mut st = St {
            hwnd,
            s,
            hmon,
            mon,
            res: Some(res),
            info: cached,
            op,
            sc,
            hl_close: Spring::unit(0.0, 0.18, 1.0),
            hl_btn: Spring::unit(0.0, 0.18, 1.0),
            hover: None,
            press: None,
            tracking: false,
            closing: false,
            need_frame: true,
            backdrop_fresh: false,
            backdrop_pending: appearance.live(),
            appearance,
            in_move: false,
            last_pos: (i32::MIN, i32::MIN),
            last_frame: Instant::now(),
        };
        // первый кадр до показа: окно появляется уже нарисованным (первый шаг пружин)
        st.op.step(1.0 / 60.0);
        st.sc.step(1.0 / 60.0);
        if !st.render(true) {
            drop(st);
            let _ = DestroyWindow(hwnd);
            return Ok(());
        }
        STATE.with(|c| {
            if let Ok(mut g) = c.try_borrow_mut() {
                *g = Some(st);
            }
        });
        spawn_gather(hwnd);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
    }
    Ok(())
}

#[allow(dead_code)]
pub fn is_open() -> bool {
    STATE.with(|c| c.try_borrow().map(|g| g.as_ref().map(|st| !st.closing).unwrap_or(false)).unwrap_or(true))
}

pub(crate) fn reload_appearance() {
    STATE.with(|cell| {
        let Ok(mut state) = cell.try_borrow_mut() else { return };
        let Some(st) = state.as_mut().filter(|st| !st.closing) else { return };
        let appearance = GlassAppearance::load("about");
        if appearance != st.appearance {
            if st.appearance.source_changed(appearance) {
                st.backdrop_pending = appearance.live();
                st.last_pos = (i32::MIN, i32::MIN);
                if let Some(res) = &mut st.res {
                    res.glass.ready = false;
                }
            }
            st.appearance = appearance;
            st.need_frame = true;
        } else if appearance.style == GlassStyle::Liquid {
            st.need_frame = true;
        }
    });
}

/// Для общего цикла: нужны ли кадры.
pub fn wants_frames() -> bool {
    STATE.with(|c| c.try_borrow().ok().and_then(|g| g.as_ref().map(|st| st.wants_frames())).unwrap_or(false))
}

/// Кадр из общего цикла (потом DwmFlush).
pub fn frame() {
    let r = std::panic::catch_unwind(|| {
        let mut post = Post::default();
        let hwnd = STATE.with(|c| {
            let mut g = c.try_borrow_mut().ok()?;
            let st = g.as_mut()?;
            if st.wants_frames() {
                st.frame(&mut post);
            }
            Some(st.hwnd)
        });
        if let Some(h) = hwnd {
            apply(h, post);
        }
    });
    if r.is_err() {
        crate::log("паника в кадре «Об этом ПК», закрываю");
        kill_now();
    }
}

/// Закрыть при выходе из AquaShell.
pub fn shutdown() {
    kill_now();
}

fn take_state() -> Option<St> {
    STATE.with(|c| c.try_borrow_mut().ok().and_then(|mut g| g.take()))
}

fn kill_now() {
    if let Some(st) = take_state() {
        let h = st.hwnd;
        drop(st);
        unsafe {
            let _ = KillTimer(Some(h), T_DRAG);
            let _ = DestroyWindow(h);
        }
    }
}

/// Запустить (или перезапустить для нового монитора) захват фона. Backdrop::start может ждать разрешения
/// и прокачивать сообщения, поэтому ресурсы на это время вынимаем из состояния.
fn start_backdrop(hwnd: HWND, restart: bool) {
    let taken = STATE.with(|c| {
        let mut g = c.try_borrow_mut().ok()?;
        let st = g.as_mut().filter(|st| st.hwnd == hwnd && st.appearance.live())?;
        let res = st.res.take()?;
        Some((res, st.hmon, st.mon, st.in_move))
    });
    let Some((mut res, hmon, mon, in_move)) = taken else { return };
    if restart {
        if let Some(capture) = res.glass.take_capture() {
            capture.stop();
        }
    }
    if res.glass.available() && !res.glass.capturing() {
        if let Err(e) = res.glass.start(&res.g, hmon, mon, hwnd, if in_move { DRAG_FPS } else { IDLE_FPS }) {
            crate::log(&format!("об этом ПК: захват фона недоступен: {e}"));
        }
    }
    let mut res = Some(res);
    STATE.with(|c| {
        if let Ok(mut g) = c.try_borrow_mut() {
            if let Some(st) = g.as_mut().filter(|st| st.hwnd == hwnd) {
                st.res = res.take();
                st.backdrop_fresh = true;
                st.need_frame = true;
            }
        }
    });
    drop(res);
}

fn apply(hwnd: HWND, post: Post) {
    unsafe {
        match post.capture {
            Some(true) => {
                let _ = SetCapture(hwnd);
            }
            Some(false) => {
                if GetCapture() == hwnd {
                    let _ = ReleaseCapture();
                }
            }
            None => {}
        }
        if post.open_more {
            crate::winlist::launch("ms-settings:about", "");
        }
        if post.stop_backdrop && !post.destroy {
            let capture = STATE.with(|cell| {
                let mut state = cell.try_borrow_mut().ok()?;
                let st = state.as_mut().filter(|st| st.hwnd == hwnd)?;
                st.res.as_mut()?.glass.take_capture()
            });
            if let Some(capture) = capture {
                capture.stop();
            }
        }
        if (post.start_backdrop || post.restart_backdrop) && !post.destroy {
            start_backdrop(hwnd, post.restart_backdrop);
        }
        if post.destroy {
            let st = STATE.with(|c| c.try_borrow_mut().ok().and_then(|mut g| if g.as_ref().map(|s| s.hwnd == hwnd).unwrap_or(false) { g.take() } else { None }));
            let _ = KillTimer(Some(hwnd), T_DRAG);
            if GetCapture() == hwnd {
                let _ = ReleaseCapture();
            }
            if let Some(mut s) = st {
                if let Some(capture) = s.res.as_mut().and_then(|r| r.glass.take_capture()) {
                    capture.stop();
                }
                drop(s);
            }
            let _ = DestroyWindow(hwnd);
        }
    }
}

fn handle(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    if msg == WM_DESTROY {
        let st = STATE.with(|c| c.try_borrow_mut().ok().and_then(|mut g| if g.as_ref().map(|s| s.hwnd == hwnd).unwrap_or(false) { g.take() } else { None }));
        drop(st);
        return None;
    }
    let mut post = Post::default();
    let res = STATE.with(|c| {
        let Ok(mut g) = c.try_borrow_mut() else {
            // повторный вход: свои сообщения не теряем
            if (0x8000..0xC000).contains(&msg) {
                unsafe {
                    let _ = PostMessageW(Some(hwnd), msg, wp, lp);
                }
                return Some(LRESULT(0));
            }
            return None;
        };
        match g.as_mut() {
            Some(st) if st.hwnd == hwnd => st.on_message(msg, wp, lp, &mut post),
            _ => None,
        }
    });
    apply(hwnd, post);
    res
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle(hwnd, msg, wp, lp)));
    match r {
        Ok(Some(res)) => res,
        Ok(None) => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
        Err(_) => {
            crate::log("паника в обработчике «Об этом ПК», закрываю");
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_ABOUT_KILL, WPARAM(0), LPARAM(0));
                DefWindowProcW(hwnd, msg, wp, lp)
            }
        }
    }
}

// ---------------------------------------------------------------- тесты

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::{GUID, HSTRING};
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::*;

    #[test]
    fn aboutpc_text_helpers() {
        assert_eq!(plural(1, "поток", "потока", "потоков"), "1 поток");
        assert_eq!(plural(4, "поток", "потока", "потоков"), "4 потока");
        assert_eq!(plural(12, "поток", "потока", "потоков"), "12 потоков");
        assert_eq!(plural(22, "поток", "потока", "потоков"), "22 потока");
        assert_eq!(gb(16 * 1024 * 1024 * 1024), "16 ГБ");
        assert_eq!(gb(1536 * 1024 * 1024), "1,5 ГБ");
        assert_eq!(gb(476 * 1024 * 1024 * 1024 + 123), "476 ГБ");
        assert_eq!(uptime_text(((3 * 24 + 4) * 60 + 12) * 60_000), "3 дн. 4 ч 12 мин");
        assert_eq!(uptime_text(65 * 60_000), "1 ч 5 мин");
    }

    /// Только чтение: реестр, DXGI, мониторы, диск.
    #[test]
    fn aboutpc_gather_reads() {
        let t = Instant::now();
        let i = gather();
        println!("{i:#?} за {} мс", t.elapsed().as_millis());
        assert!(!i.cpu.is_empty() && !i.cpu.starts_with('?'));
        assert!(i.os.starts_with("Windows"));
        assert!(i.displays.contains('\u{00D7}'));
        assert!(i.ram.contains("ГБ"));
    }

    fn read_back(g: &Gfx) -> Vec<u8> {
        unsafe {
            let mut td = D3D11_TEXTURE2D_DESC::default();
            g.backbuf.GetDesc(&mut td);
            let sd = D3D11_TEXTURE2D_DESC { Usage: D3D11_USAGE_STAGING, BindFlags: 0, CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32, MiscFlags: 0, ..td };
            let mut st = None;
            g.d3d.CreateTexture2D(&sd, None, Some(&mut st)).expect("staging");
            let st = st.expect("staging");
            g.ctx.CopyResource(&st, &g.backbuf);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            g.ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).expect("map");
            let row = (td.Width * 4) as usize;
            let mut out = vec![0u8; row * td.Height as usize];
            for y in 0..td.Height as usize {
                let src = std::slice::from_raw_parts((m.pData as *const u8).add(y * m.RowPitch as usize), row);
                out[y * row..(y + 1) * row].copy_from_slice(src);
            }
            g.ctx.Unmap(&st, 0);
            out
        }
    }

    /// PNG поверх серого фона (видно тень и углы).
    fn save_png(px: &[u8], w: u32, h: u32, path: &str) {
        let mut out = px.to_vec();
        for p in out.chunks_exact_mut(4) {
            let a = p[3] as f32 / 255.0;
            let bg = [0.42f32, 0.36, 0.32];
            for (i, c) in p.iter_mut().take(3).enumerate() {
                *c = ((*c as f32 / 255.0 + bg[i] * (1.0 - a)) * 255.0).round().clamp(0.0, 255.0) as u8;
            }
            p[3] = 255;
        }
        unsafe {
            let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).expect("wic");
            let stream = wic.CreateStream().expect("stream");
            stream.InitializeFromFilename(&HSTRING::from(path), GENERIC_WRITE.0).expect("файл");
            let enc = wic.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null()).expect("png");
            enc.Initialize(&stream, WICBitmapEncoderNoCache).expect("enc");
            let mut frame = None;
            let mut bag = None;
            enc.CreateNewFrame(&mut frame, &mut bag).expect("frame");
            let frame = frame.expect("frame");
            frame.Initialize(bag.as_ref()).expect("frame init");
            frame.SetSize(w, h).expect("size");
            let mut fmt: GUID = GUID_WICPixelFormat32bppBGRA;
            frame.SetPixelFormat(&mut fmt).expect("fmt");
            frame.WritePixels(h, w * 4, &out).expect("write");
            frame.Commit().expect("commit");
            enc.Commit().expect("commit");
        }
    }

    /// cargo test --release aboutpc_png -- --nocapture: окно не показывается, стекло над обоями.
    #[test]
    fn aboutpc_png() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let hinst: HINSTANCE = GetModuleHandleW(None).expect("module").into();
            assert!(register_class(hinst));
            let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let (mon, _, _) = monitor_info(hmon);
            let s = 1.5;
            let (w, h) = win_size(s);
            let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP, CLASS, w!("about preview"), WS_POPUP, mon.left + 200, mon.top + 60, w, h, None, None, Some(hinst), None).expect("окно");
            assert!(!IsWindowVisible(hwnd).as_bool());
            let mut res = Res::new(hwnd, s).expect("графика");
            res.glass.load_wallpaper(&res.g, mon, window_rect(hwnd));
            let mut st = St {
                hwnd,
                s,
                hmon,
                mon,
                res: Some(res),
                info: Some(gather()),
                op: Spring::unit(1.0, 0.3, 0.85),
                sc: Spring::unit(1.0, 0.3, 0.85),
                hl_close: Spring::unit(1.0, 0.18, 1.0),
                hl_btn: Spring::unit(0.0, 0.18, 1.0),
                hover: Some(Hit::Close),
                press: None,
                tracking: false,
                closing: false,
                need_frame: false,
                backdrop_fresh: false,
                backdrop_pending: false,
                appearance: GlassAppearance { style: GlassStyle::Liquid, windows_visible: true },
                in_move: false,
                last_pos: (0, 0),
                last_frame: Instant::now(),
            };
            assert!(st.render(false));
            let g = &st.res.as_ref().unwrap().g;
            let px = read_back(g);
            // в центре панели непрозрачно, в углу окна (за тенью) пусто
            let at = |x: u32, y: u32| px[((y * g.w + x) * 4 + 3) as usize];
            assert!(at(g.w / 2, g.h / 2) > 240);
            assert_eq!(at(1, 1), 0);
            // угол панели: точка чуть внутри квадратного угла, но снаружи скругления, почти прозрачна (только тень)
            let m = (MARGIN * s) as u32;
            assert!(at(m + 1, m + 1) < 120, "угол панели квадратный: {}", at(m + 1, m + 1));
            let dir = env!("CARGO_MANIFEST_DIR");
            save_png(&px, g.w, g.h, &format!("{dir}\\aboutpc.png"));
            st.hl_close.snap(0.0);
            st.hover = None;
            let _ = DestroyWindow(hwnd);
        }
    }
}
