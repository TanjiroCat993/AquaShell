//! Анимация сворачивания окна «джинн» в значок дока, как в macOS, и обратная при разворачивании из дока.
//!
//! Как устроено. Свёрнутое окно уже не нарисовать (PrintWindow даёт пустоту), но DWM помнит его последний
//! кадр: миниатюра DWM (DwmRegisterThumbnail) свёрнутого окна показывает именно его. Этот кадр забираем в
//! текстуру D3D (genie_capture.rs: миниатюра на своём невидимом окне, его захват Windows.Graphics.Capture,
//! кадр через 45..65 мс) и рисуем окно на мелкой сетке по кривой джинна. Системное сворачивание
//! видно по WinEvent, и на месте окна до первого готового кадра держится миниатюра.
//! Для команд AquaShell сначала показываем кадр поверх видимого окна, затем сворачиваем окно
//! средствами Windows и запускаем движение. DWMWA_CLOAK недоступен для окон других процессов.
//! Если захват не удался, запасной путь: тонкие полосы-миниатюры DWM (3 px, до 256 штук).
//! Окно-приёмник одно, заранее создано во весь виртуальный экран (без своей поверхности оно ничего не
//! весит): прозрачное, поверх всех, без активации и прозрачное для мыши; показываем его только на время
//! анимаций. Swapchain по размеру области анимации, только пока она идёт.
//!
//! Чтобы не играли две анимации, пока выбран джинн или масштаб, системная анимация сворачивания выключена
//! (SPI_SETANIMATION без записи в профиль). Прежнее значение лежит в настройке sys_min_animate_prev и
//! возвращается при выходе, при выборе «Системная» и при следующем запуске после падения.
//!
//! Откуда летит окно. Событие сворачивания приходит, когда окно уже свёрнуто, поэтому прямоугольник окна
//! помним заранее: по событиям смены активного окна, конца перетаскивания и сдвига окон активной программы
//! (хук EVENT_OBJECT_LOCATIONCHANGE только на её процесс). Если запомненное не сходится с размером кадра DWM,
//! берём WINDOWPLACEMENT (развёрнутое окно: рабочая область монитора).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::time::{Duration, Instant};

use windows::core::{w, BOOL};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, GetSystemMetricsForDpi, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::genie_capture::{Grab, Shot};
use crate::genie_draw::{build_mesh, rect_quads, Cmd, Pipe, Row, Surface, Vtx, MODE_SHADOW, MODE_SOLID, MODE_TEX};

const CLASS: windows::core::PCWSTR = w!("AquaShellGenie");
/// разбудить главный цикл (пришло сворачивание)
const WM_APP_GENIE: u32 = 0x8000 + 41;
/// одновременно анимаций (Win+M сворачивает всё: лишние окна просто исчезают)
const MAX_ANIMS: usize = 8;
/// Доли времени: изгиб краёв, низ окна дотягивается до значка, верх окна втягивается в значок.
const CURVE_END: f32 = 0.40;
const BOTTOM_END: f32 = 0.50;
const TOP_START: f32 = 0.12;
/// в самом конце окно дотаивает (остаток сжатой полоски не пропадает рывком)
const FADE_FROM: f32 = 0.92;
/// на сколько высот горла уходят в глубь значка низ окна (там строки сжаты и растаяли) и верх окна
const DEPTH: f32 = 4.0;
const TOP_DEPTH: f32 = 1.5;
/// сколько ждать кадр окна, потом запасной путь (полосы-миниатюры)
const WAIT_MAX: f32 = 0.25;
const MINIMIZE_WAIT: Duration = Duration::from_millis(400);
/// всего полос-миниатюр на все анимации запасного пути (256 полос: 5.6 мс на кадр)
const STRIP_BUDGET: usize = 320;
/// тень: растушёвка, сдвиг вниз, прозрачность у края окна
const SHADOW_F: f32 = 16.0;
const SHADOW_DY: f32 = 6.0;
const SHADOW_A: f32 = 0.28;
/// растушёвка краёв окна (сглаживание)
const EDGE_F: f32 = 1.0;
/// картинку, заготовленную на нажатии в доке (prefetch), держим не дольше этого
const PREFETCH_TTL: f32 = 1.5;
/// таймер уборки заготовок на окне-приёмнике
const T_PREFETCH: usize = 41;

// ---------------- геометрия (чистые функции, проверяются тестами) ----------------

/// Прямоугольник в экранных пикселях (дробный).
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Rf {
    pub l: f32,
    pub t: f32,
    pub r: f32,
    pub b: f32,
}

impl Rf {
    pub fn new(l: f32, t: f32, r: f32, b: f32) -> Rf {
        Rf { l, t, r, b }
    }
    pub fn from_rect(r: RECT) -> Rf {
        Rf { l: r.left as f32, t: r.top as f32, r: r.right as f32, b: r.bottom as f32 }
    }
    pub fn w(&self) -> f32 {
        self.r - self.l
    }
    pub fn h(&self) -> f32 {
        self.b - self.t
    }

    fn flip_y(self) -> Self {
        Self::new(self.l, -self.b, self.r, -self.t)
    }
}

fn smooth(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    x * x * (3.0 - 2.0 * x)
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Высота «горла» в значке, куда сжимаются втянутые строки (у спрятанного дока значок почти точка).
fn neck_h(icon: Rf) -> f32 {
    icon.h().max(6.0)
}

/// Верх горла: строки ниже него сжимаются в значок.
fn neck_top(icon: Rf) -> f32 {
    icon.b - neck_h(icon)
}

/// Сжатие в горло: ниже верха значка «виртуальная» y плавно сходится к низу горла
/// (экспонента: непрерывно, монотонно, не дальше низа). k 0..1 включает сжатие.
fn squeeze(icon: Rf, y: f32, k: f32) -> f32 {
    let (top, hn) = (neck_top(icon), neck_h(icon));
    if y <= top {
        return y;
    }
    let z = top + hn * (1.0 - (-(y - top) / hn).exp());
    lerp(y, z, k)
}

/// Кадр джинна по доле пути p (0 = окно, 1 = в значке): «виртуальные» верх и низ окна до сжатия,
/// изгиб краёв, включение сжатия и общая прозрачность.
/// Как в macOS: края сразу гнутся S-кривой к значку, одновременно низ окна тянется в значок (окно
/// вытягивается воронкой), затем верх окна едет вниз и всё окно втягивается в значок.
fn genie_state(win: Rf, icon: Rf, p: f32) -> (f32, f32, f32, f32, f32) {
    let p = p.clamp(0.0, 1.0);
    let (nt, hn) = (neck_top(icon), neck_h(icon));
    let deep = nt + DEPTH * hn;
    let bot = lerp(win.b, deep.max(win.b), smooth(p / BOTTOM_END));
    // верх втягивается с разгоном (как в macOS): наполовину плавный старт-стоп, наполовину x²
    let x = ((p - TOP_START) / (1.0 - TOP_START)).clamp(0.0, 1.0);
    let top = lerp(win.t, nt + TOP_DEPTH * hn, 0.5 * smooth(x) + 0.5 * x * x);
    let curve = smooth(p / CURVE_END);
    // окно, которое уже заходит за верх значка (спрятанный док), в первом кадре не сжимаем
    let k = smooth(p / 0.25);
    let alpha = 1.0 - smooth((p - FADE_FROM) / (1.0 - FADE_FROM));
    (top, bot.max(top), curve, k, alpha)
}

/// Края на высоте y: S-кривая от краёв окна (вверху) к краям значка (на уровне верха горла), curve 0..1.
fn genie_x(win: Rf, icon: Rf, curve: f32, y: f32) -> (f32, f32) {
    let span = (neck_top(icon) - win.t).max(1.0);
    let u = ((y - win.t) / span).clamp(0.0, 1.0);
    let s = (1.0 - (std::f32::consts::PI * u).cos()) / 2.0 * curve;
    (lerp(win.l, icon.l, s), lerp(win.r, icon.r, s))
}

/// Число строк сетки по высоте окна (строка 5 px, кривая краёв гладкая).
pub fn row_count(win_h: f32) -> usize {
    ((win_h / 3.0).ceil().max(0.0) as usize).clamp(96, 768)
}

/// Число полос-миниатюр запасного пути по высоте окна (полоса около 3 px).
pub fn strip_count(win_h: f32) -> usize {
    ((win_h / 3.0).round().max(0.0) as usize).clamp(64, 256)
}

/// Строки сетки джинна для доли пути p: экранная высота, края по кривой, v (доля высоты окна), прозрачность
/// (строки в глубине значка тают). Те же правила, что у полос genie_frame, но на линиях, а не на серединах.
pub fn genie_rows(win: Rf, icon: Rf, p: f32, n: usize) -> Vec<Row> {
    let n = n.max(1);
    let (top, bot, curve, k, alpha) = genie_state(win, icon, p);
    let (nt, hn) = (neck_top(icon), neck_h(icon));
    (0..=n)
        .map(|i| {
            let v = i as f32 / n as f32;
            let yv = lerp(top, bot, v);
            let y = squeeze(icon, yv, k);
            let (l, r) = genie_x(win, icon, curve, y);
            let depth = (yv - nt).max(0.0) * k;
            let a = alpha * (1.0 - smooth(depth / ((DEPTH - 0.5) * hn)));
            Row { y, l, r, v, a }
        })
        .collect()
}

/// Строки варианта «Масштаб»: одна полоса во всё окно.
pub fn scale_rows(win: Rf, icon: Rf, p: f32) -> Vec<Row> {
    let (r, a) = scale_frame(win, icon, p);
    vec![Row { y: r.t, l: r.l, r: r.r, v: 0.0, a }, Row { y: r.b, l: r.l, r: r.r, v: 1.0, a }]
}

/// Где может оказаться кадр анимации (окно, значок, глубина горла, тень): для размера поверхности.
pub fn anim_bounds(win: Rf, icon: Rf) -> Rf {
    let deep = neck_top(icon) + DEPTH * neck_h(icon);
    let m = SHADOW_F + SHADOW_DY + 2.0;
    Rf::new(win.l.min(icon.l) - m, win.t.min(icon.t) - m, win.r.max(icon.r) + m, win.b.max(icon.b).max(deep) + m)
}

/// Полоса k из n источника src (целые края, соседние полосы стыкуются без зазоров).
pub fn band_src(src: RECT, k: usize, n: usize) -> RECT {
    let h = (src.bottom - src.top).max(0) as i64;
    let y = |i: usize| src.top + ((i as i64 * h) / n.max(1) as i64) as i32;
    RECT { left: src.left, top: y(k), right: src.right, bottom: y(k + 1) }
}

/// Кадр джинна: прямоугольник каждой полосы на экране и её прозрачность (строки в глубине значка тают).
/// splits: n+1 границ полос в долях высоты окна (0..1, по возрастанию).
pub fn genie_frame(win: Rf, icon: Rf, p: f32, splits: &[f32]) -> Vec<(Rf, f32)> {
    let (top, bot, curve, k, alpha) = genie_state(win, icon, p);
    let (nt, hn) = (neck_top(icon), neck_h(icon));
    let yv: Vec<f32> = splits.iter().map(|&v| lerp(top, bot, v)).collect();
    let ys: Vec<f32> = yv.iter().map(|&y| squeeze(icon, y, k)).collect();
    let mut out = Vec::with_capacity(splits.len().saturating_sub(1));
    for i in 0..splits.len().saturating_sub(1) {
        let (t, b) = (ys[i], ys[i + 1]);
        let (l, r) = genie_x(win, icon, curve, (t + b) / 2.0);
        let depth = ((yv[i] + yv[i + 1]) / 2.0 - nt).max(0.0) * k;
        let a = alpha * (1.0 - smooth(depth / ((DEPTH - 0.5) * hn)));
        out.push((Rf { l, t, r, b }, a));
    }
    out
}

/// Границы полос в долях высоты по целым полосам источника.
pub fn splits_for(src: RECT, n: usize) -> Vec<f32> {
    let h = (src.bottom - src.top).max(1) as f32;
    let mut v: Vec<f32> = (0..n).map(|k| (band_src(src, k, n).top - src.top) as f32 / h).collect();
    v.push(1.0);
    v
}

/// Вариант «Масштаб»: окно с сохранением пропорций уменьшается в значок.
pub fn scale_frame(win: Rf, icon: Rf, p: f32) -> (Rf, f32) {
    let p = p.clamp(0.0, 1.0);
    let e = smooth(p);
    let k = (icon.w() / win.w().max(1.0)).min(icon.h().max(1.0) / win.h().max(1.0));
    let (cw, ch) = (win.w() * k, win.h() * k);
    let (cx, cy) = ((icon.l + icon.r) / 2.0, (icon.t + icon.b) / 2.0);
    let end = Rf::new(cx - cw / 2.0, cy - ch / 2.0, cx + cw / 2.0, cy + ch / 2.0);
    let r = Rf::new(lerp(win.l, end.l, e), lerp(win.t, end.t, e), lerp(win.r, end.r, e), lerp(win.b, end.b, e));
    (r, 1.0 - smooth((p - 0.7) / 0.3))
}

/// Округлить полосы: верх полосы k+1 ровно низ полосы k (общая граница считается один раз).
pub fn round_bands(bands: &[Rf]) -> Vec<RECT> {
    bands
        .iter()
        .map(|b| RECT { left: b.l.round() as i32, top: b.t.round() as i32, right: b.r.round() as i32, bottom: b.b.round() as i32 })
        .collect()
}

// ---------------- состояние ----------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Genie,
    Scale,
    System,
}

fn mode_from(s: Option<&str>) -> Mode {
    match s.map(|v| v.trim()) {
        Some("scale") => Mode::Scale,
        Some("system") => Mode::System,
        _ => Mode::Genie,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    Running,
    /// разворачивание доиграло, окно развёрнуто: держим последний кадр, пока окно не появится
    Activated(Instant, u32),
    Minimizing(Instant),
    Done,
}

/// Откуда картинка окна.
enum Src {
    /// ждём кадр окна (genie_capture); на сворачивании пока стоит миниатюра-заглушка на месте окна
    Wait(Grab),
    /// кадр есть: сетка D3D
    Tex(Shot),
    /// запасной путь: полосы-миниатюры DWM
    Strips,
}

struct Anim {
    hwnd: isize,
    pid: u32,
    mode: Mode,
    /// видимая часть окна на экране и она же в координатах кадра DWM
    win: Rf,
    src: RECT,
    /// размер кадра DWM (часть src берём из него в долях)
    sz: SIZE,
    icon: Rf,
    from_top: bool,
    visible_restore: bool,
    /// доля пути (0 окно, 1 значок): откуда и куда
    from: f32,
    to: f32,
    t0: Instant,
    dur: f32,
    /// миниатюры DWM: заглушка (одна) пока ждём кадр, или полосы запасного пути
    thumbs: Vec<isize>,
    splits: Vec<f32>,
    last: Vec<Option<(RECT, u8, bool)>>,
    phase: Phase,
    /// тёмная тема окна: цвет подложки
    dark: bool,
    /// скругление углов окна в пикселях кадра DWM (развёрнутое окно: 0)
    radius: f32,
    source: Src,
    /// Первый кадр сетки уже отправлен в композитор.
    mesh_presented: bool,
    /// Геометрия видимого окна до передачи кадра. Пока она есть, движение ещё не началось.
    live: Option<Seen>,
}

impl Anim {
    fn live_frame(&mut self, shot: &Shot) -> bool {
        let Some(seen) = self.live else { return true };
        let matches = |r: RECT| (r.right - r.left).abs_diff(shot.w as i32) <= 2 && (r.bottom - r.top).abs_diff(shot.h as i32) <= 2;
        let sz = SIZE { cx: shot.w as i32, cy: shot.h as i32 };
        self.src = if matches(seen.frame) {
            RECT { left: 0, top: 0, right: sz.cx, bottom: sz.cy }
        } else if matches(seen.full) {
            src_part(seen.full, seen.frame, sz, 1.0)
        } else {
            return false;
        };
        self.sz = sz;
        true
    }

    fn progress(&self, now: Instant) -> (f32, bool) {
        if matches!(self.source, Src::Wait(_))
            || self.live.is_some()
            || (matches!(self.source, Src::Tex(_)) && !self.mesh_presented)
        {
            return (self.from, false);
        }
        let k = if self.dur <= 0.0 { 1.0 } else { (now.duration_since(self.t0).as_secs_f32() / self.dur).clamp(0.0, 1.0) };
        (lerp(self.from, self.to, k), k >= 1.0)
    }

    fn release(&mut self) {
        for t in self.thumbs.drain(..) {
            unsafe {
                let _ = DwmUnregisterThumbnail(t);
            }
        }
        self.last.clear();
    }

    fn restoring(&self) -> bool {
        self.to < self.from
    }

    /// Накладить на кадр окна светофоры (текущий кадр накладки trafficlights): без этого в анимации
    /// видны родные кнопки. Работает при масштабе кадра 1 (окна без поддержки DPI не трогаем).
    fn blend_overlay(&self, shot: &Shot) {
        let Some((rect, ow, oh, px)) = crate::trafficlights::overlay_image(self.hwnd) else { return };
        let sw = (self.src.right - self.src.left).max(1) as f32;
        if (self.win.w() / sw - 1.0).abs() > 0.02 || px.len() < (ow * oh * 4) as usize {
            return;
        }
        // накладка должна лежать у правого верхнего угла окна, иначе запомненное место устарело
        if (rect.top as f32 - self.win.t).abs() > 120.0 || (rect.right as f32 - self.win.r).abs() > 120.0 {
            return;
        }
        let sx = self.src.left + (rect.left as f32 - self.win.l).round() as i32;
        let sy = self.src.top + (rect.top as f32 - self.win.t).round() as i32;
        let (x0, y0) = (sx.max(0), sy.max(0));
        let (x1, y1) = ((sx + ow).min(shot.w as i32), (sy + oh).min(shot.h as i32));
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        if let Err(e) = blend_into_shot(shot, x0, y0, x1 - x0, y1 - y0, &px, ow, x0 - sx, y0 - sy) {
            crate::log(&format!("джинн: светофоры на кадр окна не наложены: {e}"));
        }
    }
}

fn is_cloaked(hwnd: HWND) -> bool {
    let mut flags = 0u32;
    unsafe {
        let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut flags as *mut u32 as *mut c_void, 4);
    }
    flags != 0
}

