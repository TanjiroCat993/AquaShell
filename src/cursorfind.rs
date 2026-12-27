//! «Встряхни мышь, чтобы найти курсор», как в macOS: при быстром мотании мыши курсор плавно
//! вырастает до 4x и после остановки так же плавно возвращается.
//!
//! Рисуется КУРСОР ПОЛЬЗОВАТЕЛЯ: файл схемы Arrow из HKCU\Control Panel\Cursors загружается в большом
//! размере (до 256 px), переводится в премультиплицированный BGRA и при показе масштабируется
//! бикубикой/усреднением. Если схема системная (пусто или маленький файл из %SystemRoot%\cursors),
//! рисуется векторная стрелка: расстояние до многоугольника даёт сглаженный край без пикселей.
//! Слоёное окно двигается SetWindowPos без перерисовки; перерисовка только при смене размера.
//! Настоящая стрелка на время показа заменяется прозрачной через SetSystemCursor, а возвращается
//! одним SPI_SETCURSORS в конце показа (в том числе при панике и выходе).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::WindowsAndMessaging::*;

const WINDOW_MS: u64 = 600;
const MIN_REVERSALS: u32 = 4;
const MIN_PATH_PX: f32 = 600.0;
/// Разворот считается, только если с последнего крайнего положения прошли хотя бы столько пикселей (на 100% DPI).
const HYSTERESIS_PX: f32 = 12.0;
const MAX_SCALE: f32 = 4.0;
const RELEASE_MS: u64 = 250;

static SHUTDOWN: AtomicBool = AtomicBool::new(false);
static DIAGNOSTIC_ENABLED: AtomicBool = AtomicBool::new(false);
static CURSOR_HIDDEN: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug)]
pub struct Sample {
    pub t_ms: u64,
    pub x: i32,
    pub y: i32,
}

/// Чистый детектор: по точкам (время, x, y) за последние ~600 мс говорит, трясут ли мышь.
/// `dpi_scale` масштабирует порог пути и гистерезис.
pub fn shake_detected(points: &[Sample], dpi_scale: f32) -> bool {
    let Some(last) = points.last() else { return false };
    let from = last.t_ms.saturating_sub(WINDOW_MS);
    let pts: Vec<&Sample> = points.iter().filter(|p| p.t_ms >= from).collect();
    if pts.len() < 4 {
        return false;
    }
    let mut path = 0.0f32;
    for pair in pts.windows(2) {
        let dx = (pair[1].x - pair[0].x) as f32;
        let dy = (pair[1].y - pair[0].y) as f32;
        path += (dx * dx + dy * dy).sqrt();
    }
    if path < MIN_PATH_PX * dpi_scale {
        return false;
    }
    let hyst = HYSTERESIS_PX * dpi_scale;
    let mut dir = 0i32;
    let mut ext = pts[0].x as f32;
    let mut reversals = 0u32;
    for p in &pts[1..] {
        let x = p.x as f32;
        match dir {
            0 => {
                if x - ext >= hyst {
                    dir = 1;
                    ext = x;
                } else if ext - x >= hyst {
                    dir = -1;
                    ext = x;
                }
            }
            1 => {
                if x > ext {
                    ext = x;
                } else if ext - x >= hyst {
                    dir = -1;
                    ext = x;
                    reversals += 1;
                }
            }
            _ => {
                if x < ext {
                    ext = x;
                } else if x - ext >= hyst {
                    dir = 1;
                    ext = x;
                    reversals += 1;
                }
            }
        }
    }
    reversals >= MIN_REVERSALS
}

// ---------- векторная стрелка ----------

/// Стрелка Windows в «единицах» (1 единица = 1 пиксель при масштабе 1x), остриё в (0, 0).
const ARROW: [(f32, f32); 7] = [
    (0.0, 0.0),
    (0.0, 16.5),
    (3.9, 12.9),
    (6.6, 19.4),
    (9.3, 18.3),
    (6.7, 12.0),
    (11.8, 12.0),
];
/// Половина толщины чёрной обводки.
const HALF_STROKE: f32 = 0.9;
/// Поля битмапа слева и сверху в единицах (под тень).
const MARGIN_U: f32 = 4.0;
const SHADOW_DX: f32 = 1.0;
const SHADOW_DY: f32 = 1.7;
const SHADOW_BLUR: f32 = 3.2;

fn signed_distance(poly: &[(f32, f32)], px: f32, py: f32) -> f32 {
    let n = poly.len();
    let mut d2 = f32::MAX;
    let mut inside = false;
    let mut j = n - 1;
    for i in 0..n {
        let (ax, ay) = poly[i];
        let (bx, by) = poly[j];
        let (ex, ey) = (bx - ax, by - ay);
        let (wx, wy) = (px - ax, py - ay);
        let t = ((wx * ex + wy * ey) / (ex * ex + ey * ey)).clamp(0.0, 1.0);
        let (qx, qy) = (wx - ex * t, wy - ey * t);
        d2 = d2.min(qx * qx + qy * qy);
        if (ay > py) != (by > py) && px < ax + (py - ay) / (by - ay) * (bx - ax) {
            inside = !inside;
        }
        j = i;
    }
    let d = d2.sqrt();
    if inside {
        -d
    } else {
        d
    }
}

fn arrow_points(dx: f32, dy: f32) -> [(f32, f32); 7] {
    let mut out = ARROW;
    for p in out.iter_mut() {
        p.0 += HALF_STROKE + dx;
        p.1 += HALF_STROKE + dy;
    }
    out
}

/// Размер битмапа в пикселях для максимального масштаба `smax` (с запасом под тень).
fn bitmap_size(smax: f32) -> (i32, i32) {
    let w = ((MARGIN_U + 11.8 + 2.0 * HALF_STROKE + SHADOW_DX + SHADOW_BLUR + 1.0) * smax).ceil() as i32;
    let h = ((MARGIN_U + 19.4 + 2.0 * HALF_STROKE + SHADOW_DY + SHADOW_BLUR + 1.0) * smax).ceil() as i32;
    (w, h)
}

/// Рисует стрелку масштаба `s` в премультиплицированный BGRA; остриё в (margin, margin).
fn render_arrow(pixels: &mut [u32], w: i32, h: i32, s: f32) {
    pixels.fill(0);
    let margin = MARGIN_U * s;
    let body = arrow_points(0.0, 0.0);
    let shadow = arrow_points(SHADOW_DX, SHADOW_DY);
    let inv = 1.0 / s;
    // область, где вообще что-то может быть нарисовано
    let x_end = (margin + (11.8 + 2.0 * HALF_STROKE + SHADOW_DX + SHADOW_BLUR + 1.0) * s).ceil().min(w as f32) as i32;
    let y_end = (margin + (19.4 + 2.0 * HALF_STROKE + SHADOW_DY + SHADOW_BLUR + 1.0) * s).ceil().min(h as f32) as i32;
    for py in 0..y_end {
        let uy = (py as f32 + 0.5 - margin) * inv;
        for px in 0..x_end {
            let ux = (px as f32 + 0.5 - margin) * inv;
            let d = signed_distance(&body, ux, uy);
            // тень: мягкий спад от края сдвинутой стрелки
            let ds = signed_distance(&shadow, ux, uy);
            let sh = if ds >= SHADOW_BLUR { 0.0 } else { (1.0 - (ds + 1.0).max(0.0) / (SHADOW_BLUR - 1.0)).clamp(0.0, 1.0) };
            let a_shadow = 0.38 * sh * sh;
            let aa = s; // единиц на пиксель = 1/s, ширина сглаживания в единицах
            let cov_black = (0.5 - (d.abs() - HALF_STROKE) * aa).clamp(0.0, 1.0);
            let cov_white = (0.5 - (d + HALF_STROKE) * aa).clamp(0.0, 1.0);
            // тень, поверх чёрная обводка, поверх белая заливка (премультиплицированно, чёрный = 0)
            let mut a = a_shadow;
            let mut c = 0.0f32;
            a = cov_black + a * (1.0 - cov_black);
            c *= 1.0 - cov_black;
            a = cov_white + a * (1.0 - cov_white);
            c = cov_white + c * (1.0 - cov_white);
            let av = (a * 255.0 + 0.5) as u32;
            let cv = (c * 255.0 + 0.5) as u32;
            pixels[(py * w + px) as usize] = (av << 24) | (cv << 16) | (cv << 8) | cv;
        }
    }
}

// ---------- картинка курсора пользователя ----------

/// Кадр курсора: премультиплицированный 0xAARRGGBB, горячая точка в пикселях кадра.
#[derive(Clone)]
struct CursorImage {
    w: i32,
    h: i32,
    hot_x: i32,
    hot_y: i32,
    px: Vec<u32>,
}

/// Чем рисуем увеличенный курсор: своей векторной стрелкой или картинкой курсора пользователя.
enum Look {
    Vector,
    Image(CursorImage),
}

/// Текущая схема: путь из реестра и то, что из него получилось.
struct Skin {
    /// Значение Arrow из реестра (без раскрытия); None, пока не читали.
    raw: Option<String>,
    look: Look,
    /// Файл указан, но загрузить его не удалось: на показе берём кадр живого курсора.
    load_failed: bool,
}