impl Drop for Anim {
    fn drop(&mut self) {
        self.release();
        // накладка светофоров вернётся: окно уже показано или анимации конец
        crate::trafficlights::suspend(self.hwnd, false);
    }
}

/// Источник мерцания в анимации: родные кнопки окна на кадре. Светофоры лежат отдельным окном и в кадр не
/// попадают, поэтому кадр окна показывал бы виндовые кнопки. Кладём картинку накладки в кадр на место.
fn blend_into_shot(shot: &Shot, x0: i32, y0: i32, w: i32, h: i32, px: &[u8], ow: i32, ox: i32, oy: i32) -> windows::core::Result<()> {
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    let (d, c) = crate::gfx::shared_device()?;
    unsafe {
        let res: ID3D11Resource = shot.srv.GetResource()?;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w as u32,
            Height: h as u32,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: (D3D11_CPU_ACCESS_READ.0 | D3D11_CPU_ACCESS_WRITE.0) as u32,
            MiscFlags: 0,
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        d.CreateTexture2D(&desc, None, Some(&mut staging))?;
        let staging = staging.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
        let b = D3D11_BOX { left: x0 as u32, top: y0 as u32, front: 0, right: (x0 + w) as u32, bottom: (y0 + h) as u32, back: 1 };
        c.CopySubresourceRegion(&staging, 0, 0, 0, 0, &res, 0, Some(&b));
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        c.Map(&staging, 0, D3D11_MAP_READ_WRITE, 0, Some(&mut m))?;
        for row in 0..h {
            let dst = std::slice::from_raw_parts_mut((m.pData as *mut u8).add(row as usize * m.RowPitch as usize), w as usize * 4);
            let from = (((oy + row) * ow + ox) * 4) as usize;
            for col in 0..w as usize {
                let s = &px[from + col * 4..from + col * 4 + 4];
                let inv = 255 - s[3] as u32;
                for ch in 0..4 {
                    let v = s[ch] as u32 + (dst[col * 4 + ch] as u32 * inv + 127) / 255;
                    dst[col * 4 + ch] = v.min(255) as u8;
                }
            }
        }
        c.Unmap(&staging, 0);
        c.CopySubresourceRegion(&res, 0, x0 as u32, y0 as u32, 0, &staging, 0, None);
        c.GenerateMips(&shot.srv);
    }
    Ok(())
}

/// Подложка: у окон с фоном «Слюда» (Проводник, Параметры) кадр DWM без фона, и без подложки от окна
/// летели бы только текст и значки. Шейдер кладёт картинку на тёмный или светлый цвет по теме окна,
/// в запасном пути под полосами-миниатюрами рисуются такие же прямоугольники.
fn window_dark(h: isize) -> bool {
    let mut v: BOOL = BOOL(0);
    let ok = unsafe { DwmGetWindowAttribute(hwnd_of(h), DWMWA_USE_IMMERSIVE_DARK_MODE, &mut v as *mut BOOL as *mut c_void, 4).is_ok() };
    // без ответа: тёмная (как почти вся оболочка)
    !ok || v.as_bool()
}

/// Скругление углов окна (Windows 11: 8 px при 96 DPI; развёрнутое и «не скруглять»: 0), в пикселях DWM.
fn window_radius(h: isize, k: f32) -> f32 {
    let hw = hwnd_of(h);
    unsafe {
        let mut wp = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        let maxed = if IsIconic(hw).as_bool() { GetWindowPlacement(hw, &mut wp).is_ok() && wp.flags.0 & WPF_RESTORETOMAXIMIZED.0 != 0 } else { IsZoomed(hw).as_bool() };
        if maxed {
            return 0.0;
        }
        let mut pref: i32 = 0;
        let _ = DwmGetWindowAttribute(hw, DWMWA_WINDOW_CORNER_PREFERENCE, &mut pref as *mut i32 as *mut c_void, 4);
        if pref == DWMWCP_DONOTROUND.0 {
            return 0.0;
        }
        let r = if pref == DWMWCP_ROUNDSMALL.0 { 4.0 } else { 8.0 };
        r * GetDpiForWindow(hw).max(96) as f32 / 96.0 / k.max(0.1)
    }
}

/// Рисование: конвейер D3D и поверхность DirectComposition окна-приёмника (создаются заранее, без памяти).
struct Draw {
    pipe: Option<Pipe>,
    surf: Option<Surface>,
    /// ошибку рисования уже записали в лог (без строки на каждый кадр)
    warned: bool,
}

impl Draw {
    /// Конвейер и поверхность на текущем общем устройстве (потерянное устройство создаём заново).
    fn ready(&mut self, overlay: HWND) -> bool {
        if let Some(p) = &self.pipe {
            if unsafe { p.d3d.GetDeviceRemovedReason() }.is_err() {
                self.pipe = None;
                self.surf = None;
            }
        }
        if self.pipe.is_none() || self.surf.is_none() {
            let r = (|| -> windows::core::Result<()> {
                let (d, c) = crate::gfx::shared_device()?;
                if self.surf.is_none() {
                    self.surf = Some(Surface::new(overlay, &d)?);
                }
                self.pipe = Some(Pipe::new(d, c)?);
                Ok(())
            })();
            if let Err(e) = r {
                self.warn(&format!("джинн: рисование не готово: {e}"));
                return false;
            }
        }
        true
    }

    /// Строка в лог один раз до следующего покоя.
    fn warn(&mut self, m: &str) {
        if !self.warned {
            self.warned = true;
            crate::log(m);
        }
    }

    /// Покой: swapchain и буфер вершин отпустить.
    fn idle(&mut self) {
        self.warned = false;
        if let Some(s) = self.surf.as_mut() {
            s.release();
        }
        if let Some(p) = self.pipe.as_mut() {
            p.release();
        }
    }
}

struct St {
    overlay: HWND,
    draw: Draw,
    /// окно-приёмник: x, y, w, h (виртуальный экран на момент показа)
    place: (i32, i32, i32, i32),
    shown: bool,
    mode: Mode,
    dur: f32,
    hooks: Vec<HWINEVENTHOOK>,
    anims: Vec<Anim>,
}

/// Запомненное окно: полный прямоугольник (GetWindowRect) и видимая рамка (DWM).
#[derive(Clone, Copy, Debug, PartialEq)]
struct Seen {
    full: RECT,
    frame: RECT,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Minimize {
    Request,
    WinEvent(Instant),
}

thread_local! {
    static STATE: RefCell<Option<St>> = const { RefCell::new(None) };
    static PENDING: RefCell<Vec<(isize, Minimize)>> = const { RefCell::new(Vec::new()) };
    /// Событие от собственного ShowWindowAsync не запускает вторую анимацию.
    static OWN_MINIMIZE: RefCell<HashMap<isize, Instant>> = RefCell::new(HashMap::new());
    /// последние прямоугольники окон, пока они не свёрнуты
    static SEEN: RefCell<HashMap<isize, Seen>> = RefCell::new(HashMap::new());
    /// хук сдвига окон активной программы: (хук, pid)
    static LOC_HOOK: Cell<(isize, u32)> = const { Cell::new((0, 0)) };
    static OVERLAY: Cell<isize> = const { Cell::new(0) };
    /// копия sys_min_animate_prev в памяти
    static PREV_MEM: Cell<Option<i32>> = const { Cell::new(None) };
    /// пришёл WM_SETTINGCHANGE про SPI_SETANIMATION: разобрать в frame()
    static SPI_DIRTY: Cell<bool> = const { Cell::new(false) };
    /// заготовки картинок свёрнутых окон (нажатие на значок в доке): окно, захват или кадр, когда начали
    static PREFETCH: RefCell<Vec<(isize, Pre, Instant)>> = const { RefCell::new(Vec::new()) };
    /// сработал таймер уборки заготовок
    static PRE_EXPIRE: Cell<bool> = const { Cell::new(false) };
}

/// Заготовка картинки окна до клика.
enum Pre {
    Grab(Grab),
    Shot(Shot),
}

fn hwnd_of(h: isize) -> HWND {
    HWND(h as *mut c_void)
}

fn needs_restore(h: isize) -> bool {
    let h = hwnd_of(h);
    unsafe { IsIconic(h).as_bool() || !IsWindowVisible(h).as_bool() }
}

fn read_mode() -> Mode {
    mode_from(crate::setting("dock_min_anim").as_deref())
}

fn read_dur() -> f32 {
    crate::setting("dock_min_anim_ms").and_then(|v| v.trim().parse::<f32>().ok()).filter(|v| v.is_finite()).unwrap_or(500.0).clamp(150.0, 1500.0) / 1000.0
}

// ---------------- системная анимация сворачивания ----------------

fn sys_min_animate() -> Option<i32> {
    let mut ai = ANIMATIONINFO { cbSize: std::mem::size_of::<ANIMATIONINFO>() as u32, iMinAnimate: 0 };
    unsafe { SystemParametersInfoW(SPI_GETANIMATION, ai.cbSize, Some(&mut ai as *mut _ as *mut c_void), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)).ok()? };
    Some(ai.iMinAnimate)
}

/// Без записи в профиль (fWinIni = 0): после перезагрузки Windows и так вернёт своё.
fn set_sys_min_animate(v: i32) {
    let mut ai = ANIMATIONINFO { cbSize: std::mem::size_of::<ANIMATIONINFO>() as u32, iMinAnimate: v };
    unsafe {
        if SystemParametersInfoW(SPI_SETANIMATION, ai.cbSize, Some(&mut ai as *mut _ as *mut c_void), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)).is_err() {
            crate::log("джинн: SPI_SETANIMATION не удался");
        }
    }
}

/// Прежнее значение: в файле настроек (переживает падение) и копия в памяти (если файл не записался).
fn saved_prev() -> Option<i32> {
    crate::setting("sys_min_animate_prev").and_then(|v| v.trim().parse::<i32>().ok()).or_else(|| PREV_MEM.with(|c| c.get()))
}

fn save_prev(v: i32) {
    PREV_MEM.with(|c| c.set(Some(v)));
    crate::set_setting("sys_min_animate_prev", &v.to_string());
}

/// Наша анимация включена: системную выключить, прежнее значение запомнить.
/// Сами мы ставим только 0, поэтому ненулевое текущее значение всегда пользовательское и заменяет
/// запомненное (оно могло устареть: падение, потом перезаход в Windows). Текущий 0 при уже запомненном
/// значении это наш остаток после падения: запомненное не трогаем.
fn sys_anim_take() {
    let cur = sys_min_animate();
    if let Some(v) = prev_to_save(cur, saved_prev()) {
        save_prev(v);
    }
    if cur != Some(0) {
        set_sys_min_animate(0);
    }
}

/// Что записать в прежнее значение при выключении системной анимации (None: оставить как есть).
fn prev_to_save(cur: Option<i32>, saved: Option<i32>) -> Option<i32> {
    match cur {
        Some(c) if c != 0 => Some(c),
        Some(c) if saved.is_none() => Some(c),
        _ => None,
    }
}

/// Вернуть системную анимацию, как было до нас. Ничего не забирали: ничего не делаем.
fn sys_anim_give_back() {
    if let Some(p) = saved_prev() {
        if sys_min_animate() != Some(p) {
            set_sys_min_animate(p);
        }
        PREV_MEM.with(|c| c.set(None));
        crate::set_setting("sys_min_animate_prev", "");
    }
}

/// Пользователь поменял галочку Windows, пока мы держим анимацию (пришёл WM_SETTINGCHANGE): его новое
/// значение становится прежним (вернём при выходе), системную снова выключаем.
fn sys_anim_user_changed() {
    if let Some(c) = sys_min_animate() {
        save_prev(c);
        if c != 0 {
            set_sys_min_animate(0);
        }
    }
}

// ---------------- хуки ----------------

fn wake() {
    let o = OVERLAY.with(|c| c.get());
    if o != 0 {
        unsafe {
            let _ = PostMessageW(Some(hwnd_of(o)), WM_APP_GENIE, WPARAM(0), LPARAM(0));
        }
    }
}

fn visible_geometry(h: isize) -> Option<Seen> {
    let hw = hwnd_of(h);
    unsafe {
        if IsIconic(hw).as_bool() || !IsWindowVisible(hw).as_bool() {
            return None;
        }
        let mut full = RECT::default();
        if GetWindowRect(hw, &mut full).is_err() || full.right - full.left < 32 || full.bottom - full.top < 32 {
            return None;
        }
        let mut frame = full;
        if DwmGetWindowAttribute(hw, DWMWA_EXTENDED_FRAME_BOUNDS, &mut frame as *mut RECT as *mut c_void, std::mem::size_of::<RECT>() as u32).is_err() {
            frame = full;
        }
        (frame.right > frame.left && frame.bottom > frame.top).then_some(Seen { full, frame })
    }
}

/// Запомнить прямоугольник окна (не свёрнутого и видимого).
fn remember(h: isize) {
    let Some(seen) = visible_geometry(h) else { return };
    SEEN.with(|s| {
        let Ok(mut s) = s.try_borrow_mut() else { return };
        if s.len() > 160 {
            s.retain(|k, _| unsafe { IsWindow(Some(hwnd_of(*k))).as_bool() });
        }
        s.insert(h, seen);
    });
}

thread_local! {
    /// Последнее активное окно (для журнала потери фокуса играми).
    static LAST_FG: Cell<isize> = const { Cell::new(0) };
}

fn enqueue_minimize(h: isize, reason: Minimize) {
    PENDING.with(|p| {
        let mut p = p.borrow_mut();
        if let Some(entry) = p.iter_mut().find(|(hwnd, _)| *hwnd == h) {
            if reason == Minimize::Request {
                entry.1 = reason;
            }
        } else {
            p.push((h, reason));
        }
    });
    wake();
}

fn pid_of(h: isize) -> u32 {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd_of(h), Some(&mut pid));
    }
    pid
}

/// Хук сдвига окон только на процесс активного окна (весь поток событий сдвига был бы слишком частым).
fn follow_process(pid: u32) {
    let (old, old_pid) = LOC_HOOK.with(|c| c.get());
    if old_pid == pid && old != 0 {
        return;
    }
    unsafe {
        if old != 0 {
            let _ = UnhookWinEvent(HWINEVENTHOOK(old as *mut c_void));
        }
        let mut hk = 0isize;
        if pid != 0 && pid != GetCurrentProcessId() {
            let h = SetWinEventHook(EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE, None, Some(on_event), pid, 0, WINEVENT_OUTOFCONTEXT);
            hk = h.0 as isize;
        }
        LOC_HOOK.with(|c| c.set((hk, if hk != 0 { pid } else { 0 })));
    }
}

fn unfollow() {
    let (old, _) = LOC_HOOK.with(|c| c.replace((0, 0)));
    if old != 0 {
        unsafe {
            let _ = UnhookWinEvent(HWINEVENTHOOK(old as *mut c_void));
        }
    }
}