/// Раскрывает %ПЕРЕМЕННЫЕ% окружения; неизвестные оставляет как есть.
fn expand_env(s: &str, lookup: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('%') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        match after.find('%') {
            Some(j) if j > 0 => {
                let name = &after[..j];
                match lookup(name) {
                    Some(v) => out.push_str(&v),
                    None => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[j + 1..];
            }
            _ => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Стандартная стрелка Windows (aero_arrow и т.п. прямо в %SystemRoot%\Cursors): там кадры маленькие, векторная стрелка чище.
/// Свои схемы пользователи тоже кладут в %SystemRoot%\Cursors, но в подпапку (например MyScheme\pointer.cur): это не системный курсор.
fn is_system_cursor_path(path: &str, windir: &str) -> bool {
    let norm = |s: &str| s.to_lowercase().replace('/', "\\");
    let p = norm(path);
    let w = norm(windir.trim_end_matches(['\\', '/']));
    if w.is_empty() {
        return false;
    }
    let Some(rest) = p.strip_prefix(&format!("{w}\\cursors\\")) else { return false };
    !rest.contains('\\') && (rest.starts_with("aero_") || rest.starts_with("arrow_"))
}

fn u16_at(b: &[u8], i: usize) -> Option<u32> {
    Some(u16::from_le_bytes([*b.get(i)?, *b.get(i + 1)?]) as u32)
}

fn u32_at(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_le_bytes([*b.get(i)?, *b.get(i + 1)?, *b.get(i + 2)?, *b.get(i + 3)?]))
}

/// Самая большая сторона кадра в .cur (ICONDIR) или в первом кадре .ani (RIFF ACON).
fn cursor_file_max_frame(b: &[u8]) -> Option<u32> {
    if b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"ACON" {
        let mut i = 12usize;
        while i + 8 <= b.len() {
            let id = &b[i..i + 4];
            let size = u32_at(b, i + 4)? as usize;
            let data = i + 8;
            if id == b"LIST" {
                i = data + 4; // внутрь списка (пропуск типа 'fram')
                continue;
            }
            if id == b"icon" {
                return cursor_file_max_frame(b.get(data..(data + size).min(b.len()))?);
            }
            i = data + size + (size & 1);
        }
        return None;
    }
    if u16_at(b, 0)? != 0 || !matches!(u16_at(b, 2)?, 1 | 2) {
        return None;
    }
    let count = u16_at(b, 4)? as usize;
    let mut best = 0u32;
    for n in 0..count.min(64) {
        let e = 6 + n * 16;
        let w = *b.get(e)? as u32;
        let h = *b.get(e + 1)? as u32;
        let (w, h) = (if w == 0 { 256 } else { w }, if h == 0 { 256 } else { h });
        best = best.max(w.max(h));
    }
    (best > 0).then_some(best)
}

fn premultiply(argb: u32) -> u32 {
    let a = argb >> 24;
    if a == 255 {
        return argb;
    }
    if a == 0 {
        return 0;
    }
    let m = |c: u32| (c * a + 127) / 255;
    (a << 24) | (m((argb >> 16) & 255) << 16) | (m((argb >> 8) & 255) << 8) | m(argb & 255)
}

/// Собирает премультиплицированные пиксели из того, что отдаёт GetDIBits.
/// `color`: цветной кадр (0xAARRGGBB); если альфы нет вовсе, прозрачность берётся из маски
/// (белый пиксель маски = прозрачно). `color = None`: монохромный курсор, `mask` состоит из
/// плоскости AND (w*h) и плоскости XOR (ещё w*h).
fn compose_cursor(color: Option<&[u32]>, mask: &[u32], w: usize, h: usize) -> Vec<u32> {
    let n = w * h;
    match color {
        Some(c) => {
            let has_alpha = c.iter().take(n).any(|p| p >> 24 != 0);
            (0..n)
                .map(|i| {
                    if has_alpha {
                        premultiply(c[i])
                    } else if mask.get(i).map(|m| m & 0xFF_FFFF != 0).unwrap_or(false) {
                        0
                    } else {
                        0xFF00_0000 | (c[i] & 0xFF_FFFF)
                    }
                })
                .collect()
        }
        None => (0..n)
            .map(|i| {
                let and = mask.get(i).map(|m| m & 0xFF_FFFF != 0).unwrap_or(true);
                let xor = mask.get(n + i).map(|m| m & 0xFF_FFFF != 0).unwrap_or(false);
                match (and, xor) {
                    (true, false) => 0,
                    (false, true) => 0xFFFF_FFFF,
                    _ => 0xFF00_0000,
                }
            })
            .collect(),
    }
}

/// Размер показа в пикселях: ширина = базовая ширина курсора * масштаб, высота по пропорциям кадра.
fn display_dims(src_w: i32, src_h: i32, base_px: i32, scale: f32) -> (i32, i32) {
    let dw = ((base_px as f32 * scale).round() as i32).max(1);
    let dh = ((dw as f32 * src_h as f32 / src_w.max(1) as f32).round() as i32).max(1);
    (dw, dh)
}

/// Горячая точка после масштабирования кадра из `src_n` в `dst_n` пикселей по этой оси.
fn scaled_hotspot(hot: i32, src_n: i32, dst_n: i32) -> i32 {
    (((hot as f32 + 0.5) * dst_n as f32 / src_n.max(1) as f32) - 0.5).round().max(0.0) as i32
}

fn catmull_rom(x: f32) -> f32 {
    let x = x.abs();
    if x < 1.0 {
        1.5 * x * x * x - 2.5 * x * x + 1.0
    } else if x < 2.0 {
        -0.5 * x * x * x + 2.5 * x * x - 4.0 * x + 2.0
    } else {
        0.0
    }
}

/// Для каждого пикселя результата: список (индекс источника, вес). При уменьшении ядро растягивается
/// на коэффициент уменьшения, то есть выходит честное усреднение без «лесенки».
fn resample_weights(src_n: usize, dst_n: usize) -> Vec<Vec<(usize, f32)>> {
    let scale = src_n as f32 / dst_n as f32;
    let fs = scale.max(1.0);
    let support = 2.0 * fs;
    (0..dst_n)
        .map(|d| {
            let center = (d as f32 + 0.5) * scale;
            let lo = (center - support).floor() as i32;
            let hi = (center + support).ceil() as i32;
            let mut v: Vec<(usize, f32)> = Vec::new();
            let mut sum = 0.0f32;
            for i in lo..=hi {
                let wgt = catmull_rom((i as f32 + 0.5 - center) / fs);
                if wgt == 0.0 {
                    continue;
                }
                v.push((i.clamp(0, src_n as i32 - 1) as usize, wgt));
                sum += wgt;
            }
            if sum.abs() > 1e-6 {
                for e in v.iter_mut() {
                    e.1 /= sum;
                }
            }
            v
        })
        .collect()
}

/// Качественное масштабирование премультиплицированного 0xAARRGGBB (бикубика Catmull-Rom при
/// увеличении, усреднение при уменьшении). Результат тоже премультиплицированный.
fn resample(src: &[u32], sw: usize, sh: usize, dw: usize, dh: usize) -> Vec<u32> {
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 || src.len() < sw * sh {
        return vec![0; dw * dh];
    }
    if sw == dw && sh == dh {
        return src[..sw * sh].to_vec();
    }
    let wx = resample_weights(sw, dw);
    let wy = resample_weights(sh, dh);
    // горизонтальный проход: sh строк по dw пикселей, 4 канала (a, r, g, b)
    let mut tmp = vec![0.0f32; dw * sh * 4];
    for y in 0..sh {
        let row = &src[y * sw..(y + 1) * sw];
        for (x, taps) in wx.iter().enumerate() {
            let mut acc = [0.0f32; 4];
            for &(i, wgt) in taps {
                let p = row[i];
                acc[0] += wgt * (p >> 24) as f32;
                acc[1] += wgt * ((p >> 16) & 255) as f32;
                acc[2] += wgt * ((p >> 8) & 255) as f32;
                acc[3] += wgt * (p & 255) as f32;
            }
            let o = (y * dw + x) * 4;
            tmp[o..o + 4].copy_from_slice(&acc);
        }
    }
    let mut out = vec![0u32; dw * dh];
    for (y, taps) in wy.iter().enumerate() {
        for x in 0..dw {
            let mut acc = [0.0f32; 4];
            for &(j, wgt) in taps {
                let o = (j * dw + x) * 4;
                for c in 0..4 {
                    acc[c] += wgt * tmp[o + c];
                }
            }
            let a = acc[0].clamp(0.0, 255.0);
            let cv = |v: f32| (v.clamp(0.0, a) + 0.5) as u32;
            out[y * dw + x] = (((a + 0.5) as u32) << 24) | (cv(acc[1]) << 16) | (cv(acc[2]) << 8) | cv(acc[3]);
        }
    }
    out
}

// ---------- загрузка курсора пользователя ----------

/// Значение Arrow из HKCU\Control Panel\Cursors без раскрытия переменных; пусто = системная стрелка.
fn read_arrow_path() -> String {
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ};
    let mut buf = [0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Control Panel\\Cursors"),
            w!("Arrow"),
            RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ | RRF_NOEXPAND,
            None,
            Some(buf.as_mut_ptr() as *mut _),
            Some(&mut size),
        )
    };
    if r != ERROR_SUCCESS {
        return String::new();
    }
    let n = (size as usize / 2).min(buf.len());
    String::from_utf16_lossy(&buf[..n]).trim_end_matches('\0').trim().to_string()
}

fn expand_path(raw: &str) -> String {
    expand_env(raw, |name| {
        std::env::var(name).ok().or_else(|| if name.eq_ignore_ascii_case("SystemRoot") { std::env::var("windir").ok() } else { None })
    })
}

unsafe fn bitmap_dims(hbm: HBITMAP) -> Option<(i32, i32)> {
    let mut bm = BITMAP::default();
    let n = GetObjectW(hbm.into(), size_of::<BITMAP>() as i32, Some(&mut bm as *mut BITMAP as *mut core::ffi::c_void));
    (n > 0 && bm.bmWidth > 0 && bm.bmHeight > 0).then_some((bm.bmWidth, bm.bmHeight))
}