fn handle_event(event: u32, h: isize, id_object: i32, id_child: i32) {
    if id_object != OBJID_WINDOW.0 || id_child != CHILDID_SELF as i32 || h == 0 {
        return;
    }
    let hw = hwnd_of(h);
    unsafe {
        if GetAncestor(hw, GA_ROOT) != hw {
            return;
        }
    }
    match event {
        EVENT_SYSTEM_MINIMIZESTART => {
            // служебные окна (не в Alt+Tab и не в доке) не трогаем
            let ex = unsafe { GetWindowLongW(hw, GWL_EXSTYLE) as u32 };
            if ex & WS_EX_TOOLWINDOW.0 != 0 && ex & WS_EX_APPWINDOW.0 == 0 {
                return;
            }
            // Игра свернулась сама (обычно потеряла фокус в полном экране): джинн не рисуем. Снимок D3D-окна
            // выходит пиксельным, а окно анимации поверх экрана мешает игре вернуться в полный экран.
            if crate::winlist::is_game_window(hw) {
                crate::log(&format!("джинн: игра {} свернулась сама, анимацию не рисую; фокус у {}",
                    crate::winlist::describe(hw), crate::winlist::describe(unsafe { GetForegroundWindow() })));
                return;
            }
            // Пока на экране игра на весь монитор, чужие сворачивания (например лаунчер HoYoPlay после «Играть»)
            // тоже без анимации: окно анимации поверх игры выбивает её из полного экрана.
            if crate::winlist::fullscreen_game_visible() {
                crate::log(&format!("джинн: на экране игра, сворачивание {} без анимации", crate::winlist::describe(hw)));
                return;
            }
            if !OWN_MINIMIZE.with(|m| m.borrow_mut().remove(&h).is_some_and(|t| t.elapsed() < MINIMIZE_WAIT)) {
                enqueue_minimize(h, Minimize::WinEvent(Instant::now()));
            }
        }
        EVENT_SYSTEM_FOREGROUND => {
            // Для разбора случаев «игра сама свернулась»: кто забрал фокус у игры.
            let prev = LAST_FG.with(|c| c.replace(h));
            if prev != 0 && prev != h && crate::winlist::is_game_window(hwnd_of(prev)) {
                crate::log(&format!("фокус: игра {} отдала фокус окну {}",
                    crate::winlist::describe(hwnd_of(prev)), crate::winlist::describe(hw)));
            }
            remember(h);
            follow_process(pid_of(h));
        }
        EVENT_SYSTEM_MOVESIZEEND | EVENT_OBJECT_LOCATIONCHANGE => remember(h),
        _ => {}
    }
}

unsafe extern "system" fn on_event(_hook: HWINEVENTHOOK, event: u32, h: HWND, id_object: i32, id_child: i32, _thread: u32, _time: u32) {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle_event(event, h.0 as isize, id_object, id_child)));
    if r.is_err() {
        crate::log("джинн: паника в обработчике событий");
    }
}

fn install_hooks() -> Vec<HWINEVENTHOOK> {
    let ranges = [
        (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
        (EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZEEND),
        (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZESTART),
    ];
    let mut v = Vec::new();
    for (a, b) in ranges {
        let h = unsafe { SetWinEventHook(a, b, None, Some(on_event), 0, 0, WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS) };
        if h.0.is_null() {
            crate::log(&format!("джинн: хук событий {a:#x} не поставился"));
        } else {
            v.push(h);
        }
    }
    // текущее активное окно запоминаем сразу (событие смены фокуса для него уже было)
    let fg = unsafe { GetForegroundWindow() };
    if !fg.0.is_null() {
        let root = unsafe { GetAncestor(fg, GA_ROOT) };
        remember(root.0 as isize);
        follow_process(pid_of(root.0 as isize));
    }
    v
}

fn remove_hooks(v: &mut Vec<HWINEVENTHOOK>) {
    for h in v.drain(..) {
        unsafe {
            let _ = UnhookWinEvent(h);
        }
    }
    unfollow();
}

// ---------------- окно-приёмник ----------------

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match msg {
        // окно и так прозрачно для мыши (WS_EX_TRANSPARENT), это запас для своего потока
        WM_NCHITTEST => Some(LRESULT(HTTRANSPARENT as isize)),
        WM_MOUSEACTIVATE => Some(LRESULT(MA_NOACTIVATE as isize)),
        // пробуждение главного цикла: работа в frame()
        WM_APP_GENIE => Some(LRESULT(0)),
        WM_TIMER if wp.0 == T_PREFETCH => {
            unsafe {
                let _ = KillTimer(Some(hwnd), T_PREFETCH);
            }
            PRE_EXPIRE.with(|c| c.set(true));
            Some(LRESULT(0))
        }
        // чужая смена SPI_SETANIMATION (наша без SPIF_SENDCHANGE сюда не приходит); без заимствований
        WM_SETTINGCHANGE if wp.0 == SPI_SETANIMATION.0 as usize => {
            SPI_DIRTY.with(|c| c.set(true));
            None
        }
        _ => None,
    }));
    match r {
        Ok(Some(res)) => res,
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

fn virtual_screen() -> (i32, i32, i32, i32) {
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1),
            GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1),
        )
    }
}

/// Стили окна-приёмника. Миниатюры DWM прикрепляются к визуалу окна в DWM, как и визуалы DirectComposition,
/// поэтому им не нужна поверхность перенаправления (NOREDIRECTIONBITMAP: окно во весь виртуальный экран
/// ничего не весит, вне миниатюр прозрачно; так же сделаны превью, preview.rs). Слоистость нужна только
/// ради WS_EX_TRANSPARENT: мышь проходит насквозь в чужие окна лишь у слоистого окна (HTTRANSPARENT
/// работает только для окон своего потока). Слоистость задаём SetLayeredWindowAttributes(LWA_ALPHA, 255),
/// а не UpdateLayeredWindow: при LWA_ALPHA DWM рисует окно своим визуалом вместе с миниатюрами (только
/// умножает на общую прозрачность), а у окна с UpdateLayeredWindow вместо визуала одна картинка.
/// Связка LAYERED + NOREDIRECTIONBITMAP + DirectComposition проверена тестом в island.rs.
fn overlay_style(layered: bool) -> WINDOW_EX_STYLE {
    let base = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP;
    if layered {
        base | WS_EX_LAYERED | WS_EX_TRANSPARENT
    } else {
        base
    }
}

/// Проба: принимает ли окно миниатюры DWM (источник: окно рабочего стола Проводника). None: пробовать не на чем.
fn thumbs_ok(overlay: HWND) -> Option<bool> {
    unsafe {
        let src = GetShellWindow();
        if src.0.is_null() {
            return None;
        }
        match DwmRegisterThumbnail(overlay, src) {
            Ok(t) => {
                let _ = DwmUnregisterThumbnail(t);
                Some(true)
            }
            Err(_) => Some(false),
        }
    }
}

/// Окно-приёмник. Если слоистое окно не принимает миниатюры, а обычное принимает, берём обычное
/// (тогда мышь на время анимации не проходит насквозь, но джинн виден).
fn create_overlay(hinst: HINSTANCE) -> Option<HWND> {
    let ov = create_overlay_with(hinst, true)?;
    if thumbs_ok(ov) != Some(false) {
        return Some(ov);
    }
    let Some(alt) = create_overlay_with(hinst, false) else { return Some(ov) };
    unsafe {
        if thumbs_ok(alt) == Some(true) {
            crate::log("джинн: слоистое окно не принимает миниатюры DWM, окно-приёмник без WS_EX_LAYERED");
            let _ = DestroyWindow(ov);
            Some(alt)
        } else {
            let _ = DestroyWindow(alt);
            Some(ov)
        }
    }
}

fn create_overlay_with(hinst: HINSTANCE, layered: bool) -> Option<HWND> {
    unsafe {
        let wc = WNDCLASSEXW { cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32, lpfnWndProc: Some(wndproc), hInstance: hinst, lpszClassName: CLASS, ..Default::default() };
        if RegisterClassExW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            crate::log("джинн: RegisterClassExW не удался");
            return None;
        }
        let (x, y, cw, ch) = virtual_screen();
        let hwnd = CreateWindowExW(
            overlay_style(layered),
            CLASS,
            w!("AquaShell Genie"),
            WS_POPUP,
            x,
            y,
            cw,
            ch,
            None,
            None,
            Some(hinst),
            None,
        )
        .ok()?;
        if layered {
            // слоистое окно без этого вызова не показывается
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
        }
        Some(hwnd)
    }
}

// ---------------- откуда и куда ----------------

fn monitor_info(r: &RECT) -> Option<MONITORINFO> {
    unsafe {
        let hm = MonitorFromRect(r, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        GetMonitorInfoW(hm, &mut mi).as_bool().then_some(mi)
    }
}

/// Видимая часть окна в координатах кадра DWM, обрезанная по кадру. full и frame в экранных пикселях,
/// k: экранных пикселей на пиксель кадра DWM (1, кроме окон без поддержки DPI на мониторе с масштабом:
/// их кадр DWM в логических пикселях, растягивает его сам DWM).
fn src_part(full: RECT, frame: RECT, sz: SIZE, k: f32) -> RECT {
    let k = if k.is_finite() && k > 0.0 { k } else { 1.0 };
    let f = |v: i32, max: i32| ((v as f32 / k).round() as i32).clamp(0, max);
    let r = RECT {
        left: f(frame.left - full.left, sz.cx),
        top: f(frame.top - full.top, sz.cy),
        right: f(frame.right - full.left, sz.cx),
        bottom: f(frame.bottom - full.top, sz.cy),
    };
    if r.right - r.left < 8 || r.bottom - r.top < 8 {
        RECT { left: 0, top: 0, right: sz.cx, bottom: sz.cy }
    } else {
        r
    }
}

/// Экранный прямоугольник части src кадра DWM у окна с левым верхним углом (x, y).
fn src_on_screen(x: i32, y: i32, src: RECT, k: f32) -> Rf {
    Rf::new(x as f32 + src.left as f32 * k, y as f32 + src.top as f32 * k, x as f32 + src.right as f32 * k, y as f32 + src.bottom as f32 * k)
}

/// Масштаб кадра DWM: из двух кандидатов (1 и отношение DPI монитора к DPI окна) тот, что лучше сводит
/// ширину кадра с экранной шириной окна. Так верно при любом поведении DWM для окон без поддержки DPI.
fn pick_k(phys_w: i32, src_w: i32, k_dpi: f32) -> f32 {
    let err = |k: f32| (src_w as f32 * k - phys_w as f32).abs();
    if k_dpi.is_finite() && k_dpi > 0.0 && err(k_dpi) < err(1.0) {
        k_dpi
    } else {
        1.0
    }
}

/// Отношение DPI монитора к DPI окна (окно без поддержки DPI: 96, у системного: DPI системы).
fn dpi_ratio(hw: HWND, r: &RECT) -> f32 {
    unsafe {
        let wd = GetDpiForWindow(hw).max(96) as f32;
        let hm = MonitorFromRect(r, MONITOR_DEFAULTTONEAREST);
        let (mut x, mut y) = (96u32, 96u32);
        if GetDpiForMonitor(hm, MDT_EFFECTIVE_DPI, &mut x, &mut y).is_err() {
            return 1.0;
        }
        x.max(96) as f32 / wd
    }
}

/// Запомненное окно подходит, если его размер совпадает с кадром DWM (с учётом масштаба k).
fn seen_geometry(h: isize, sz: SIZE) -> Option<(Rf, RECT)> {
    let s = SEEN.with(|m| m.try_borrow().ok().and_then(|m| m.get(&h).copied()))?;
    let (fw, fh) = (s.full.right - s.full.left, s.full.bottom - s.full.top);
    let k = pick_k(fw, sz.cx, dpi_ratio(hwnd_of(h), &s.full));
    let tol = 2.0 * k + 1.0;
    if (sz.cx as f32 * k - fw as f32).abs() > tol || (sz.cy as f32 * k - fh as f32).abs() > tol {
        return None;
    }
    let src = src_part(s.full, s.frame, sz, k);
    Some((src_on_screen(s.full.left, s.full.top, src, k), src))
}

/// Запасной путь: WINDOWPLACEMENT (координаты рабочей области переводим в экранные).
fn placement_geometry(h: isize, sz: SIZE) -> Option<(Rf, RECT)> {
    let hw = hwnd_of(h);
    unsafe {
        let mut wp = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
        GetWindowPlacement(hw, &mut wp).ok()?;
        let mut n = wp.rcNormalPosition;
        let mi = monitor_info(&n)?;
        let ex = GetWindowLongW(hw, GWL_EXSTYLE) as u32;
        if ex & WS_EX_TOOLWINDOW.0 == 0 {
            // рабочие координаты отсчитываются от рабочей области монитора окна (строка меню сверху, панель задач)
            let (dx, dy) = (mi.rcWork.left - mi.rcMonitor.left, mi.rcWork.top - mi.rcMonitor.top);
            n = RECT { left: n.left + dx, top: n.top + dy, right: n.right + dx, bottom: n.bottom + dy };
        }
        let mi = monitor_info(&n).unwrap_or(mi);
        let k_dpi = dpi_ratio(hw, &n);
        if wp.flags.0 & WPF_RESTORETOMAXIMIZED.0 != 0 {
            // развёрнутое: видна рабочая область, невидимые рамки за краями
            let wk = mi.rcWork;
            let k = pick_k(wk.right - wk.left, sz.cx, k_dpi);
            let (pw, ph) = ((sz.cx as f32 * k).round() as i32, (sz.cy as f32 * k).round() as i32);
            let dx = ((pw - (wk.right - wk.left)) / 2).max(0);
            let dy = ((ph - (wk.bottom - wk.top)) / 2).max(0);
            let full = RECT { left: wk.left - dx, top: wk.top - dy, right: wk.left - dx + pw, bottom: wk.top - dy + ph };
            let src = src_part(full, wk, sz, k);
            return Some((src_on_screen(full.left, full.top, src, k), src));
        }
        // обычное окно: размер из WINDOWPLACEMENT (экранные пиксели), кадр DWM может быть в логических
        let nw = n.right - n.left;
        let k = if nw >= 32 { pick_k(nw, sz.cx, k_dpi) } else { 1.0 };
        let (pw, ph) = ((sz.cx as f32 * k).round() as i32, (sz.cy as f32 * k).round() as i32);
        let full = RECT { left: n.left, top: n.top, right: n.left + pw, bottom: n.top + ph };
        // невидимые рамки обычного окна: слева, справа и снизу (сверху их нет); в пикселях DPI окна
        let style = GetWindowLongW(hw, GWL_STYLE) as u32;
        let b = if style & WS_THICKFRAME.0 != 0 {
            let dpi = GetDpiForWindow(hw).max(96);
            ((GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi)) as f32 * k).round() as i32
        } else {
            0
        };
        let frame = RECT { left: full.left + b, top: full.top, right: full.right - b, bottom: full.bottom - b };
        let src = src_part(full, frame, sz, k);
        Some((src_on_screen(full.left, full.top, src, k), src))
    }
}

/// Монитор, где окно было видно последний раз (по запомненному прямоугольнику). Свёрнутое окно своего
/// монитора не знает (у него координаты -32000), а «обычный» прямоугольник WINDOWPLACEMENT у окна,
/// развёрнутого на втором экране, может лежать на первом.
pub fn last_monitor(hwnd: isize) -> Option<isize> {
    let s = SEEN.with(|m| m.try_borrow().ok().and_then(|m| m.get(&hwnd).copied()))?;
    let r = s.frame;
    if r.right - r.left < 8 || r.bottom - r.top < 8 {
        return None;
    }
    let hm = unsafe { MonitorFromRect(&r, MONITOR_DEFAULTTONEAREST) };
    (!hm.0.is_null()).then_some(hm.0 as isize)
}

/// Значок для сворачивания: в доке монитора, где окно было (если знаем), иначе по спискам доков.
fn icon_for_minimize(h: isize) -> Option<Rf> {
    last_monitor(h).and_then(|m| crate::dock::icon_rect_for_window_on(h, m)).or_else(|| crate::dock::icon_rect_for_window(h)).map(Rf::from_rect)
}

/// Значка нет (дока нет, программа не в доке): точка у нижнего края монитора окна, по центру.
fn fallback_icon(win: Rf) -> Rf {
    let r = RECT { left: win.l as i32, top: win.t as i32, right: win.r as i32, bottom: win.b as i32 };
    let mon = monitor_info(&r).map(|m| m.rcMonitor).unwrap_or(r);
    let cx = (mon.left + mon.right) as f32 / 2.0;
    Rf::new(cx - 16.0, mon.bottom as f32 - 4.0, cx + 16.0, mon.bottom as f32)
}