unsafe fn free_icon_info(ii: &ICONINFO) {
    if !ii.hbmColor.is_invalid() {
        let _ = DeleteObject(ii.hbmColor.into());
    }
    if !ii.hbmMask.is_invalid() {
        let _ = DeleteObject(ii.hbmMask.into());
    }
}

/// Размер кадра курсора (ширина, высота) без чтения пикселей.
unsafe fn cursor_box(hc: HCURSOR) -> Option<(i32, i32)> {
    let mut ii = ICONINFO::default();
    GetIconInfo(HICON(hc.0), &mut ii).ok()?;
    let dims = if !ii.hbmColor.is_invalid() { bitmap_dims(ii.hbmColor) } else { bitmap_dims(ii.hbmMask).map(|(w, h)| (w, h / 2)) };
    free_icon_info(&ii);
    dims
}

unsafe fn read_bits32(dc: HDC, hbm: HBITMAP, w: i32, h: i32) -> Option<Vec<u32>> {
    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut buf = vec![0u32; (w * h) as usize];
    let n = GetDIBits(dc, hbm, 0, h as u32, Some(buf.as_mut_ptr().cast()), &mut bmi, DIB_RGB_COLORS);
    (n == h).then_some(buf)
}

/// Снимает кадр курсора в 32-битный BGRA с альфой (из альфа-канала или из маски).
unsafe fn image_from_cursor(hc: HCURSOR) -> Option<CursorImage> {
    let mut ii = ICONINFO::default();
    GetIconInfo(HICON(hc.0), &mut ii).ok()?;
    let dc = GetDC(None);
    let result = if dc.is_invalid() {
        None
    } else {
        let r = if !ii.hbmColor.is_invalid() {
            bitmap_dims(ii.hbmColor).and_then(|(w, h)| {
                let c = read_bits32(dc, ii.hbmColor, w, h)?;
                let m = if ii.hbmMask.is_invalid() { Vec::new() } else { read_bits32(dc, ii.hbmMask, w, h).unwrap_or_default() };
                Some((w, h, compose_cursor(Some(&c), &m, w as usize, h as usize)))
            })
        } else {
            bitmap_dims(ii.hbmMask).and_then(|(w, h2)| {
                let h = h2 / 2;
                if h <= 0 {
                    return None;
                }
                let m = read_bits32(dc, ii.hbmMask, w, h2)?;
                Some((w, h, compose_cursor(None, &m, w as usize, h as usize)))
            })
        };
        ReleaseDC(None, dc);
        r
    };
    free_icon_info(&ii);
    let (w, h, px) = result?;
    Some(CursorImage { w, h, hot_x: (ii.xHotspot as i32).clamp(0, w - 1), hot_y: (ii.yHotspot as i32).clamp(0, h - 1), px })
}

/// Загружает файл курсора в максимальном размере (кадр выбираем по заголовку файла, чтобы
/// Windows не растягивал маленький кадр грубо), у .ani берётся первый кадр.
unsafe fn load_cursor_file(path: &str) -> Option<CursorImage> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 16 * 1024 * 1024 {
        return None;
    }
    let n = std::fs::read(path).ok().and_then(|b| cursor_file_max_frame(&b)).map(|m| m.clamp(16, 256) as i32).unwrap_or(0);
    let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
    let h = LoadImageW(None, PCWSTR(wide.as_ptr()), IMAGE_CURSOR, n, n, LR_LOADFROMFILE).ok()?;
    let hc = HCURSOR(h.0);
    let img = image_from_cursor(hc);
    let _ = DestroyCursor(hc);
    img
}

/// Перечитывает путь схемы; при смене загружает новый курсор. Дёшево: одно чтение реестра.
fn refresh_skin(skin: &mut Skin) {
    let raw = read_arrow_path();
    if skin.raw.as_deref() == Some(raw.as_str()) {
        return;
    }
    let (look, failed) = if raw.is_empty() {
        (Look::Vector, false)
    } else {
        let path = expand_path(&raw);
        match unsafe { load_cursor_file(&path) } {
            Some(img) if img.w >= 64 || !is_system_cursor_path(&path, &std::env::var("SystemRoot").unwrap_or_default()) => (Look::Image(img), false),
            Some(_) => (Look::Vector, false),
            None => (Look::Vector, true),
        }
    };
    crate::log(&format!(
        "Поиск курсора: схема «{}» -> {}",
        raw,
        match (&look, failed) {
            (Look::Image(i), _) => format!("картинка {}x{}", i.w, i.h),
            (_, true) => "файл не загрузился, возьмём живой курсор".to_string(),
            _ => "векторная стрелка".to_string(),
        }
    ));
    *skin = Skin { raw: Some(raw), look, load_failed: failed };
}

// ---------- настоящий курсор ----------

/// Хэндл курсора под мышью, если он показан и это системная стрелка.
unsafe fn live_arrow_cursor() -> Option<HCURSOR> {
    let mut ci = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
    if GetCursorInfo(&mut ci).is_err() || ci.flags.0 & CURSOR_SHOWING.0 == 0 {
        return None;
    }
    match LoadCursorW(None, IDC_ARROW) {
        Ok(arrow) if ci.hCursor == arrow => Some(ci.hCursor),
        _ => None,
    }
}

/// Во время показа: курсор всё ещё «стрелка» (оригинал или подменённая нами прозрачная)?
unsafe fn cursor_still_arrow(orig: HCURSOR) -> bool {
    let mut ci = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
    if GetCursorInfo(&mut ci).is_err() || ci.flags.0 & CURSOR_SHOWING.0 == 0 {
        return false;
    }
    ci.hCursor == orig || matches!(LoadCursorW(None, IDC_ARROW), Ok(arrow) if arrow == ci.hCursor)
}

unsafe fn hide_real_cursor() -> bool {
    let and_plane = [0xFFu8; 128];
    let xor_plane = [0u8; 128];
    let hinst = GetModuleHandleW(PCWSTR::null()).ok().map(|m| HINSTANCE(m.0));
    let Ok(blank) = CreateCursor(hinst, 0, 0, 32, 32, and_plane.as_ptr().cast(), xor_plane.as_ptr().cast()) else {
        return false;
    };
    // SetSystemCursor забирает хэндл себе
    if SetSystemCursor(blank, OCR_NORMAL).is_err() {
        let _ = DestroyCursor(blank);
        return false;
    }
    CURSOR_HIDDEN.store(true, Ordering::Release);
    true
}

/// Возвращает настоящую стрелку. SPI_SETCURSORS перечитывает всю схему с диска, поэтому
/// вызывается строго один раз за показ (в конце) и только если мы действительно подменяли курсор.
fn restore_real_cursor() {
    if CURSOR_HIDDEN.swap(false, Ordering::AcqRel) {
        let t = Instant::now();
        unsafe {
            let _ = SystemParametersInfoW(SPI_SETCURSORS, 0, None, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0));
        }
        let ms = t.elapsed().as_millis();
        if ms > 120 {
            crate::log(&format!("Поиск курсора: возврат схемы занял {ms} мс"));
        }
    }
}

/// Страж: что бы ни случилось в потоке, настоящий курсор вернётся.
struct CursorGuard;
impl Drop for CursorGuard {
    fn drop(&mut self) {
        restore_real_cursor();
    }
}

/// Остановить модуль и гарантированно вернуть настоящий курсор.
pub fn shutdown() {
    SHUTDOWN.store(true, Ordering::Release);
    restore_real_cursor();
}

// ---------- окно и цикл ----------

struct Overlay {
    hwnd: HWND,
    dc: HDC,
    bitmap: HBITMAP,
    prev: HGDIOBJ,
    bits: *mut u32,
    w: i32,
    h: i32,
    /// Ключ последней отрисовки (ширина в пикселях для картинки, масштаб*64 для вектора); -1 = не рисовали.
    painted_key: i32,
    /// Левый верхний угол окна на экране после последнего обновления.
    pos: POINT,
}

impl Drop for Overlay {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.prev);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    DefWindowProcW(hwnd, msg, wp, lp)
}

unsafe fn create_overlay(w: i32, h: i32) -> Option<Overlay> {
    let (w, h) = (w.clamp(16, 4096), h.clamp(16, 4096));
    let hinst = HINSTANCE(GetModuleHandleW(PCWSTR::null()).ok()?.0);
    let class = w!("AquaShellCursorFind");
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinst,
        lpszClassName: class,
        ..Default::default()
    };
    if RegisterClassExW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
        return None;
    }
    let hwnd = CreateWindowExW(
        WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
        class, PCWSTR::null(), WS_POPUP, 0, 0, 1, 1, None, None, Some(hinst), None,
    )
    .ok()?;
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let dc = CreateCompatibleDC(None);
    if dc.is_invalid() {
        let _ = DestroyWindow(hwnd);
        return None;
    }
    let mut bits = std::ptr::null_mut();
    let bitmap = match CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
        Ok(b) if !bits.is_null() => b,
        _ => {
            let _ = DeleteDC(dc);
            let _ = DestroyWindow(hwnd);
            return None;
        }
    };
    let prev = SelectObject(dc, bitmap.into());
    Some(Overlay { hwnd, dc, bitmap, prev, bits: bits.cast(), w, h, painted_key: -1, pos: POINT::default() })
}

impl Overlay {
    /// Кадр: перерисовка (дорого) только когда изменился размер, иначе окно просто двигается
    /// SetWindowPos без перерисовки, и то лишь если курсор сдвинулся.
    unsafe fn update(&mut self, look: &Look, base: i32, cursor: POINT, scale: f32, k: f32) {
        let (key, dw, dh, hx, hy) = match look {
            Look::Image(img) => {
                let (dw, dh) = display_dims(img.w, img.h, base, scale);
                let (dw, dh) = (dw.min(self.w), dh.min(self.h));
                (dw, dw, dh, scaled_hotspot(img.hot_x, img.w, dw), scaled_hotspot(img.hot_y, img.h, dh))
            }
            Look::Vector => {
                let key = (scale * k * 64.0).round() as i32;
                let m = (MARGIN_U * key as f32 / 64.0).round() as i32;
                (key, self.w, self.h, m, m)
            }
        };
        let origin = POINT { x: cursor.x - hx, y: cursor.y - hy };
        if key != self.painted_key {
            let pixels = std::slice::from_raw_parts_mut(self.bits, (self.w * self.h) as usize);
            match look {
                Look::Image(img) => {
                    let scaled = resample(&img.px, img.w as usize, img.h as usize, dw as usize, dh as usize);
                    for y in 0..dh as usize {
                        let d = y * self.w as usize;
                        pixels[d..d + dw as usize].copy_from_slice(&scaled[y * dw as usize..(y + 1) * dw as usize]);
                    }
                }
                Look::Vector => render_arrow(pixels, self.w, self.h, key as f32 / 64.0),
            }
            self.painted_key = key;
            self.pos = origin;
            let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
            let size = SIZE { cx: dw, cy: dh };
            let _ = UpdateLayeredWindow(self.hwnd, None, Some(&origin), Some(&size), Some(self.dc), Some(&POINT::default()), COLORREF(0), Some(&blend), ULW_ALPHA);
        } else if origin.x != self.pos.x || origin.y != self.pos.y {
            self.pos = origin;
            let _ = SetWindowPos(self.hwnd, None, origin.x, origin.y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOREDRAW);
        }
    }
}

struct Ticker {
    timer: Option<HANDLE>,
}