impl St {
    fn make_live_anim(&self, h: isize, icon: Option<Rf>) -> Option<Anim> {
        if self.anims.len() >= MAX_ANIMS {
            return None;
        }
        let hw = hwnd_of(h);
        if unsafe { IsHungAppWindow(hw).as_bool() } || is_cloaked(hw) {
            return None;
        }
        let seen = visible_geometry(h)?;
        remember(h);
        let win = Rf::from_rect(seen.frame);
        let source = Src::Wait(crate::gfx::shared_device().and_then(|(d, _)| Grab::start_visible(h, &d)).ok()?);
        crate::trafficlights::suspend(h, true);
        Some(Anim {
            hwnd: h,
            pid: pid_of(h),
            mode: self.mode,
            win,
            src: RECT::default(),
            sz: SIZE::default(),
            icon: icon.unwrap_or_else(|| fallback_icon(win)),
            from_top: false,
            visible_restore: false,
            from: 0.0,
            to: 1.0,
            t0: Instant::now(),
            dur: self.dur,
            thumbs: Vec::new(),
            splits: Vec::new(),
            last: Vec::new(),
            phase: Phase::Running,
            dark: window_dark(h),
            radius: window_radius(h, 1.0),
            source,
            mesh_presented: false,
            live: Some(seen),
        })
    }

    /// Новая анимация. Сразу: первая миниатюра DWM (размер кадра и заглушка на месте окна) и захват кадра
    /// окна в текстуру. None, если окно не даёт миниатюру.
    fn make_anim(&self, h: isize, icon: Option<Rf>, restore: bool, pre: Option<Src>) -> Option<Anim> {
        if self.anims.len() >= MAX_ANIMS {
            return None;
        }
        let hw = hwnd_of(h);
        unsafe {
            if !IsIconic(hw).as_bool() || IsHungAppWindow(hw).as_bool() {
                return None;
            }
            let dark = window_dark(h);
            // размер кадра DWM узнаём по первой миниатюре
            let Ok(first) = DwmRegisterThumbnail(self.overlay, hw) else {
                return None;
            };
            let sz = match DwmQueryThumbnailSourceSize(first) {
                Ok(s) if s.cx >= 32 && s.cy >= 32 => s,
                _ => {
                    let _ = DwmUnregisterThumbnail(first);
                    return None;
                }
            };
            let Some((win, src)) = seen_geometry(h, sz).or_else(|| placement_geometry(h, sz)) else {
                let _ = DwmUnregisterThumbnail(first);
                return None;
            };
            let icon = icon.unwrap_or_else(|| fallback_icon(win));
            let k = win.w() / (src.right - src.left).max(1) as f32;
            let radius = window_radius(h, k);
            // кадр окна в текстуру; не вышло: сразу запасной путь
            let source = match pre {
                Some(p) => p,
                None => match crate::gfx::shared_device().and_then(|(d, _)| {
                    Grab::start_at_size(h, &d, |raw| Some(texture_size(raw, win, src)))
                }) {
                    Ok(g) => Src::Wait(g),
                    Err(e) => {
                        crate::log(&format!("джинн: кадр окна {h:#x} не захватить ({e}), полосы DWM"));
                        Src::Strips
                    }
                },
            };
            let mut thumbs = vec![first];
            if matches!(source, Src::Strips) {
                if !self.add_strips(&mut thumbs, hw, win.h(), anims_strips(&self.anims)) {
                    for t in thumbs {
                        let _ = DwmUnregisterThumbnail(t);
                    }
                    return None;
                }
            } else if restore {
                // заглушка нужна только сворачиванию (там окно уже пропало с экрана)
                let _ = DwmUnregisterThumbnail(first);
                thumbs.clear();
            }
            let n = thumbs.len().max(1);
            let (from, to) = if restore { (1.0, 0.0) } else { (0.0, 1.0) };
            crate::trafficlights::suspend(h, true);
            let anim = Anim {
                hwnd: h,
                pid: pid_of(h),
                mode: self.mode,
                win,
                src,
                sz,
                icon,
                from_top: false,
                visible_restore: false,
                from,
                to,
                t0: Instant::now(),
                dur: self.dur,
                splits: splits_for(src, n),
                last: vec![None; n],
                thumbs,
                phase: Phase::Running,
                dark,
                radius,
                source,
                mesh_presented: false,
                live: None,
            };
            if let Src::Tex(shot) = &anim.source {
                anim.blend_overlay(shot);
            }
            Some(anim)
        }
    }

    /// Полосы запасного пути: дорегистрировать миниатюры до нужного числа (в пределах общего запаса).
    fn add_strips(&self, thumbs: &mut Vec<isize>, hw: HWND, win_h: f32, used: usize) -> bool {
        let n = match self.mode {
            Mode::Scale => 1,
            _ => strip_count(win_h).min(STRIP_BUDGET.saturating_sub(used)).max(24),
        };
        while thumbs.len() < n {
            match unsafe { DwmRegisterThumbnail(self.overlay, hw) } {
                Ok(t) => thumbs.push(t),
                Err(_) => return false,
            }
        }
        true
    }

    /// Положение миниатюр анимации для доли пути p (только то, что поменялось). Заглушка (одна миниатюра
    /// при ожидании кадра) стоит как вариант «Масштаб» в точке p.
    fn place_thumbs(&self, a: &mut Anim, p: f32) -> bool {
        let (ox, oy) = (self.place.0, self.place.1);
        let mut items: Vec<(RECT, RECT, f32)> = Vec::with_capacity(a.thumbs.len());
        if a.mode == Mode::Scale || a.thumbs.len() == 1 {
            let (r, alpha) = scale_frame(a.win, a.icon, p);
            let rc = round_bands(&[r])[0];
            items.push((a.src, rc, alpha));
        } else {
            let mut bands = if a.from_top {
                // Развернуть порядок полос и вернуть координаты в экранную систему.
                let splits: Vec<f32> = a.splits.iter().rev().map(|v| 1.0 - v).collect();
                genie_frame(a.win.flip_y(), a.icon.flip_y(), p, &splits)
            } else {
                genie_frame(a.win, a.icon, p, &a.splits)
            };
            if a.from_top {
                bands.reverse();
                for (band, _) in &mut bands {
                    *band = band.flip_y();
                }
            }
            let n = a.thumbs.len();
            let rects: Vec<Rf> = bands.iter().map(|b| b.0).collect();
            for (k, rc) in round_bands(&rects).into_iter().enumerate() {
                items.push((band_src(a.src, k, n), rc, bands[k].1));
            }
        }
        for (k, (src, rc, alpha)) in items.into_iter().enumerate().take(a.thumbs.len()) {
            let dst = RECT { left: rc.left - ox, top: rc.top - oy, right: rc.right - ox, bottom: rc.bottom - oy };
            let op = (alpha * 255.0).round().clamp(0.0, 255.0) as u8;
            let vis = op > 1 && dst.right > dst.left && dst.bottom > dst.top && src.bottom > src.top;
            let now = (dst, op, vis);
            if a.last.len() != a.thumbs.len() {
                a.last = vec![None; a.thumbs.len()];
            }
            if a.last[k] == Some(now) {
                continue;
            }
            let props = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: DWM_TNP_RECTDESTINATION | DWM_TNP_RECTSOURCE | DWM_TNP_OPACITY | DWM_TNP_VISIBLE | DWM_TNP_SOURCECLIENTAREAONLY,
                rcDestination: dst,
                rcSource: src,
                opacity: op,
                fVisible: vis.into(),
                fSourceClientAreaOnly: false.into(),
            };
            if unsafe { DwmUpdateThumbnailProperties(a.thumbs[k], &props) }.is_err() {
                // окно исчезло
                return false;
            }
            a.last[k] = Some(now);
        }
        true
    }

    /// Нарисовать кадр всех анимаций с картинкой (сетка) и подложки полос. Нечего рисовать: поверхность
    /// отпускаем. Вершины в экранных координатах.
    fn render(&mut self, now: Instant) -> bool {
        let mut verts: Vec<Vtx> = Vec::new();
        let mut cmds: Vec<Cmd> = Vec::new();
        let mut bounds: Option<Rf> = None;
        let row_budget = 1536 / self.anims.len().max(1);
        for a in self.anims.iter() {
            if matches!(a.phase, Phase::Done) {
                continue;
            }
            let (p, _) = a.progress(now);
            let back = if a.dark { 0x20 as f32 / 255.0 } else { 0xF3 as f32 / 255.0 };
            match &a.source {
                Src::Tex(shot) => {
                    // устройство потеряно (TDR): текстура от старого устройства, на новом её не рисуем
                    if unsafe { shot.srv.GetDevice().map(|d| d.GetDeviceRemovedReason().is_err()).unwrap_or(true) } {
                        continue;
                    }
                    let n = row_count(a.win.h()).min(row_budget);
                    let rows = match a.mode {
                        Mode::Scale => scale_rows(a.win, a.icon, p),
                        _ if a.from_top => {
                            let mut rows = genie_rows(a.win.flip_y(), a.icon.flip_y(), p, n);
                            rows.reverse();
                            for row in &mut rows {
                                row.y = -row.y;
                                row.v = 1.0 - row.v;
                            }
                            rows
                        }
                        _ => genie_rows(a.win, a.icon, p, n),
                    };
                    tex_cmds(&rows, a, shot, p, back, &mut verts, &mut cmds);
                }
                Src::Strips | Src::Wait(_) if !a.thumbs.is_empty() => {
                    // подложка под полосами по их последнему положению; и под заглушкой, пока ждём кадр, и под
                    // единственной миниатюрой «Масштаба»: у окон со «Слюдой» без неё летели бы только текст и значки
                    let (ox, oy) = (self.place.0, self.place.1);
                    let rects: Vec<(RECT, f32)> = a
                        .last
                        .iter()
                        .flatten()
                        .filter(|l| l.2)
                        .map(|l| (RECT { left: l.0.left + ox, top: l.0.top + oy, right: l.0.right + ox, bottom: l.0.bottom + oy }, l.1 as f32 / 255.0))
                        .collect();
                    if rects.is_empty() {
                        continue;
                    }
                    let first = verts.len() as u32;
                    rect_quads(&rects, &mut verts);
                    cmds.push(Cmd { srv: None, first, count: verts.len() as u32 - first, mode: MODE_SOLID, uvr: [0.0; 4], srcpx: [1.0, 1.0], radius: 0.0, back: [back, back, back, 1.0] });
                }
                _ => continue,
            }
            let b = if a.from_top {
                anim_bounds(a.win.flip_y(), a.icon.flip_y()).flip_y()
            } else {
                anim_bounds(a.win, a.icon)
            };
            bounds = Some(match bounds {
                Some(o) => Rf::new(o.l.min(b.l), o.t.min(b.t), o.r.max(b.r), o.b.max(b.b)),
                None => b,
            });
        }
        let Some(b) = bounds else {
            self.draw.idle();
            return false;
        };
        if !self.draw.ready(self.overlay) {
            return false;
        }
        // область в координатах окна-приёмника, в его пределах
        let (ox, oy, ow, oh) = self.place;
        let area = RECT {
            left: ((b.l.floor() as i32) - ox).clamp(0, ow),
            top: ((b.t.floor() as i32) - oy).clamp(0, oh),
            right: ((b.r.ceil() as i32) - ox).clamp(0, ow),
            bottom: ((b.b.ceil() as i32) - oy).clamp(0, oh),
        };
        if area.right <= area.left || area.bottom <= area.top {
            self.draw.idle();
            return false;
        }
        let Draw { pipe, surf, .. } = &mut self.draw;
        let (Some(pipe), Some(surf)) = (pipe.as_mut(), surf.as_mut()) else { return false };
        let err = match surf.ensure(&pipe.d3d, area) {
            Ok((rtv, r)) => {
                let org = ((r.left + ox) as f32, (r.top + oy) as f32);
                let (w, h) = ((r.right - r.left) as u32, (r.bottom - r.top) as u32);
                pipe.render(&rtv, w, h, org, &verts, &cmds)
                    .and_then(|()| surf.present())
                    .err()
                    .map(|e| format!("джинн: кадр не показан: {e}"))
            }
            Err(e) => Some(format!("джинн: поверхность не создалась: {e}")),
        };
        if let Some(m) = err {
            self.draw.warn(&m);
            return false;
        }
        true
    }
}

fn texture_size(raw: SIZE, win: Rf, source: RECT) -> SIZE {
    let sx = win.w() / (source.right - source.left).max(1) as f32;
    let sy = win.h() / (source.bottom - source.top).max(1) as f32;
    SIZE { cx: (raw.cx as f32 * sx).round() as i32, cy: (raw.cy as f32 * sy).round() as i32 }
}

fn physical_thumbnail_size(h: isize, seen: Seen, raw: SIZE) -> Option<SIZE> {
    // У DPI-aware окон миниатюра уже в физических пикселях. У остальных учитываем масштаб монитора.
    let dpi = dpi_ratio(hwnd_of(h), &seen.full);
    [seen.full, seen.frame].into_iter().map(|r| SIZE { cx: r.right - r.left, cy: r.bottom - r.top })
        .map(|sz| {
            let k = pick_k(sz.cx, raw.cx, dpi);
            let error = (sz.cx as f32 - raw.cx as f32 * k).abs() + (sz.cy as f32 - raw.cy as f32 * k).abs();
            (error, sz)
        })
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .filter(|(error, _)| *error <= 6.0)
        .map(|(_, sz)| sz)
}

/// Сколько полос-миниатюр уже занято анимациями запасного пути.
fn anims_strips(anims: &[Anim]) -> usize {
    anims.iter().filter(|a| matches!(a.source, Src::Strips)).map(|a| a.thumbs.len()).sum()
}

/// Тень и окно на сетке из строк rows (картинка окна shot, видимая часть a.src кадра DWM).
fn tex_cmds(rows: &[Row], a: &Anim, shot: &Shot, p: f32, back: f32, verts: &mut Vec<Vtx>, cmds: &mut Vec<Cmd>) {
    // часть кадра DWM без невидимых рамок, в долях (кадр мог прийти другого размера)
    let (sw, sh) = (a.sz.cx.max(1) as f32, a.sz.cy.max(1) as f32);
    let uv = [a.src.left as f32 / sw, a.src.top as f32 / sh, a.src.right as f32 / sw, a.src.bottom as f32 / sh];
    let srcpx = [(uv[2] - uv[0]) * shot.w as f32, (uv[3] - uv[1]) * shot.h as f32];
    let radius = a.radius * shot.w as f32 / sw;
    // тень уходит, пока окно гнётся
    let sk = SHADOW_A * (1.0 - smooth(p / 0.55));
    if sk > 0.004 {
        let first = verts.len() as u32;
        build_mesh(rows, uv, SHADOW_F, 0.0, SHADOW_DY, sk, verts);
        cmds.push(Cmd { srv: None, first, count: verts.len() as u32 - first, mode: MODE_SHADOW, uvr: uv, srcpx, radius, back: [0.0; 4] });
    }
    let first = verts.len() as u32;
    build_mesh(rows, uv, EDGE_F, 0.0, 0.0, 1.0, verts);
    cmds.push(Cmd { srv: Some(shot.srv.clone()), first, count: verts.len() as u32 - first, mode: MODE_TEX, uvr: uv, srcpx, radius, back: [back, back, back, 1.0] });
}

enum Deferred {
    Show((i32, i32, i32, i32)),
    Hide,
    Activate(isize),
    Minimize { hwnd: isize, capture_after: bool },
}

// Keep the animation below the visible dock windows, not just at an arbitrary
// position in the TOPMOST band. The dock may independently raise itself while
// a minimize animation is running. Anchoring below it makes the icon the
// consistent foreground, including for a dock on another monitor.
fn is_dock_anchor(visible: bool, topmost: bool, own_process: bool, class: &str) -> bool {
    visible && topmost && own_process && class == "AquaShellDock"
}

fn genie_z_anchor() -> HWND {
    unsafe {
        let own = GetCurrentProcessId();
        let mut next = GetTopWindow(None).ok();
        let mut anchor = HWND_TOPMOST;
        for _ in 0..2048 {
            let Some(h) = next.filter(|h| !h.0.is_null()) else { break };
            next = GetWindow(h, GW_HWNDNEXT).ok();
            let topmost = GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0;
            if !topmost {
                break;
            }
            if pid_of(h.0 as isize) != own || !IsWindowVisible(h).as_bool() {
                continue;
            }
            let mut class = [0u16; 64];
            let n = GetClassNameW(h, &mut class).max(0) as usize;
            if is_dock_anchor(true, topmost, true, &String::from_utf16_lossy(&class[..n])) {
                // The last matching dock is the lowest one in z-order.
                anchor = h;
            }
        }
        anchor
    }
}