impl Ticker {
    fn new() -> Self {
        let timer = unsafe { CreateWaitableTimerExW(None, PCWSTR::null(), CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0).ok() };
        Ticker { timer }
    }
    /// Кадр ~60 Гц.
    fn wait(&self) {
        unsafe {
            if let Some(t) = self.timer {
                let due: i64 = -166_667; // 16,7 мс
                if SetWaitableTimer(t, &due, 0, None, None, false).is_ok() {
                    WaitForSingleObject(t, 50);
                    return;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(16));
    }
}

unsafe fn dpi_scale_at(p: POINT) -> f32 {
    let mon = MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST);
    let (mut dx, mut dy) = (0u32, 0u32);
    if GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_ok() && dx > 0 {
        (dx as f32 / 96.0).clamp(1.0, 4.0)
    } else {
        1.0
    }
}

/// Готовит показ: подбирает картинку, размер окна и прячет настоящую стрелку. Возвращает базовый размер курсора.
unsafe fn begin_show(overlay: &mut Option<Overlay>, skin: &mut Skin, live: HCURSOR, k: f32) -> Option<i32> {
    if skin.load_failed {
        skin.load_failed = false;
        if let Some(img) = image_from_cursor(live) {
            skin.look = Look::Image(img);
        }
    }
    // базовый размер: так курсор сейчас реально нарисован системой
    let base = cursor_box(live).map(|(w, _)| w).filter(|w| *w >= 8).unwrap_or((32.0 * k).round() as i32).clamp(8, 512);
    let (need_w, need_h) = match &skin.look {
        Look::Image(img) => {
            let w = (base as f32 * MAX_SCALE * 1.15).ceil() as i32 + 2;
            (w, (w as f32 * img.h as f32 / img.w.max(1) as f32).ceil() as i32 + 2)
        }
        Look::Vector => bitmap_size(MAX_SCALE * 1.15 * k),
    };
    if overlay.as_ref().map(|o| o.w < need_w || o.h < need_h).unwrap_or(true) {
        *overlay = None;
        *overlay = create_overlay(need_w, need_h);
    }
    overlay.as_ref()?;
    hide_real_cursor().then_some(base)
}

// Read-only diagnostics for unexpected confinement. A clipped cursor is a
// desktop-wide state, not evidence that the foreground window owns the clip.
// Never call ClipCursor to release another application's confinement.
fn clip_is_restricted(clip: RECT, desktop: RECT) -> bool {
    clip.right > clip.left && clip.bottom > clip.top
        && (clip.left > desktop.left || clip.top > desktop.top
            || clip.right < desktop.right || clip.bottom < desktop.bottom)
}

fn report_cursor_clip(previous: &mut Option<RECT>) {
    unsafe {
        let mut clip = RECT::default();
        if GetClipCursor(&mut clip).is_err() {
            return;
        }
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let desktop = RECT { left: x, top: y, right: x + GetSystemMetrics(SM_CXVIRTUALSCREEN),
            bottom: y + GetSystemMetrics(SM_CYVIRTUALSCREEN) };
        if !clip_is_restricted(clip, desktop) {
            if previous.take().is_some() {
                crate::log("Cursor diagnostic: confinement cleared");
            }
            return;
        }
        if *previous == Some(clip) {
            return;
        }
        *previous = Some(clip);
        let fg = GetForegroundWindow();
        let mut pid = 0;
        GetWindowThreadProcessId(fg, Some(&mut pid));
        let mut class = [0u16; 128];
        let n = GetClassNameW(fg, &mut class).max(0) as usize;
        let mut bounds = RECT::default();
        let bounds = if GetWindowRect(fg, &mut bounds).is_ok() { Some(bounds) } else { None };
        let mut gui = GUITHREADINFO { cbSize: std::mem::size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        let capture = if GetGUIThreadInfo(0, &mut gui).is_ok() {
            let mut capture_pid = 0;
            if !gui.hwndCapture.0.is_null() {
                GetWindowThreadProcessId(gui.hwndCapture, Some(&mut capture_pid));
            }
            capture_pid
        } else { 0 };
        crate::log(&format!("Cursor diagnostic: restricted rect={clip:?}, desktop={desktop:?}, foreground PID={pid} class={} bounds={bounds:?}, capture PID={capture}; owner of clip unknown",
            String::from_utf16_lossy(&class[..n])));
    }
}

#[cfg(test)]
#[test]
fn qa27_cursor_clip_detects_restriction_on_multi_monitor_desktop() {
    let full = RECT { left: -1920, top: 0, right: 1920, bottom: 1080 };
    assert!(!clip_is_restricted(full, full));
    assert!(clip_is_restricted(RECT { left: 0, top: 0, right: 1920, bottom: 1080 }, full));
    assert!(clip_is_restricted(RECT { left: 100, top: 100, right: 150, bottom: 200 }, full));
    assert!(!clip_is_restricted(RECT::default(), full));
}

fn run() {
    let _guard = CursorGuard;
    let ticker = Ticker::new();
    let start = Instant::now();
    let mut samples: VecDeque<Sample> = VecDeque::with_capacity(160);
    let mut overlay: Option<Overlay> = None;
    let mut skin = Skin { raw: None, look: Look::Vector, load_failed: false };
    let mut skin_checked = Instant::now() - Duration::from_secs(10);
    let mut enabled = true;
    let mut enabled_checked = Instant::now() - Duration::from_secs(10);

    let mut active = false;
    let mut scale = 1.0f32;
    let mut vel = 0.0f32;
    let mut k = 1.0f32;
    let mut base = 32i32;
    let mut orig = HCURSOR(std::ptr::null_mut());
    let mut last_shake = 0u64;
    let mut last_frame = Instant::now();
    let mut frames = 0u32;
    let mut last_pos = POINT::default();
    let mut clip_checked = Instant::now() - Duration::from_secs(2);
    let mut previous_clip = None;

    while !SHUTDOWN.load(Ordering::Acquire) {
        ticker.wait();
        // сообщения качаем всегда: окно верхнего уровня, которое не обрабатывает почту,
        // подвешивает чужие широковещательные сообщения системы
        unsafe { pump() };
        let now = Instant::now();
        let t_ms = now.duration_since(start).as_millis() as u64;
        let dt = now.duration_since(last_frame).as_secs_f32().min(0.05);
        last_frame = now;
        if !DIAGNOSTIC_ENABLED.load(Ordering::Relaxed) {
            previous_clip = None;
        } else if now.duration_since(clip_checked) >= Duration::from_secs(1) {
            clip_checked = now;
            report_cursor_clip(&mut previous_clip);
        }

        if !active && now.duration_since(skin_checked) > Duration::from_secs(3) {
            skin_checked = now;
            refresh_skin(&mut skin);
        }
        if now.duration_since(enabled_checked) > Duration::from_millis(800) {
            enabled_checked = now;
            enabled = crate::setting("cursor_shake").map(|v| v != "0").unwrap_or(true);
        }
        let mut pt = POINT::default();
        if unsafe { GetCursorPos(&mut pt) }.is_err() {
            // например, защищённый рабочий стол: не оставляем курсор спрятанным
            if active {
                unsafe { release(&mut overlay, &mut active, &mut scale, &mut vel) };
            }
            samples.clear();
            continue;
        }
        if !enabled {
            if active {
                unsafe { release(&mut overlay, &mut active, &mut scale, &mut vel) };
            }
            samples.clear();
            continue;
        }
        if pt.x != last_pos.x || pt.y != last_pos.y || samples.is_empty() {
            samples.push_back(Sample { t_ms, x: pt.x, y: pt.y });
            last_pos = pt;
        }
        while samples.front().map(|s| t_ms.saturating_sub(s.t_ms) > WINDOW_MS).unwrap_or(false) {
            samples.pop_front();
        }

        if !active {
            if samples.len() >= 4 {
                let v: Vec<Sample> = samples.iter().copied().collect();
                k = unsafe { dpi_scale_at(pt) };
                // в полноэкранной игре или видео большой курсор не показываем: topmost-окно и смена курсора мешают игре
                if shake_detected(&v, k) && !crate::winlist::user_busy_fullscreen() {
                    if let Some(live) = unsafe { live_arrow_cursor() } {
                        refresh_skin(&mut skin);
                        if let Some(b) = unsafe { begin_show(&mut overlay, &mut skin, live, k) } {
                            base = b;
                            orig = live;
                            active = true;
                            scale = 1.0;
                            vel = 0.0;
                            last_shake = t_ms;
                            frames = 0;
                            if let Some(o) = overlay.as_mut() {
                                o.painted_key = -1;
                                unsafe {
                                    o.update(&skin.look, base, pt, scale, k);
                                    let _ = SetWindowPos(o.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
                                }
                            }
                            crate::log("Поиск курсора: встряхивание, показ");
                        }
                    }
                }
            }
            continue;
        }

        // активен: курсор перестал быть стрелкой (текст, рука, ожидание, скрыт) -> сразу заканчиваем
        if !unsafe { cursor_still_arrow(orig) } {
            unsafe { release(&mut overlay, &mut active, &mut scale, &mut vel) };
            samples.clear();
            continue;
        }

        // пружина масштаба
        let v: Vec<Sample> = samples.iter().copied().collect();
        if shake_detected(&v, k) {
            last_shake = t_ms;
        }
        let target = if t_ms.saturating_sub(last_shake) < RELEASE_MS { MAX_SCALE } else { 1.0 };
        let (stiff, damp) = (700.0f32, 40.0f32);
        let mut left = dt;
        while left > 0.0 {
            let h = left.min(1.0 / 240.0);
            let acc = -stiff * (scale - target) - damp * vel;
            vel += acc * h;
            scale += vel * h;
            left -= h;
        }
        scale = scale.clamp(0.95, MAX_SCALE * 1.15);
        if target == 1.0 && (scale - 1.0).abs() < 0.03 && vel.abs() < 0.5 {
            unsafe { release(&mut overlay, &mut active, &mut scale, &mut vel) };
            samples.clear();
            continue;
        }
        let look = &skin.look;
        if let Some(o) = overlay.as_mut() {
            unsafe {
                o.update(look, base, pt, scale, k);
                frames += 1;
                if frames % 30 == 0 {
                    let _ = SetWindowPos(o.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                }
            }
        }
    }
    if active {
        unsafe { release(&mut overlay, &mut active, &mut scale, &mut vel) };
    }
}

unsafe fn pump() {
    let mut msg = MSG::default();
    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
}

unsafe fn release(overlay: &mut Option<Overlay>, active: &mut bool, scale: &mut f32, vel: &mut f32) {
    if let Some(o) = overlay.as_ref() {
        let _ = ShowWindow(o.hwnd, SW_HIDE);
    }
    restore_real_cursor();
    *active = false;
    *scale = 1.0;
    *vel = 0.0;
}

pub fn reload_settings() {
    DIAGNOSTIC_ENABLED.store(crate::setting("cursor_diagnostics").as_deref() == Some("1"), Ordering::Relaxed);
}

pub fn start() {
    reload_settings();
    SHUTDOWN.store(false, Ordering::Release);
    let _ = std::thread::Builder::new().name("cursorfind".into()).spawn(|| {
        let r = std::panic::catch_unwind(run);
        restore_real_cursor();
        if r.is_err() {
            crate::log("Поиск курсора: поток упал, курсор возвращён");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zigzag(amp: i32, step_ms: u64, n: usize, speed: i32) -> Vec<Sample> {
        let mut x = 500;
        let mut dir = 1;
        (0..n)
            .map(|i| {
                x += dir * speed;
                if (x - 500).abs() >= amp {
                    dir = -dir;
                }
                Sample { t_ms: i as u64 * step_ms, x, y: 300 }
            })
            .collect()
    }

    #[test]
    fn shake_is_detected() {
        // размах 150 px, ~60 px за 8 мс: за 600 мс много разворотов и длинный путь
        let pts = zigzag(150, 8, 75, 60);
        assert!(shake_detected(&pts, 1.0));
    }

    #[test]
    fn slow_move_is_not_a_shake() {
        let pts: Vec<Sample> = (0..75).map(|i| Sample { t_ms: i * 8, x: 100 + i as i32 * 3, y: 300 }).collect();
        assert!(!shake_detected(&pts, 1.0));
    }

    #[test]
    fn small_jitter_is_not_a_shake() {
        let pts: Vec<Sample> = (0..75).map(|i| Sample { t_ms: i * 8, x: 500 + if i % 2 == 0 { 2 } else { -2 }, y: 300 }).collect();
        assert!(!shake_detected(&pts, 1.0));
    }

    #[test]
    fn two_swings_are_not_enough() {
        let pts: Vec<Sample> = (0..75)
            .map(|i| {
                let x = if i < 25 { i * 40 } else if i < 50 { 1000 - (i - 25) * 40 } else { (i - 50) * 40 };
                Sample { t_ms: i as u64 * 8, x: x as i32, y: 300 }
            })
            .collect();
        assert!(!shake_detected(&pts, 1.0));
    }

    #[test]
    fn dpi_scales_the_path_threshold() {
        let pts = zigzag(150, 8, 75, 20);
        assert!(shake_detected(&pts, 1.0));
        assert!(!shake_detected(&pts, 4.0));
    }

    #[test]
    fn arrow_tip_is_at_hotspot_and_fill_is_white() {
        let (w, h) = bitmap_size(4.0);
        let mut px = vec![0u32; (w * h) as usize];
        render_arrow(&mut px, w, h, 4.0);
        let m = (MARGIN_U * 4.0) as i32;
        // внутри стрелки: белый непрозрачный
        let inside = px[((m + 6 * 4) * w + m + 4 * 4) as usize];
        assert_eq!(inside >> 24, 255);
        assert_eq!(inside & 0xFFFFFF, 0xFFFFFF);
        // сразу за остриём слева-сверху пусто
        assert_eq!(px[((m - 3) * w + m - 3) as usize] >> 24 < 20, true);
    }

    fn cur_bytes(sizes: &[(u8, u8)]) -> Vec<u8> {
        let mut b = vec![0, 0, 2, 0];
        b.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
        for (w, h) in sizes {
            b.extend_from_slice(&[*w, *h, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        }
        b
    }

    #[test]
    fn cur_header_gives_largest_frame() {
        assert_eq!(cursor_file_max_frame(&cur_bytes(&[(32, 32), (48, 48), (64, 64)])), Some(64));
        // 0 в заголовке означает 256
        assert_eq!(cursor_file_max_frame(&cur_bytes(&[(32, 32), (0, 0)])), Some(256));
        assert_eq!(cursor_file_max_frame(&[1, 2, 3]), None);
        assert_eq!(cursor_file_max_frame(&[]), None);
    }

    #[test]
    fn ani_first_frame_is_read() {
        let cur = cur_bytes(&[(32, 32), (96, 96)]);
        let mut ani = b"RIFF".to_vec();
        ani.extend_from_slice(&0u32.to_le_bytes());
        ani.extend_from_slice(b"ACON");
        // служебный чанк нечётной длины (с добавкой) и список кадров
        ani.extend_from_slice(b"anih");
        ani.extend_from_slice(&3u32.to_le_bytes());
        ani.extend_from_slice(&[1, 2, 3, 0]);
        ani.extend_from_slice(b"LIST");
        ani.extend_from_slice(&0u32.to_le_bytes());
        ani.extend_from_slice(b"fram");
        ani.extend_from_slice(b"icon");
        ani.extend_from_slice(&(cur.len() as u32).to_le_bytes());
        ani.extend_from_slice(&cur);
        assert_eq!(cursor_file_max_frame(&ani), Some(96));
    }

    #[test]
    fn env_variables_are_expanded() {
        let look = |n: &str| (n.eq_ignore_ascii_case("SystemRoot")).then(|| "C:\\Windows".to_string());
        assert_eq!(expand_env("%SystemRoot%\\cursors\\a.cur", look), "C:\\Windows\\cursors\\a.cur");
        assert_eq!(expand_env("%NOPE%\\a.cur", |_| None), "%NOPE%\\a.cur");
        assert_eq!(expand_env("D:\\50%\\a.cur", |_| None), "D:\\50%\\a.cur");
        assert_eq!(expand_env("", |_| None), "");
    }

    #[test]
    fn system_cursor_folder_is_recognised() {
        assert!(is_system_cursor_path("C:\\WINDOWS\\Cursors\\aero_arrow.cur", "C:\\Windows"));
        assert!(!is_system_cursor_path("D:\\My\\cursors\\a.cur", "C:\\Windows"));
        assert!(!is_system_cursor_path("C:\\x.cur", ""));
        assert!(!is_system_cursor_path(r"C:\Windows\Cursors\MyScheme\pointer.cur", r"C:\Windows"));
    }

    #[test]
    fn alpha_is_taken_from_mask_when_color_has_none() {
        // два пикселя: первый непрозрачный красный (маска 0), второй прозрачный (маска белая)
        let color = [0x00FF_0000u32, 0x0000_FF00];
        let mask = [0u32, 0x00FF_FFFF];
        let out = compose_cursor(Some(&color), &mask, 2, 1);
        assert_eq!(out, vec![0xFFFF_0000, 0]);
    }

    #[test]
    fn real_alpha_is_premultiplied() {
        let color = [0x80FF_FFFFu32, 0x0000_0000];
        let out = compose_cursor(Some(&color), &[0, 0], 2, 1);
        assert_eq!(out[0] >> 24, 0x80);
        assert_eq!(out[0] & 0xFF, 0x80);
        assert_eq!(out[1], 0);
    }

    #[test]
    fn mono_cursor_uses_and_xor_planes() {
        // AND: [1, 0, 0, 1]; XOR: [0, 0, 1, 1] -> прозрачно, чёрный, белый, инверсия (чёрный)
        let w = 0x00FF_FFFFu32;
        let mask = [w, 0, 0, w, 0, 0, w, w];
        let out = compose_cursor(None, &mask, 4, 1);
        assert_eq!(out, vec![0, 0xFF00_0000, 0xFFFF_FFFF, 0xFF00_0000]);
    }

    #[test]
    fn display_size_follows_scale_and_aspect() {
        assert_eq!(display_dims(128, 128, 32, 1.0), (32, 32));
        assert_eq!(display_dims(128, 128, 32, 4.0), (128, 128));
        assert_eq!(display_dims(100, 150, 40, 2.0), (80, 120));
        assert_eq!(display_dims(128, 128, 32, 0.0), (1, 1));
    }

    #[test]
    fn hotspot_scales_with_the_image() {
        assert_eq!(scaled_hotspot(0, 32, 128), 2); // центр пикселя 0 при 4x = 2.0, минус полпикселя = 1.5, округление вверх
        assert_eq!(scaled_hotspot(5, 32, 32), 5);
        assert_eq!(scaled_hotspot(64, 128, 32), 16);
        assert_eq!(scaled_hotspot(0, 128, 32), 0);
    }

    #[test]
    fn identity_resample_keeps_pixels() {
        let src = [0xFF11_2233u32, 0x8040_2010, 0, 0xFFFF_FFFF];
        assert_eq!(resample(&src, 2, 2, 2, 2), src.to_vec());
    }

    #[test]
    fn solid_image_stays_solid_when_scaled() {
        let src = vec![0xFF80_8080u32; 16 * 16];
        for (dw, dh) in [(64usize, 64usize), (8, 8), (40, 24)] {
            let out = resample(&src, 16, 16, dw, dh);
            assert_eq!(out.len(), dw * dh);
            assert!(out.iter().all(|p| *p == 0xFF80_8080), "{dw}x{dh}");
        }
    }

    #[test]
    fn downscale_averages_and_premultiplied_invariant_holds() {
        // шахматка белое/прозрачное при уменьшении в 2 раза даёт ~50% альфы, цвет не больше альфы
        let mut src = vec![0u32; 8 * 8];
        for y in 0..8 {
            for x in 0..8 {
                if (x + y) % 2 == 0 {
                    src[y * 8 + x] = 0xFFFF_FFFF;
                }
            }
        }
        let out = resample(&src, 8, 8, 4, 4);
        for p in out {
            let a = p >> 24;
            assert!((100..=156).contains(&a), "alpha {a}");
            assert!(((p >> 16) & 255) <= a && ((p >> 8) & 255) <= a && (p & 255) <= a);
        }
    }

    #[test]
    fn upscale_is_smooth_not_blocky() {
        // чёрный и белый непрозрачные пиксели; при 4x между ними плавный переход
        let src = [0xFF00_0000u32, 0xFFFF_FFFF];
        let out = resample(&src, 2, 1, 8, 1);
        let lum: Vec<u32> = out.iter().map(|p| p & 255).collect();
        assert!(lum.windows(2).all(|w| w[0] <= w[1]), "{lum:?}");
        let distinct: std::collections::BTreeSet<_> = lum.iter().collect();
        assert!(distinct.len() >= 4, "{lum:?}");
    }
}