fn apply(overlay: HWND, acts: Vec<Deferred>) {
    for a in acts {
        unsafe {
            match a {
                Deferred::Show((x, y, w, h)) => {
                    if let Err(e) = SetWindowPos(overlay, Some(genie_z_anchor()), x, y, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW | SWP_NOOWNERZORDER) {
                        crate::log(&format!("джинн: приёмник кадра не показан: {e}"));
                    }
                }
                Deferred::Hide => {
                    let _ = ShowWindow(overlay, SW_HIDE);
                }
                Deferred::Activate(h) => {
                    crate::winlist::activate(h);
                }
                Deferred::Minimize { hwnd: h, capture_after } => {
                    OWN_MINIMIZE.with(|m| {
                        let mut m = m.borrow_mut();
                        m.retain(|_, t| t.elapsed() < MINIMIZE_WAIT);
                        m.insert(h, Instant::now());
                    });
                    if !crate::winlist::minimize_now(h) {
                        OWN_MINIMIZE.with(|m| m.borrow_mut().remove(&h));
                        crate::log(&format!("джинн: сворачивание окна {h:#x} отклонено"));
                    } else if capture_after {
                        enqueue_minimize(h, Minimize::WinEvent(Instant::now()));
                    }
                }
            }
        }
    }
}

/// Запрос из дока или строки меню. Обрабатывается в кадре после освобождения состояния дока.
pub fn request_minimize(h: isize) -> bool {
    let enabled = STATE.with(|s| s.try_borrow().ok().is_some_and(|g| g.as_ref().is_some_and(|st| st.mode != Mode::System)));
    if enabled {
        enqueue_minimize(h, Minimize::Request);
    }
    enabled
}

// ---------------- интерфейс ----------------

/// Создать окно-приёмник, поставить хуки, выключить системную анимацию (если выбран джинн или масштаб).
pub fn start(hinst: HINSTANCE) {
    let mode = read_mode();
    let Some(overlay) = create_overlay(hinst) else {
        // без окна-приёмника наш джинн не сыграет: системную анимацию не трогаем (и возвращаем, если забрали)
        sys_anim_give_back();
        return;
    };
    OVERLAY.with(|c| c.set(overlay.0 as isize));
    // шейдеры собираются в фоне, поверхность DirectComposition создаём сразу (без видеопамяти):
    // первая анимация не ждёт ни компилятор, ни создание устройства
    crate::genie_draw::prewarm();
    let surf = crate::gfx::shared_device().and_then(|(d, _)| Surface::new(overlay, &d)).ok();
    let mut st = St { overlay, draw: Draw { pipe: None, surf, warned: false }, place: virtual_screen(), shown: false, mode, dur: read_dur(), hooks: Vec::new(), anims: Vec::new() };
    if mode == Mode::System {
        // после падения могла остаться выключенной
        sys_anim_give_back();
    } else {
        sys_anim_take();
        st.hooks = install_hooks();
    }
    STATE.with(|s| *s.borrow_mut() = Some(st));
}

pub fn wants_frames() -> bool {
    SPI_DIRTY.with(|c| c.get())
        || PRE_EXPIRE.with(|c| c.get())
        || PREFETCH.with(|p| p.try_borrow().map(|p| p.iter().any(|e| matches!(e.1, Pre::Grab(_)))).unwrap_or(false))
        || PENDING.with(|p| p.try_borrow().map(|p| !p.is_empty()).unwrap_or(false))
        || STATE.with(|s| s.try_borrow().map(|g| g.as_ref().map(|st| st.shown || !st.anims.is_empty()).unwrap_or(false)).unwrap_or(false))
}

/// Кадр: новые сворачивания, шаг анимаций, миниатюры, показ и прятание окна-приёмника.
/// Паника внутри не роняет оболочку: анимации сбрасываются (миниатюры отпускает Drop), окно прячется.
pub fn frame() {
    let restores = STATE.with(|s| {
        let Ok(state) = s.try_borrow() else { return Vec::new() };
        state.as_ref().into_iter().flat_map(|st| &st.anims)
            .filter(|a| a.restoring())
            .map(|a| (a.hwnd, a.pid))
            .collect::<Vec<_>>()
    });
    if std::panic::catch_unwind(frame_inner).is_err() {
        crate::log("джинн: паника в кадре, анимации сброшены");
        PENDING.with(|p| {
            if let Ok(mut v) = p.try_borrow_mut() {
                v.clear();
            }
        });
        let mut overlay = None;
        STATE.with(|s| {
            if let Ok(mut g) = s.try_borrow_mut() {
                if let Some(st) = g.as_mut() {
                    st.anims.clear();
                    st.draw.idle();
                    st.shown = false;
                    overlay = Some(st.overlay);
                }
            }
        });
        if let Some(o) = overlay {
            apply(o, vec![Deferred::Hide]);
        }
        for (h, pid) in restores {
            if pid_of(h) == pid && needs_restore(h) {
                crate::winlist::activate(h);
            }
        }
    }
}

fn frame_inner() {
    service_prefetch();
    if SPI_DIRTY.with(|c| c.replace(false)) {
        let ours = STATE.with(|s| s.try_borrow().ok().and_then(|g| g.as_ref().map(|st| st.mode != Mode::System)).unwrap_or(false));
        if ours {
            sys_anim_user_changed();
        }
    }
    let pending = PENDING.with(|p| std::mem::take(&mut *p.borrow_mut()));
    // значки дока узнаём до заимствования своего состояния (док сам в джинн не ходит, но порядок проще)
    let icons: Vec<_> = pending.iter().map(|&(h, reason)| (h, reason, icon_for_minimize(h))).collect();
    let mut acts = Vec::new();
    let mut overlay = HWND::default();
    STATE.with(|s| {
        let Ok(mut g) = s.try_borrow_mut() else {
            // занято: вернём сворачивания в очередь до следующего кадра
            PENDING.with(|p| {
                if let Ok(mut v) = p.try_borrow_mut() {
                    v.extend(pending.iter().copied());
                }
            });
            return;
        };
        let Some(st) = g.as_mut() else { return };
        overlay = st.overlay;
        for (h, reason, icon) in icons {
            if let Some(i) = st.anims.iter().position(|a| a.hwnd == h) {
                if reason != Minimize::Request || st.anims[i].phase == Phase::Running {
                    continue;
                }
                st.anims.remove(i);
            }
            let hw = hwnd_of(h);
            if !unsafe { IsWindow(Some(hw)).as_bool() } {
                continue;
            }
            match reason {
                Minimize::Request => {
                    if unsafe { IsIconic(hw).as_bool() || !IsWindowVisible(hw).as_bool() || !IsWindowEnabled(hw).as_bool() }
                        || !crate::winlist::is_on_current_desktop(hw)
                    {
                        continue;
                    }
                    if let Some(anim) = (st.mode != Mode::System).then(|| st.make_live_anim(h, icon)).flatten() {
                        st.anims.push(anim);
                    } else {
                        if st.mode != Mode::System {
                            crate::log(&format!("джинн: нет кадра для сворачивания {h:#x}"));
                        }
                        acts.push(Deferred::Minimize { hwnd: h, capture_after: st.mode != Mode::System });
                    }
                }
                Minimize::WinEvent(t) if st.mode != Mode::System => {
                    if unsafe { IsIconic(hw).as_bool() } {
                        if let Some(anim) = st.make_anim(h, icon, false, None) {
                            st.anims.push(anim);
                        } else {
                            crate::log(&format!("джинн: нет миниатюры свёрнутого окна {h:#x}"));
                        }
                    } else if t.elapsed() < Duration::from_millis(120) {
                        PENDING.with(|p| p.borrow_mut().push((h, reason)));
                    }
                }
                _ => {}
            }
        }
        if st.anims.is_empty() {
            st.draw.idle();
            if st.shown {
                st.shown = false;
                acts.push(Deferred::Hide);
            }
            return;
        }
        // виртуальный экран мог поменяться (мониторы): окно-приёмник переставим при показе
        let vs = virtual_screen();
        let need_place = !st.shown || vs != st.place;
        if need_place {
            st.place = vs;
            for a in st.anims.iter_mut() {
                a.last.iter_mut().for_each(|l| *l = None);
            }
        }
        let now = Instant::now();
        let mut anims = std::mem::take(&mut st.anims);
        let mut strips_used = anims_strips(&anims);
        for a in &mut anims {
            let hw = hwnd_of(a.hwnd);
            if a.pid == 0 || pid_of(a.hwnd) != a.pid {
                a.phase = Phase::Done;
                continue;
            }
            let iconic = unsafe { IsIconic(hw).as_bool() };
            let visible = unsafe { IsWindowVisible(hw).as_bool() };
            match a.phase {
                Phase::Running if a.visible_restore && (iconic || !visible) => {
                    // Пользователь мог свернуть окно или убрать его в трей во время анимации.
                    a.phase = Phase::Done;
                    continue;
                }
                Phase::Minimizing(since) => {
                    if iconic {
                        a.live = None;
                        a.phase = Phase::Running;
                        a.t0 = now;
                    } else if now.duration_since(since) >= MINIMIZE_WAIT {
                        crate::log(&format!("джинн: окно {:#x} не свернулось, снимаю кадр", a.hwnd));
                        a.phase = Phase::Done;
                    }
                    continue;
                }
                Phase::Activated(since, n) => {
                    let n = if !iconic && visible { n + 1 } else { 0 };
                    if n >= 2 || now.duration_since(since) >= MINIMIZE_WAIT {
                        if iconic || !visible {
                            crate::log(&format!("джинн: жду Windows после разворачивания {:#x}, снимаю кадр", a.hwnd));
                        }
                        a.phase = Phase::Done;
                    } else {
                        a.phase = Phase::Activated(since, n);
                    }
                    continue;
                }
                Phase::Running if a.live.is_none() && !iconic && !a.visible_restore => {
                    // Alt+Tab и превью могут развернуть настоящее окно до конца анимации.
                    if a.restoring() && !visible {
                        acts.push(Deferred::Activate(a.hwnd));
                    }
                    a.phase = Phase::Done;
                    continue;
                }
                Phase::Running => {}
                Phase::Done => continue,
            }
            if a.live.is_some() && iconic {
                // Пользователь свернул окно другим способом, пока снимался первый кадр.
                a.phase = Phase::Done;
                enqueue_minimize(a.hwnd, Minimize::WinEvent(now));
                continue;
            }

            if let Src::Wait(g) = &mut a.source {
                let waited = g.t0.elapsed().as_secs_f32();
                let direct = g.is_direct();
                let shot = crate::gfx::shared_device().ok().and_then(|(d, c)| g.poll(&d, &c));
                let expired = waited > WAIT_MAX || g.failed() || shot.is_some();
                if let Some(shot) = shot.filter(|shot| a.live_frame(shot)) {
                    if a.visible_restore {
                        if visible_geometry(a.hwnd) != a.live {
                            a.phase = Phase::Done;
                            acts.push(Deferred::Activate(a.hwnd));
                            continue;
                        }
                        a.live = None;
                    }
                    crate::log(&format!(
                        "джинн: кадр {}×{} пикселей, окно {:.0}×{:.0} пикселей, уровней мипмапов {}, захват {:.1} мс",
                        shot.w, shot.h, a.win.w(), a.win.h(), shot.mip_levels, waited * 1000.0
                    ));
                    a.blend_overlay(&shot);
                    a.source = Src::Tex(shot);
                    a.t0 = now;
                } else if expired {
                    if let Some(seen) = a.live {
                        if direct && visible_geometry(a.hwnd) == Some(seen) {
                            if let Ok(grab) = crate::gfx::shared_device().and_then(|(d, _)| {
                                Grab::start_at_size(a.hwnd, &d, |raw| physical_thumbnail_size(a.hwnd, seen, raw))
                            }) {
                                a.source = Src::Wait(grab);
                                continue;
                            }
                        }
                        a.phase = Phase::Done;
                        if a.visible_restore {
                            acts.push(Deferred::Activate(a.hwnd));
                        } else {
                            crate::log(&format!("джинн: нет готового кадра {:#x}, сворачиваю окно", a.hwnd));
                            // После сворачивания DWM может отдать последний кадр окна без WGC.
                            acts.push(Deferred::Minimize { hwnd: a.hwnd, capture_after: true });
                        }
                        continue;
                    }
                    crate::log(&format!("джинн: кадр окна {:#x} не пришёл, полосы DWM", a.hwnd));
                    a.source = Src::Strips;
                    a.t0 = now;
                    if st.add_strips(&mut a.thumbs, hw, a.win.h(), strips_used) {
                        strips_used += a.thumbs.len();
                        a.splits = splits_for(a.src, a.thumbs.len());
                        a.last = vec![None; a.thumbs.len()];
                    } else {
                        a.phase = Phase::Done;
                    }
                }
            }

            if let Some(seen) = a.live {
                if a.mesh_presented {
                    if visible_geometry(a.hwnd) == Some(seen) {
                        // Первый кадр уже на экране. Исходное окно исчезнет под ним при сворачивании.
                        a.phase = Phase::Minimizing(now);
                    } else {
                        crate::log(&format!("джинн: окно {:#x} сдвинулось до сворачивания", a.hwnd));
                        a.phase = Phase::Done;
                    }
                    acts.push(Deferred::Minimize { hwnd: a.hwnd, capture_after: a.phase == Phase::Done });
                } else if matches!(a.source, Src::Tex(_)) && now.duration_since(a.t0).as_secs_f32() > WAIT_MAX {
                    crate::log(&format!("джинн: первый кадр {:#x} не показан, сворачиваю окно", a.hwnd));
                    a.phase = Phase::Done;
                    acts.push(Deferred::Minimize { hwnd: a.hwnd, capture_after: true });
                }
                continue;
            }

            if a.phase == Phase::Running && matches!(a.source, Src::Tex(_)) && !a.mesh_presented
                && now.duration_since(a.t0).as_secs_f32() > WAIT_MAX
            {
                crate::log(&format!("джинн: кадр {:#x} не показан, завершаю анимацию", a.hwnd));
                a.phase = Phase::Done;
            }
            if a.phase == Phase::Running {
                if a.mesh_presented && matches!(a.source, Src::Tex(_)) && !a.thumbs.is_empty() {
                    a.release();
                    a.t0 = now;
                }
                let (p, finished) = a.progress(now);
                if !matches!(a.source, Src::Tex(_)) && !st.place_thumbs(a, p) {
                    crate::log(&format!("джинн: потеряна миниатюра окна {:#x}", a.hwnd));
                    a.phase = Phase::Done;
                } else if finished {
                    if a.restoring() {
                        a.phase = Phase::Activated(now, 0);
                        acts.push(Deferred::Activate(a.hwnd));
                    } else {
                        a.phase = Phase::Done;
                    }
                }
            }
            if a.phase == Phase::Done && a.restoring() {
                acts.push(Deferred::Activate(a.hwnd));
            }
        }
        // Drop отпускает миниатюры
        anims.retain(|a| a.phase != Phase::Done);
        st.anims = anims;
        if st.render(now) {
            for a in &mut st.anims {
                if matches!(a.source, Src::Tex(_)) && a.phase == Phase::Running {
                    a.mesh_presented = true;
                }
            }
        }
        if st.anims.is_empty() {
            if st.shown {
                st.shown = false;
                acts.push(Deferred::Hide);
            }
        } else if need_place {
            st.shown = true;
            acts.insert(0, Deferred::Show(st.place));
        }
    });
    if !overlay.0.is_null() {
        apply(overlay, acts);
    }
}

/// Нажали на значок в доке: если окно свёрнуто, начать готовить его картинку уже сейчас (кадр приходит
/// через 45..65 мс, клик обычно дольше), тогда разворачивание начнётся без задержки. Не пригодилась:
/// через PREFETCH_TTL заготовка отпускается.
pub fn prefetch(hwnd: isize) {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let ours = STATE.with(|s| s.try_borrow().ok().and_then(|g| g.as_ref().map(|st| st.mode != Mode::System)).unwrap_or(false));
        let hw = hwnd_of(hwnd);
        if !ours || !unsafe { IsWindow(Some(hw)).as_bool() && IsIconic(hw).as_bool() && !IsHungAppWindow(hw).as_bool() } {
            return;
        }
        let started = PREFETCH.with(|p| {
            let Ok(mut p) = p.try_borrow_mut() else { return false };
            p.retain(|e| e.2.elapsed().as_secs_f32() < PREFETCH_TTL);
            if p.iter().any(|e| e.0 == hwnd) || p.len() >= 3 {
                return false;
            }
            match crate::gfx::shared_device().and_then(|(d, _)| {
                Grab::start_at_size(hwnd, &d, |raw| {
                    let (win, src) = seen_geometry(hwnd, raw).or_else(|| placement_geometry(hwnd, raw))?;
                    Some(texture_size(raw, win, src))
                })
            }) {
                Ok(g) => {
                    p.push((hwnd, Pre::Grab(g), Instant::now()));
                    true
                }
                Err(_) => false,
            }
        });
        if started {
            arm_prefetch_timer();
            wake();
        }
    }));
    if r.is_err() {
        crate::log("джинн: паника в prefetch");
    }
}

fn arm_prefetch_timer() {
    let o = OVERLAY.with(|c| c.get());
    if o != 0 {
        unsafe {
            SetTimer(Some(hwnd_of(o)), T_PREFETCH, (PREFETCH_TTL * 1000.0) as u32 + 100, None);
        }
    }
}

/// Заготовки: опросить идущие захваты, выбросить старые и неудачные.
fn service_prefetch() {
    PRE_EXPIRE.with(|c| c.set(false));
    let left = PREFETCH.with(|p| {
        let Ok(mut p) = p.try_borrow_mut() else { return false };
        p.retain(|e| e.2.elapsed().as_secs_f32() < PREFETCH_TTL);
        if p.iter().any(|e| matches!(e.1, Pre::Grab(_))) {
            if let Ok((d, c)) = crate::gfx::shared_device() {
                for e in p.iter_mut() {
                    if let Pre::Grab(g) = &mut e.1 {
                        if let Some(s) = g.poll(&d, &c) {
                            e.1 = Pre::Shot(s);
                        }
                    }
                }
            }
            p.retain(|e| !matches!(&e.1, Pre::Grab(g) if g.failed() || g.t0.elapsed().as_secs_f32() > 2.0 * WAIT_MAX));
        }
        !p.is_empty()
    });
    if left {
        arm_prefetch_timer();
    }
}

/// Заготовка для окна: готовый кадр или идущий захват.
fn take_prefetch(hwnd: isize) -> Option<Src> {
    PREFETCH.with(|p| {
        let mut p = p.try_borrow_mut().ok()?;
        let i = p.iter().position(|e| e.0 == hwnd && e.2.elapsed().as_secs_f32() < PREFETCH_TTL)?;
        Some(match p.remove(i).1 {
            Pre::Grab(g) => Src::Wait(g),
            Pre::Shot(s) => Src::Tex(s),
        })
    })
}

/// Отменить сворачивание, если настоящее окно всё ещё на экране.
pub fn cancel_minimize(hwnd: isize) -> bool {
    if unsafe { IsIconic(hwnd_of(hwnd)).as_bool() } {
        return false;
    }
    let queued = PENDING.with(|p| {
        let mut p = p.borrow_mut();
        let n = p.len();
        p.retain(|&(h, reason)| h != hwnd || reason != Minimize::Request);
        p.len() != n
    });
    let stopped = STATE.with(|s| {
        let Ok(mut state) = s.try_borrow_mut() else { return false };
        let Some(st) = state.as_mut() else { return false };
        if let Some(i) = st.anims.iter().position(|a| a.hwnd == hwnd && a.live.is_some()) {
            st.anims.remove(i);
            wake();
            true
        } else {
            false
        }
    });
    queued || stopped
}

/// Развернуть свёрнутое окно обратным джинном. false означает обычное разворачивание через winlist.
pub fn restore(hwnd: isize, icon: RECT) -> bool {
    restore_from(hwnd, icon, false)
}

/// Развернуть или вывести вперёд окно звонка. Чёлка находится над окном.
pub fn restore_from_top(hwnd: isize, origin: RECT) -> bool {
    let started = restore_from(hwnd, origin, true);
    if started {
        wake();
    }
    started
}

fn restore_from(hwnd: isize, icon: RECT, from_top: bool) -> bool {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        STATE.with(|s| {
            let Ok(mut state) = s.try_borrow_mut() else { return false };
            let Some(st) = state.as_mut() else { return false };
            let hw = hwnd_of(hwnd);
            let iconic = unsafe { IsIconic(hw).as_bool() };
            if st.mode == Mode::System || (!from_top && !iconic) {
                return false;
            }
            let now = Instant::now();
            if let Some(i) = st.anims.iter().position(|a| a.hwnd == hwnd) {
                let a = &mut st.anims[i];
                if a.pid != pid_of(hwnd) {
                    st.anims.remove(i);
                    return false;
                }
                if a.restoring() {
                    return true;
                }
                if a.live.is_some() || matches!(a.source, Src::Wait(_)) {
                    st.anims.remove(i);
                    return false;
                }
                let (p, _) = a.progress(now);
                a.from = p.max(0.001);
                a.to = 0.0;
                a.dur = st.dur * p.max(0.05);
                a.t0 = now;
                a.phase = Phase::Running;
                return true;
            }
            let icon = Some(Rf::from_rect(icon));
            let anim = if iconic {
                st.make_anim(hwnd, icon, true, take_prefetch(hwnd))
            } else if unsafe { GetForegroundWindow() } != hw && crate::winlist::is_on_current_desktop(hw) {
                st.make_live_anim(hwnd, icon).map(|mut a| {
                    a.from = 1.0;
                    a.to = 0.0;
                    a.visible_restore = true;
                    a
                })
            } else {
                return false;
            };
            if let Some(mut a) = anim {
                a.from_top = from_top && a.icon.t + a.icon.b <= a.win.t + a.win.b;
                crate::log(&format!("джинн: разворачиваю окно {hwnd:#x}"));
                st.anims.push(a);
                true
            } else {
                crate::log(&format!("джинн: нет анимации для {hwnd:#x}, разворачиваю окно"));
                false
            }
        })
    }));
    r.unwrap_or_else(|_| {
        crate::log("джинн: сбой подготовки, разворачиваю окно");
        false
    })
}

/// Убрать всё: вернуть системную анимацию, развернуть окна посреди разворачивания, снять хуки.
pub fn shutdown() {
    let mut activate = Vec::new();
    let mut overlay = HWND::default();
    STATE.with(|s| {
        if let Ok(mut g) = s.try_borrow_mut() {
            if let Some(mut st) = g.take() {
                remove_hooks(&mut st.hooks);
                for a in st.anims.drain(..) {
                    if a.restoring() && pid_of(a.hwnd) == a.pid && needs_restore(a.hwnd) {
                        activate.push(a.hwnd);
                    }
                }
                overlay = st.overlay;
            }
        }
    });
    // всегда, даже если состояние недоступно: в режиме «Системная» запомненного значения нет и шаг пустой
    sys_anim_give_back();
    PENDING.with(|p| {
        if let Ok(mut v) = p.try_borrow_mut() {
            v.clear();
        }
    });
    PREFETCH.with(|p| {
        if let Ok(mut v) = p.try_borrow_mut() {
            v.clear();
        }
    });
    OVERLAY.with(|c| c.set(0));
    for h in activate {
        crate::winlist::activate(h);
    }
    if !overlay.0.is_null() {
        unsafe {
            let _ = DestroyWindow(overlay);
        }
    }
}

/// Перечитать dock_min_anim и dock_min_anim_ms (окно настроек).
pub fn reload_settings() {
    let mode = read_mode();
    let dur = read_dur();
    STATE.with(|s| {
        let Ok(mut g) = s.try_borrow_mut() else { return };
        let Some(st) = g.as_mut() else { return };
        st.dur = dur;
        if mode == st.mode {
            return;
        }
        match (st.mode == Mode::System, mode == Mode::System) {
            (false, true) => {
                remove_hooks(&mut st.hooks);
                sys_anim_give_back();
            }
            (true, false) => {
                sys_anim_take();
                st.hooks = install_hooks();
            }
            _ => {}
        }
        st.mode = mode;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win() -> Rf {
        Rf::new(300.0, 120.0, 1100.0, 720.0)
    }
    fn icon() -> Rf {
        Rf::new(1200.0, 1010.0, 1250.0, 1060.0)
    }

    fn src() -> RECT {
        RECT { left: 7, top: 0, right: 807, bottom: 600 }
    }

    fn rects(b: &[(Rf, f32)]) -> Vec<Rf> {
        b.iter().map(|x| x.0).collect()
    }

    #[test]
    fn genie_first_frame_is_window() {
        let n = strip_count(win().h());
        assert!((64..=256).contains(&n));
        let sp = splits_for(src(), n);
        // и окно, которое уже заходит за верх значка (спрятанный док, развёрнутое окно)
        for (w, i) in [(win(), icon()), (Rf::new(0.0, 0.0, 1920.0, 1080.0), Rf::new(900.0, 1077.0, 912.0, 1080.0))] {
            let b = genie_frame(w, i, 0.0, &sp);
            assert_eq!(b.len(), n);
            assert!(b.iter().all(|x| x.1 == 1.0));
            let r = round_bands(&rects(&b));
            assert_eq!(r[0].top, w.t as i32);
            assert_eq!(r[n - 1].bottom, w.b as i32);
            for x in &r {
                assert_eq!((x.left, x.right), (w.l as i32, w.r as i32));
            }
        }
    }

    #[test]
    fn genie_bands_do_not_overlap() {
        for (w, i) in [(win(), icon()), (Rf::new(0.0, 0.0, 2560.0, 1380.0), Rf::new(40.0, 1390.0, 90.0, 1440.0)), (win(), Rf::new(700.0, 1436.0, 712.0, 1440.0))] {
            let n = strip_count(w.h());
            let s = RECT { left: 0, top: 0, right: w.w() as i32, bottom: w.h() as i32 };
            let sp = splits_for(s, n);
            for step in 0..=50 {
                let p = step as f32 / 50.0;
                let bb = genie_frame(w, i, p, &sp);
                let b = rects(&bb);
                let r = round_bands(&b);
                for k in 0..n - 1 {
                    assert!(b[k].b <= b[k + 1].t + 1e-3 && b[k].t <= b[k].b, "p {p} k {k}: {:?} {:?}", b[k], b[k + 1]);
                    assert_eq!(r[k].bottom, r[k + 1].top, "стык полос p {p} k {k}");
                }
                for (x, a) in &bb {
                    assert!(x.l.is_finite() && x.r.is_finite() && x.t.is_finite() && x.b.is_finite() && a.is_finite());
                    assert!(x.r >= x.l && (0.0..=1.0).contains(a));
                }
                // источник тоже стыкуется
                for k in 0..n - 1 {
                    assert_eq!(band_src(s, k, n).bottom, band_src(s, k + 1, n).top);
                }
                assert_eq!(band_src(s, 0, n).top, s.top);
                assert_eq!(band_src(s, n - 1, n).bottom, s.bottom);
            }
        }
    }

    #[test]
    fn genie_converges_into_icon() {
        let n = 48;
        let sp = splits_for(src(), n);
        let bb = genie_frame(win(), icon(), 1.0, &sp);
        let ic = icon();
        for (x, a) in &bb {
            assert!(*a < 0.01, "{a}");
            assert!(x.l >= ic.l - 0.5 && x.r <= ic.r + 0.5, "{x:?}");
            assert!(x.t >= ic.t - 0.5 && x.b <= ic.b + 0.5, "{x:?}");
        }
        // всё окно сжато в нижнюю часть значка
        assert!(bb[0].0.t > ic.t + ic.h() * 0.7, "{:?}", bb[0]);
        // по пути: верх ещё широкий, низ уже узкий и дотянулся до значка (воронка), края гнутся к значку
        let m = rects(&genie_frame(win(), icon(), 0.45, &sp));
        assert!(m[n - 1].w() < m[0].w() * 0.5);
        assert!(m[n - 1].l > win().l + 100.0);
        assert!(m[n - 1].b > ic.t, "низ окна в значке: {:?}", m[n - 1]);
        assert!(m[0].t < ic.t - 300.0, "верх окна ещё наверху: {:?}", m[0]);
        // ширина полос не растёт к низу
        for k in 0..n - 1 {
            assert!(m[k + 1].w() <= m[k].w() + 0.5);
        }
    }

    #[test]
    fn scale_goes_into_icon() {
        let (r0, a0) = scale_frame(win(), icon(), 0.0);
        assert_eq!(r0, win());
        assert_eq!(a0, 1.0);
        let (r1, a1) = scale_frame(win(), icon(), 1.0);
        let ic = icon();
        assert!(r1.l >= ic.l - 0.01 && r1.r <= ic.r + 0.01 && r1.t >= ic.t - 0.01 && r1.b <= ic.b + 0.01);
        assert!((r1.w() / r1.h() - win().w() / win().h()).abs() < 0.01);
        assert!(a1 < 0.01);
    }

    #[test]
    fn spi_prev_rules() {
        // обычный старт: запоминаем текущее
        assert_eq!(prev_to_save(Some(1), None), Some(1));
        assert_eq!(prev_to_save(Some(0), None), Some(0));
        // ненулевое текущее всегда пользовательское (мы ставим только 0): устаревшее запомненное заменяем
        assert_eq!(prev_to_save(Some(1), Some(0)), Some(1));
        // 0 при запомненном значении: наш остаток после падения, запомненное не трогаем
        assert_eq!(prev_to_save(Some(0), Some(1)), None);
        // SPI не прочитался: ничего не пишем
        assert_eq!(prev_to_save(None, None), None);
        assert_eq!(prev_to_save(None, Some(1)), None);
    }

    #[test]
    fn qa27_dock_z_anchor_only_matches_own_visible_topmost_docks() {
        assert!(is_dock_anchor(true, true, true, "AquaShellDock"));
        assert!(!is_dock_anchor(false, true, true, "AquaShellDock"));
        assert!(!is_dock_anchor(true, false, true, "AquaShellDock"));
        assert!(!is_dock_anchor(true, true, false, "AquaShellDock"));
        assert!(!is_dock_anchor(true, true, true, "AquaShellGenie"));
    }

    #[test]
    #[ignore = "requires an externally prepared private AquaShellQA desktop"]
    fn qa27_private_genie_zorder() {
        crate::settings::tests::require_private_settings_desktop();
        unsafe extern "system" fn qa_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
            DefWindowProcW(hwnd, msg, wp, lp)
        }
        struct QaWindows(Vec<HWND>);
        impl Drop for QaWindows {
            fn drop(&mut self) {
                for hwnd in self.0.drain(..).rev() {
                    unsafe { let _ = DestroyWindow(hwnd); }
                }
            }
        }
        unsafe {
            let hinst: HINSTANCE = windows::Win32::System::LibraryLoader::GetModuleHandleW(None)
                .expect("QA module").into();
            let dock_class = w!("AquaShellDock");
            let overlay_class = w!("AquaShellQAGenieZOrder");
            for class in [dock_class, overlay_class] {
                let wc = WNDCLASSW { lpfnWndProc: Some(qa_proc), hInstance: hinst,
                    lpszClassName: class, ..Default::default() };
                assert_ne!(RegisterClassW(&wc), 0, "register fresh test-only class");
            }
            let mut windows = QaWindows(Vec::new());
            let mut make = |class: windows::core::PCWSTR, x: i32| {
                let h = CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    class, w!(""), WS_POPUP, x, 20, 100, 100,
                    None, None, Some(hinst), None).expect("QA window");
                windows.0.push(h);
                SetWindowPos(h, Some(HWND_TOPMOST), x, 20, 100, 100,
                    SWP_SHOWWINDOW | SWP_NOACTIVATE).expect("show QA window");
                assert!(IsWindowVisible(h).as_bool());
                h
            };
            let dock_a = make(dock_class, 10);
            let dock_b = make(dock_class, 40);
            let overlay = make(overlay_class, 20);
            // Before the actual animation entry, the independently raised overlay is highest.
            assert_eq!(genie_z_anchor(), dock_a);
            apply(overlay, vec![Deferred::Show((20, 20, 100, 100))]);
            let mut order = Vec::new();
            let mut next = GetTopWindow(None).ok();
            for _ in 0..2048 {
                let Some(hwnd) = next.filter(|h| !h.0.is_null()) else { break };
                order.push(hwnd);
                next = GetWindow(hwnd, GW_HWNDNEXT).ok();
            }
            let rank = |hwnd| order.iter().position(|h| *h == hwnd).expect("QA window in z-order");
            assert!(rank(dock_a) < rank(overlay), "first dock must be above Genie");
            assert!(rank(dock_b) < rank(overlay), "second dock must be above Genie");
            apply(overlay, vec![Deferred::Hide]);
            assert!(!IsWindowVisible(overlay).as_bool());
        }
    }

    #[test]
    fn overlay_styles() {
        let l = overlay_style(true).0;
        for f in [WS_EX_TOPMOST, WS_EX_TOOLWINDOW, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_LAYERED, WS_EX_TRANSPARENT] {
            assert_ne!(l & f.0, 0, "{f:?}");
        }
        let n = overlay_style(false).0;
        assert_eq!(n & (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0), 0);
        assert_ne!(n & WS_EX_NOACTIVATE.0, 0);
    }

    #[test]
    fn modes_parse() {
        assert_eq!(mode_from(None), Mode::Genie);
        assert_eq!(mode_from(Some("genie")), Mode::Genie);
        assert_eq!(mode_from(Some(" scale ")), Mode::Scale);
        assert_eq!(mode_from(Some("system")), Mode::System);
        assert_eq!(mode_from(Some("??")), Mode::Genie);
    }

    #[test]
    fn src_part_crops_invisible_borders() {
        let full = RECT { left: 93, top: 100, right: 907, bottom: 707 };
        let frame = RECT { left: 100, top: 100, right: 900, bottom: 700 };
        let r = src_part(full, frame, SIZE { cx: 814, cy: 607 }, 1.0);
        assert_eq!((r.left, r.top, r.right, r.bottom), (7, 0, 807, 600));
        // кадр DWM меньше ожидаемого: режем по нему
        let r = src_part(full, frame, SIZE { cx: 400, cy: 300 }, 1.0);
        assert_eq!((r.right, r.bottom), (400, 300));
        // окно без поддержки DPI на мониторе 150%: кадр DWM в логических пикселях, рамки тоже делятся на k
        let full = RECT { left: -1500, top: 90, right: -300, bottom: 990 };
        let frame = RECT { left: -1488, top: 90, right: -312, bottom: 978 };
        let sz = SIZE { cx: 800, cy: 600 };
        let k = pick_k(full.right - full.left, sz.cx, 1.5);
        assert_eq!(k, 1.5);
        let r = src_part(full, frame, sz, k);
        assert_eq!((r.left, r.top, r.right, r.bottom), (8, 0, 792, 592));
        let w = src_on_screen(full.left, full.top, r, k);
        assert_eq!((w.l, w.t, w.r, w.b), (-1488.0, 90.0, -312.0, 978.0));
        // DWM отдал экранный размер: остаётся 1
        assert_eq!(pick_k(1200, 1200, 1.5), 1.0);
        assert_eq!(pick_k(1200, 1199, 1.0), 1.0);
        assert_eq!(pick_k(960, 1200, 0.8), 0.8);
    }

    // ---------------- диафильм в PNG ----------------

    use windows::core::{Interface, GUID, HSTRING};
    use windows::Win32::Graphics::Direct2D::Common::*;
    use windows::Win32::Graphics::Direct2D::*;
    use windows::Win32::Graphics::Direct3D::*;
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Dxgi::Common::*;
    use windows::Win32::Graphics::Dxgi::*;
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::*;

    fn save_png(px: &[u8], w: u32, h: u32, path: &str) {
        unsafe {
            let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).expect("wic");
            let stream = wic.CreateStream().expect("stream");
            stream.InitializeFromFilename(&HSTRING::from(path), GENERIC_WRITE.0).expect("файл");
            let enc = wic.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null()).expect("png");
            enc.Initialize(&stream, WICBitmapEncoderNoCache).expect("enc init");
            let mut frame = None;
            let mut bag = None;
            enc.CreateNewFrame(&mut frame, &mut bag).expect("frame");
            let frame = frame.expect("frame");
            frame.Initialize(bag.as_ref()).expect("frame init");
            frame.SetSize(w, h).expect("size");
            let mut fmt: GUID = GUID_WICPixelFormat32bppBGRA;
            frame.SetPixelFormat(&mut fmt).expect("fmt");
            frame.WritePixels(h, w * 4, px).expect("write");
            frame.Commit().expect("commit");
            enc.Commit().expect("commit");
        }
    }

    /// Пробное «окно»: заголовок, градиент, сетка, круг.
    fn test_window(w: u32, h: u32) -> Vec<u8> {
        let mut px = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                let (fx, fy) = (x as f32 / w as f32, y as f32 / h as f32);
                let mut c = [40.0 + 180.0 * fx, 90.0 + 120.0 * fy, 230.0 - 150.0 * fx];
                if y < 22 {
                    c = [236.0, 236.0, 240.0];
                    for (k, col) in [[255.0, 95.0, 87.0], [254.0, 188.0, 46.0], [40.0, 200.0, 64.0]].iter().enumerate() {
                        let (cx, cy) = (14.0 + 18.0 * k as f32, 11.0);
                        if ((x as f32 - cx).powi(2) + (y as f32 - cy).powi(2)).sqrt() < 5.5 {
                            c = *col;
                        }
                    }
                } else if x % 24 == 0 || (y - 22) % 24 == 0 {
                    c = [255.0, 255.0, 255.0];
                }
                let d = ((fx - 0.5).powi(2) + (fy - 0.6).powi(2)).sqrt();
                if y >= 22 && (d - 0.2).abs() < 0.012 {
                    c = [20.0, 20.0, 20.0];
                }
                if x == 0 || y == 0 || x == w - 1 || y == h - 1 {
                    c = [70.0, 70.0, 70.0];
                }
                px[i] = c[2] as u8;
                px[i + 1] = c[1] as u8;
                px[i + 2] = c[0] as u8;
                px[i + 3] = 255;
            }
        }
        px
    }

    /// Запасной путь (полосы-миниатюры 3 px): кадры через D2D в текстуру, диафильм genie_strips.png.
    #[test]
    fn genie_strips_png() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let mut d3d: Option<ID3D11Device> = None;
            let levels = [D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_0];
            let mut r = D3D11CreateDevice(None::<&IDXGIAdapter>, D3D_DRIVER_TYPE_HARDWARE, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, Some(&levels), D3D11_SDK_VERSION, Some(&mut d3d), None, None);
            if r.is_err() {
                r = D3D11CreateDevice(None::<&IDXGIAdapter>, D3D_DRIVER_TYPE_WARP, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, Some(&levels), D3D11_SDK_VERSION, Some(&mut d3d), None, None);
            }
            r.expect("d3d");
            let d3d = d3d.expect("d3d");
            let dxgi: IDXGIDevice = d3d.cast().expect("dxgi");
            let fac: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).expect("d2d");
            let dev = fac.CreateDevice(&dxgi).expect("d2d dev");
            let dc = dev.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE).expect("dc");

            // один кадр: «экран» FW x FH, окно и значок в доке внизу
            const FW: u32 = 300;
            const FH: u32 = 330;
            const COLS: u32 = 8;
            let rows: [(Rf, Rf, Mode); 3] = [
                (Rf::new(30.0, 24.0, 270.0, 204.0), Rf::new(196.0, 282.0, 232.0, 318.0), Mode::Genie),
                (Rf::new(10.0, 30.0, 150.0, 140.0), Rf::new(226.0, 282.0, 262.0, 318.0), Mode::Genie),
                (Rf::new(30.0, 24.0, 270.0, 204.0), Rf::new(196.0, 282.0, 232.0, 318.0), Mode::Scale),
            ];
            let (iw, ih) = (FW * COLS, FH * rows.len() as u32);
            let pf = D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED };
            let props = |o: D2D1_BITMAP_OPTIONS| D2D1_BITMAP_PROPERTIES1 { pixelFormat: pf, dpiX: 96.0, dpiY: 96.0, bitmapOptions: o, colorContext: std::mem::ManuallyDrop::new(None) };
            let target = dc.CreateBitmap(D2D_SIZE_U { width: iw, height: ih }, None, 0, &props(D2D1_BITMAP_OPTIONS_TARGET)).expect("target");
            let (sw, sh) = (240u32, 180u32);
            let spx = test_window(sw, sh);
            let srcbmp = dc.CreateBitmap(D2D_SIZE_U { width: sw, height: sh }, Some(spx.as_ptr() as *const _), sw * 4, &props(D2D1_BITMAP_OPTIONS_NONE)).expect("src");
            let brush = dc.CreateSolidColorBrush(&D2D1_COLOR_F { r: 1.0, g: 1.0, b: 1.0, a: 1.0 }, None).expect("brush");
            dc.SetTarget(&target);
            dc.BeginDraw();
            dc.Clear(Some(&D2D1_COLOR_F { r: 0.13, g: 0.14, b: 0.17, a: 1.0 }));
            let src_rc = RECT { left: 0, top: 0, right: sw as i32, bottom: sh as i32 };
            for (row, (w0, i0, mode)) in rows.iter().enumerate() {
                for col in 0..COLS {
                    let p = col as f32 / (COLS - 1) as f32;
                    let (ox, oy) = ((col * FW) as f32, (row as u32 * FH) as f32);
                    let off = |r: Rf| Rf::new(r.l + ox, r.t + oy, r.r + ox, r.b + oy);
                    let (w, i) = (off(*w0), off(*i0));
                    // рамка кадра, док и значок
                    brush.SetColor(&D2D1_COLOR_F { r: 0.3, g: 0.32, b: 0.38, a: 1.0 });
                    dc.DrawRectangle(&D2D_RECT_F { left: ox + 0.5, top: oy + 0.5, right: ox + FW as f32 - 0.5, bottom: oy + FH as f32 - 0.5 }, &brush, 1.0, None);
                    let dock = D2D1_ROUNDED_RECT { rect: D2D_RECT_F { left: ox + 60.0, top: oy + 274.0, right: ox + 280.0, bottom: oy + 326.0 }, radiusX: 14.0, radiusY: 14.0 };
                    brush.SetColor(&D2D1_COLOR_F { r: 0.25, g: 0.26, b: 0.3, a: 1.0 });
                    dc.FillRoundedRectangle(&dock, &brush);
                    let ir = D2D1_ROUNDED_RECT { rect: D2D_RECT_F { left: i.l, top: i.t, right: i.r, bottom: i.b }, radiusX: 8.0, radiusY: 8.0 };
                    brush.SetColor(&D2D1_COLOR_F { r: 0.95, g: 0.55, b: 0.2, a: 1.0 });
                    dc.FillRoundedRectangle(&ir, &brush);
                    // полосы как у миниатюр DWM: целые края источника и приёмника
                    let mut parts: Vec<(RECT, RECT, f32)> = Vec::new();
                    match mode {
                        Mode::Scale => {
                            let (r, a) = scale_frame(w, i, p);
                            parts.push((src_rc, round_bands(&[r])[0], a));
                        }
                        _ => {
                            let n = strip_count(w.h());
                            let sp = splits_for(src_rc, n);
                            let b = genie_frame(w, i, p, &sp);
                            let rects: Vec<Rf> = b.iter().map(|x| x.0).collect();
                            for (k, rc) in round_bands(&rects).into_iter().enumerate() {
                                parts.push((band_src(src_rc, k, n), rc, b[k].1));
                            }
                        }
                    }
                    for (s, d, a) in parts {
                        if d.right <= d.left || d.bottom <= d.top || a <= 0.004 {
                            continue;
                        }
                        let dr = D2D_RECT_F { left: d.left as f32, top: d.top as f32, right: d.right as f32, bottom: d.bottom as f32 };
                        let sr = D2D_RECT_F { left: s.left as f32, top: s.top as f32, right: s.right as f32, bottom: s.bottom as f32 };
                        dc.DrawBitmap(&srcbmp, Some(&dr), a, D2D1_INTERPOLATION_MODE_LINEAR, Some(&sr), None);
                    }
                }
            }
            dc.EndDraw(None, None).expect("EndDraw");
            let cpu = dc.CreateBitmap(D2D_SIZE_U { width: iw, height: ih }, None, 0, &props(D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW)).expect("cpu");
            cpu.CopyFromBitmap(None, &target, None).expect("copy");
            let m = cpu.Map(D2D1_MAP_OPTIONS_READ).expect("map");
            let row = (iw * 4) as usize;
            let mut out = vec![0u8; row * ih as usize];
            for y in 0..ih as usize {
                let s = std::slice::from_raw_parts(m.bits.add(y * m.pitch as usize), row);
                out[y * row..(y + 1) * row].copy_from_slice(s);
            }
            cpu.Unmap().expect("unmap");
            let dir = std::env::var("GENIE_PNG_DIR").unwrap_or_else(|_| env!("CARGO_MANIFEST_DIR").to_string());
            let path = format!("{dir}\\genie_strips.png");
            save_png(&out, iw, ih, &path);
            println!("диафильм: {path}");
        }
    }

    // ---------------- сетка D3D ----------------

    #[test]
    fn rows_first_frame_is_window() {
        for (w, i) in [(win(), icon()), (Rf::new(0.0, 0.0, 1920.0, 1080.0), Rf::new(900.0, 1077.0, 912.0, 1080.0))] {
            let n = row_count(w.h());
            assert!((96..=160).contains(&n));
            let r = genie_rows(w, i, 0.0, n);
            assert_eq!(r.len(), n + 1);
            assert!((r[0].y - w.t).abs() < 1e-3 && (r[n].y - w.b).abs() < 1e-3);
            for x in &r {
                assert!((x.l - w.l).abs() < 1e-3 && (x.r - w.r).abs() < 1e-3 && x.a == 1.0, "{x:?}");
            }
        }
    }

    #[test]
    fn rows_monotonic_and_converge() {
        for (w, i) in [(win(), icon()), (Rf::new(1360.0, -105.0, 2640.0, 919.0), Rf::new(1900.0, 860.0, 1950.0, 910.0)), (win(), Rf::new(700.0, 1436.0, 712.0, 1440.0))] {
            for step in 0..=60 {
                let p = step as f32 / 60.0;
                let r = genie_rows(w, i, p, 128);
                for k in 0..r.len() - 1 {
                    assert!(r[k].y <= r[k + 1].y + 1e-3, "p {p} k {k}");
                    assert!(r[k].v < r[k + 1].v);
                }
                for x in &r {
                    assert!(x.y.is_finite() && x.l.is_finite() && x.r.is_finite() && x.r >= x.l - 1e-3 && (0.0..=1.0).contains(&x.a));
                }
                // кадр в пределах области поверхности (вместе с тенью и растушёвкой)
                let b = anim_bounds(w, i);
                let mut v = Vec::new();
                build_mesh(&r, [0.0, 0.0, 1.0, 1.0], SHADOW_F, 0.0, SHADOW_DY, 0.3, &mut v);
                build_mesh(&r, [0.0, 0.0, 1.0, 1.0], EDGE_F, 0.0, 0.0, 1.0, &mut v);
                for x in &v {
                    assert!(x.x >= b.l && x.x <= b.r && x.y >= b.t && x.y <= b.b, "p {p}: {x:?} вне {b:?}");
                }
            }
            let end = genie_rows(w, i, 1.0, 128);
            for x in &end {
                assert!(x.a < 0.01);
                assert!(x.l >= i.l - 0.5 && x.r <= i.r + 0.5 && x.y >= i.t - 0.5 && x.y <= i.b + 0.5, "{x:?}");
            }
        }
        // по пути: верх широкий и наверху, низ узкий и уже в значке
        let m = genie_rows(win(), icon(), 0.45, 128);
        assert!(m[128].r - m[128].l < (m[0].r - m[0].l) * 0.5);
        assert!(m[128].y > icon().t && m[0].y < icon().t - 300.0);
    }

    #[test]
    fn mesh_has_smooth_fringe() {
        let rows = genie_rows(win(), icon(), 0.3, 100);
        let mut v = Vec::new();
        build_mesh(&rows, [0.1, 0.0, 0.9, 1.0], 1.0, 0.0, 0.0, 1.0, &mut v);
        assert_eq!(v.len() % 3, 0);
        // на пару строк 3 полосы по 2 треугольника; ряды растушёвки сверху и снизу без пустых квадов по краям
        assert!(v.len() <= (rows.len() + 1) * 18);
        assert!(v.len() >= (rows.len() - 1) * 18);
        // внешние вершины прозрачные, uv в пределах части кадра
        assert!(v.iter().any(|x| x.a == 0.0) && v.iter().any(|x| x.a == 1.0));
        for x in &v {
            assert!((0.1..=0.9).contains(&x.u) && (0.0..=1.0).contains(&x.v));
        }
        // «Масштаб»: прямоугольник с растушёвкой
        let s = scale_rows(win(), icon(), 0.5);
        let mut v2 = Vec::new();
        build_mesh(&s, [0.0, 0.0, 1.0, 1.0], 1.0, 0.0, 0.0, 1.0, &mut v2);
        assert_eq!(v2.len(), 3 * 18);
    }

    #[test]
    fn strips_budget() {
        assert_eq!(strip_count(100.0), 64);
        assert_eq!(strip_count(600.0), 200);
        assert_eq!(strip_count(1400.0), 256);
    }

    /// Окно с прозрачной серединой (как «Слюда» без фона) и скруглением: подложка и маска углов.
    fn render_frames(path: &str, iw: u32, ih: u32, scenes: &[(Rf, Rf, Mode, f32, bool, Rf)], tex: (u32, u32)) {
        use crate::genie_capture::shot_from_pixels;
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let (d3d, ctx) = crate::gfx::shared_device().expect("d3d");
            let (tw, th) = tex;
            let mut px = test_window(tw, th);
            // прозрачная полоса посередине: там должна быть видна подложка
            for y in th / 2..th / 2 + 12 {
                for x in 0..tw {
                    let i = ((y * tw + x) * 4) as usize;
                    px[i..i + 4].copy_from_slice(&[0, 0, 0, 0]);
                }
            }
            let shot = shot_from_pixels(&d3d, &ctx, &px, tw, th).expect("shot");
            let mut pipe = Pipe::new(d3d.clone(), ctx.clone()).expect("pipe");
            let desc = D3D11_TEXTURE2D_DESC {
                Width: iw,
                Height: ih,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut target: Option<ID3D11Texture2D> = None;
            d3d.CreateTexture2D(&desc, None, Some(&mut target)).expect("target");
            let target = target.unwrap();
            let mut rtv: Option<ID3D11RenderTargetView> = None;
            d3d.CreateRenderTargetView(&target, None, Some(&mut rtv)).expect("rtv");
            let rtv = rtv.unwrap();
            let mut verts = Vec::new();
            let mut cmds = Vec::new();
            let solid = |verts: &mut Vec<Vtx>, cmds: &mut Vec<Cmd>, r: Rf, c: [f32; 3]| {
                let first = verts.len() as u32;
                rect_quads(&[(RECT { left: r.l as i32, top: r.t as i32, right: r.r as i32, bottom: r.b as i32 }, 1.0)], verts);
                cmds.push(Cmd { srv: None, first, count: verts.len() as u32 - first, mode: MODE_SOLID, uvr: [0.0; 4], srcpx: [1.0, 1.0], radius: 0.0, back: [c[0], c[1], c[2], 1.0] });
            };
            solid(&mut verts, &mut cmds, Rf::new(0.0, 0.0, iw as f32, ih as f32), [0.13, 0.14, 0.17]);
            let t0 = Instant::now();
            for (w, i, mode, p, dark, dock) in scenes {
                // док и значок под кадром
                solid(&mut verts, &mut cmds, *dock, [0.25, 0.26, 0.3]);
                solid(&mut verts, &mut cmds, *i, [0.95, 0.55, 0.2]);
                let a = Anim {
                    hwnd: 0,
                    pid: 0,
                    mode: *mode,
                    win: *w,
                    src: RECT { left: 0, top: 0, right: tw as i32, bottom: th as i32 },
                    sz: SIZE { cx: tw as i32, cy: th as i32 },
                    icon: *i,
                    from_top: false,
                    visible_restore: false,
                    from: 0.0,
                    to: 1.0,
                    t0: Instant::now(),
                    dur: 0.5,
                    thumbs: Vec::new(),
                    splits: Vec::new(),
                    last: Vec::new(),
                    phase: Phase::Running,
                    dark: *dark,
                    radius: 8.0,
                    source: Src::Strips,
                    mesh_presented: false,
                    live: None,
                };
                let rows = match mode {
                    Mode::Scale => scale_rows(*w, *i, *p),
                    _ => genie_rows(*w, *i, *p, row_count(w.h())),
                };
                let back = if *dark { 0x20 as f32 / 255.0 } else { 0xF3 as f32 / 255.0 };
                tex_cmds(&rows, &a, &shot, *p, back, &mut verts, &mut cmds);
            }
            let build = t0.elapsed();
            let t1 = Instant::now();
            pipe.render(&rtv, iw, ih, (0.0, 0.0), &verts, &cmds).expect("render");
            ctx.Flush();
            let st_desc = D3D11_TEXTURE2D_DESC { Usage: D3D11_USAGE_STAGING, BindFlags: 0, CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32, ..desc };
            let mut st: Option<ID3D11Texture2D> = None;
            d3d.CreateTexture2D(&st_desc, None, Some(&mut st)).expect("staging");
            let st = st.unwrap();
            ctx.CopyResource(&st, &target);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).expect("map");
            let gpu = t1.elapsed();
            let row = (iw * 4) as usize;
            let mut out = vec![0u8; row * ih as usize];
            for y in 0..ih as usize {
                let s = std::slice::from_raw_parts((m.pData as *const u8).add(y * m.RowPitch as usize), row);
                out[y * row..(y + 1) * row].copy_from_slice(s);
            }
            ctx.Unmap(&st, 0);
            println!("{} кадров: сетка {:?}, рисование и чтение {:?}, вершин {}", scenes.len(), build, gpu, verts.len());
            // фон непрозрачный: картинка целиком закрашена
            assert!(out.chunks(4).all(|p| p[3] == 255));
            save_png(&out, iw, ih, path);
            println!("кадры: {path}");
        }
    }

    fn png_dir() -> String {
        std::env::var("GENIE_PNG_DIR").unwrap_or_else(|_| env!("CARGO_MANIFEST_DIR").to_string())
    }

    /// Диафильм сетки: 8 кадров в ряд; джинн большого окна, маленького окна (светлая тема), разворачивание
    /// на втором экране (значок ниже, другой край), «Масштаб». Рендер в текстуру, на экран ничего.
    #[test]
    fn genie_mesh_png() {
        const FW: f32 = 300.0;
        const FH: f32 = 330.0;
        const COLS: usize = 8;
        let rows: [(Rf, Rf, Mode, bool, bool); 4] = [
            (Rf::new(30.0, 24.0, 270.0, 204.0), Rf::new(196.0, 282.0, 232.0, 318.0), Mode::Genie, true, false),
            (Rf::new(10.0, 30.0, 150.0, 140.0), Rf::new(226.0, 282.0, 262.0, 318.0), Mode::Genie, false, false),
            (Rf::new(40.0, 10.0, 290.0, 230.0), Rf::new(40.0, 282.0, 76.0, 318.0), Mode::Genie, true, true),
            (Rf::new(30.0, 24.0, 270.0, 204.0), Rf::new(196.0, 282.0, 232.0, 318.0), Mode::Scale, true, false),
        ];
        let mut scenes = Vec::new();
        for (r, (w0, i0, mode, dark, back)) in rows.iter().enumerate() {
            for c in 0..COLS {
                let mut p = c as f32 / (COLS - 1) as f32;
                if *back {
                    p = 1.0 - p;
                }
                let (ox, oy) = (c as f32 * FW, r as f32 * FH);
                let off = |q: Rf| Rf::new(q.l + ox, q.t + oy, q.r + ox, q.b + oy);
                let dock = Rf::new(ox + 20.0, i0.t + oy - 8.0, ox + FW - 20.0, i0.b + oy + 8.0);
                scenes.push((off(*w0), off(*i0), *mode, p, *dark, dock));
            }
        }
        render_frames(&format!("{}\\genie_mesh.png", png_dir()), (FW as usize * COLS) as u32, (FH as usize * rows.len()) as u32, &scenes, (240, 180));
    }

    /// Крупный кадр 1:1 (окно 640x420, середина пути): видно, что края гладкие, полос нет.
    #[test]
    fn genie_mesh_big_png() {
        let w = Rf::new(40.0, 30.0, 680.0, 450.0);
        let i = Rf::new(560.0, 640.0, 616.0, 696.0);
        let scenes: Vec<_> = [0.18f32, 0.32, 0.5].iter().enumerate().map(|(k, p)| {
            let ox = k as f32 * 720.0;
            (Rf::new(w.l + ox, w.t, w.r + ox, w.b), Rf::new(i.l + ox, i.t, i.r + ox, i.b), Mode::Genie, *p, true, Rf::new(ox + 300.0, i.t - 8.0, ox + 700.0, i.b + 8.0))
        }).collect();
        render_frames(&format!("{}\\genie_mesh_big.png", png_dir()), 2160, 720, &scenes, (640, 420));
    }

    /// Захват последнего кадра свёрнутого окна (настоящего, из EnumWindows): время и размер. На экране
    /// ничего: станция за экраном и спрятана DWMWA_CLOAK. Нет свёрнутых окон: тест ничего не делает.
    #[test]
    #[ignore]
    fn grab_minimized_window() {
        unsafe extern "system" fn cb(h: HWND, l: LPARAM) -> BOOL {
            let v = &mut *(l.0 as *mut Vec<HWND>);
            if IsIconic(h).as_bool() && IsWindowVisible(h).as_bool() && GetWindowLongW(h, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 == 0 {
                v.push(h);
            }
            BOOL(1)
        }
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let mut v: Vec<HWND> = Vec::new();
            let _ = EnumWindows(Some(cb), LPARAM(&mut v as *mut _ as isize));
            let (d3d, ctx) = crate::gfx::shared_device().expect("d3d");
            for h in v.into_iter().take(4) {
                let t0 = Instant::now();
                let mut g = match Grab::start(h.0 as isize, &d3d) {
                    Ok(g) => g,
                    Err(e) => {
                        println!("{h:?}: захват не начался: {e}");
                        continue;
                    }
                };
                let setup = t0.elapsed();
                let mut got = None;
                while t0.elapsed().as_secs_f32() < 0.5 {
                    if let Some(s) = g.poll(&d3d, &ctx) {
                        got = Some(s);
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                match got {
                    Some(s) => println!("{h:?}: поток интерфейса {:?}, кадр через {:?}, {}x{}, текстура с мипами {:.1} МБ", setup, t0.elapsed(), s.w, s.h, s.w as f32 * s.h as f32 * 4.0 * 1.334 / 1048576.0),
                    None => println!("{h:?}: кадра нет за 500 мс"),
                }
            }
        }
    }

    unsafe fn query_done(ctx: &ID3D11DeviceContext, q: &ID3D11Query) -> bool {
        let mut done: BOOL = BOOL(0);
        ctx.GetData(q, Some(&mut done as *mut BOOL as *mut c_void), 4, 0).is_ok() && done.as_bool()
    }

    /// Стоимость кадра сетки на поверхности 1400x800 (окно 1360x704 летит в док): CPU на сборку и отправку,
    /// и полное время до готовности GPU (запрос события).
    #[test]
    fn mesh_frame_cost() {
        use crate::genie_capture::shot_from_pixels;
        unsafe {
            let (d3d, ctx) = crate::gfx::shared_device().expect("d3d");
            let (tw, th) = (1360u32, 704u32);
            let px = test_window(tw, th);
            let shot = shot_from_pixels(&d3d, &ctx, &px, tw, th).expect("shot");
            let mut pipe = Pipe::new(d3d.clone(), ctx.clone()).expect("pipe");
            let (iw, ih) = (1400u32, 800u32);
            let desc = D3D11_TEXTURE2D_DESC { Width: iw, Height: ih, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_B8G8R8A8_UNORM, SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32, CPUAccessFlags: 0, MiscFlags: 0 };
            let mut target: Option<ID3D11Texture2D> = None;
            d3d.CreateTexture2D(&desc, None, Some(&mut target)).expect("target");
            let mut rtv: Option<ID3D11RenderTargetView> = None;
            d3d.CreateRenderTargetView(target.as_ref().unwrap(), None, Some(&mut rtv)).expect("rtv");
            let rtv = rtv.unwrap();
            let qd = D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 };
            let mut q: Option<ID3D11Query> = None;
            d3d.CreateQuery(&qd, Some(&mut q)).expect("query");
            let q = q.unwrap();
            let w = Rf::new(20.0, 10.0, 1380.0, 714.0);
            let i = Rf::new(700.0, 736.0, 756.0, 792.0);
            let a = Anim { hwnd: 0, pid: 0, mode: Mode::Genie, win: w, src: RECT { left: 0, top: 0, right: tw as i32, bottom: th as i32 }, sz: SIZE { cx: tw as i32, cy: th as i32 }, icon: i, from_top: false, visible_restore: false, from: 0.0, to: 1.0, t0: Instant::now(), dur: 0.5, thumbs: Vec::new(), splits: Vec::new(), last: Vec::new(), phase: Phase::Running, dark: true, radius: 8.0, source: Src::Strips, mesh_presented: false, live: None };
            let (mut cpu, mut total) = (std::time::Duration::ZERO, std::time::Duration::ZERO);
            let n = 60;
            for f in 0..n {
                let t0 = Instant::now();
                let p = f as f32 / (n - 1) as f32;
                let rows = genie_rows(w, i, p, row_count(w.h()));
                let (mut verts, mut cmds) = (Vec::new(), Vec::new());
                tex_cmds(&rows, &a, &shot, p, 0.125, &mut verts, &mut cmds);
                pipe.render(&rtv, iw, ih, (0.0, 0.0), &verts, &cmds).expect("render");
                ctx.End(&q);
                ctx.Flush();
                cpu += t0.elapsed();
                while ctx.GetData(&q, None, 0, 0).is_err() || !query_done(&ctx, &q) {
                    std::hint::spin_loop();
                }
                total += t0.elapsed();
            }
            println!("кадр сетки: CPU {:?}, до готовности GPU {:?} (в среднем за {n} кадров)", cpu / n, total / n);
            assert!(cpu / n < std::time::Duration::from_millis(4));
        }
    }

    /// Поверхность на окне-приёмнике (скрытом: на экране ничего): создание заранее, swapchain по области
    /// анимации на втором экране (отрицательный Y), в покое отпущен. Время каждого шага в выводе.
    #[test]
    fn surface_lifecycle() {
        unsafe {
            let hinst: HINSTANCE = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).unwrap().into();
            let ov = create_overlay_with(hinst, true).expect("окно");
            let (d3d, ctx) = crate::gfx::shared_device().expect("d3d");
            let t0 = Instant::now();
            let mut surf = Surface::new(ov, &d3d).expect("surface");
            let t_new = t0.elapsed();
            let mut pipe = Pipe::new(d3d.clone(), ctx).expect("pipe");
            // окно на втором экране: x 1360..2640, y -105..919; окно-приёмник с левого верхнего угла (0, -105)
            let place = (0, -105);
            let w = Rf::new(1400.0, -60.0, 2200.0, 560.0);
            let i = Rf::new(1900.0, 860.0, 1950.0, 910.0);
            let b = anim_bounds(w, i);
            let area = RECT { left: b.l as i32 - place.0, top: b.t as i32 - place.1, right: b.r as i32 - place.0, bottom: b.b as i32 - place.1 };
            let t1 = Instant::now();
            let (rtv, r) = surf.ensure(&d3d, area).expect("swap");
            let t_swap = t1.elapsed();
            assert!(surf.has_swap());
            let rows = genie_rows(w, i, 0.3, 128);
            let mut v = Vec::new();
            build_mesh(&rows, [0.0, 0.0, 1.0, 1.0], 1.0, 0.0, 0.0, 1.0, &mut v);
            let cmds = [Cmd { srv: None, first: 0, count: v.len() as u32, mode: MODE_SHADOW, uvr: [0.0, 0.0, 1.0, 1.0], srcpx: [1.0, 1.0], radius: 0.0, back: [0.0; 4] }];
            let t2 = Instant::now();
            pipe.render(&rtv, (r.right - r.left) as u32, (r.bottom - r.top) as u32, ((r.left + place.0) as f32, (r.top + place.1) as f32), &v, &cmds).expect("render");
            surf.present().expect("показ кадра");
            let t_draw = t2.elapsed();
            // та же область: поверхность не пересоздаётся
            let (_, r2) = surf.ensure(&d3d, area).expect("swap");
            assert_eq!((r.left, r.top, r.right, r.bottom), (r2.left, r2.top, r2.right, r2.bottom));
            surf.release();
            pipe.release();
            assert!(!surf.has_swap());
            println!("поверхность: создание {t_new:?}, swapchain {}x{} {t_swap:?}, первый кадр {t_draw:?}", r.right - r.left, r.bottom - r.top);
            drop(surf);
            let _ = DestroyWindow(ov);
        }
    }
}
