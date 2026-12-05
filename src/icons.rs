//! Иконки приложений для дока в высоком разрешении.
//! Источники: оболочка (IShellItemImageFactory), HICON окна, файлы PNG/ICO через WIC.
#![allow(dead_code)]

use std::ffi::c_void;

use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDIBits, GetObjectW, SelectObject, BITMAP,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HDC, HGDIOBJ,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatPng, GUID_WICPixelFormat32bppBGRA, GUID_WICPixelFormat32bppPBGRA,
    IWICBitmapSource, IWICImagingFactory, WICBitmapEncoderNoCache,
    WICBitmapDitherTypeNone, WICBitmapInterpolationModeHighQualityCubic, WICBitmapPaletteTypeCustom,
    WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW};
use windows::Win32::System::Com::{CoCreateInstance, IPersistFile, CLSCTX_INPROC_SERVER, STGM_READ};
use windows::Win32::UI::Shell::{
    ExtractIconExW, IShellItem, IShellItemImageFactory, IShellLinkW, SHCreateItemFromParsingName, SHDefExtractIconW,
    ShellLink, SIGDN_NORMALDISPLAY, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, DrawIconEx, GetClassLongPtrW, GetIconInfo, SendMessageTimeoutW, DI_FLAGS, DI_MASK, DI_NORMAL, GCLP_HICON, HICON,
    ICONINFO, ICON_BIG, ICON_SMALL2, SMTO_ABORTIFHUNG, WM_GETICON,
};

/// Пиксели 32bpp premultiplied BGRA, сверху вниз, строка = w*4 байт.
#[derive(Clone)]
pub struct Icon {
    pub w: u32,
    pub h: u32,
    pub pixels: Vec<u8>,
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Иконка exe, ярлыка .lnk, папки или любого пути оболочки (в том числе "::{645FF040-5081-101B-9F08-00AA002F954E}" = Корзина).
/// size: сторона в пикселях (например 128 или 256).
pub fn for_path(path: &str, size: u32) -> Option<Icon> {
    shell_icon(path, size)
}

/// Иконка упакованного (UWP/MSIX) приложения по AppUserModelID.
pub fn for_aumid(aumid: &str, size: u32) -> Option<Icon> {
    shell_icon(&format!("shell:AppsFolder\\{aumid}"), size)
}

/// Запасной вариант: иконка самого окна (WM_GETICON / иконка класса).
pub fn for_window(hwnd: isize, size: u32) -> Option<Icon> {
    if size == 0 || hwnd == 0 {
        return None;
    }
    let h = HWND(hwnd as *mut c_void);
    let mut hicon = 0isize;
    for which in [ICON_BIG as usize, ICON_SMALL2 as usize] {
        let mut res = 0usize;
        // SAFETY: обычный вызов user32 с корректным указателем на результат
        let r = unsafe {
            SendMessageTimeoutW(h, WM_GETICON, WPARAM(which), LPARAM(0), SMTO_ABORTIFHUNG, 50, Some(&mut res))
        };
        if r.0 != 0 && res != 0 {
            hicon = res as isize;
            break;
        }
    }
    if hicon == 0 {
        // SAFETY: чтение поля класса окна
        let v = unsafe { GetClassLongPtrW(h, GCLP_HICON) };
        hicon = v as isize;
    }
    if hicon == 0 {
        return None;
    }
    let ic = hicon_to_icon(HICON(hicon as *mut c_void))?;
    fit(ic, size)
}

/// Своя картинка PNG/ICO с диска (например, иконки из MyDockFinder\runpng), вписанная в квадрат size.
pub fn from_file(path: &str, size: u32) -> Option<Icon> {
    if size == 0 {
        return None;
    }
    match decode_file(path, size) {
        Some(ic) => fit(ic, size),
        None => {
            crate::log(&format!("icons: не удалось прочитать файл {path}"));
            None
        }
    }
}

/// Человеческое имя приложения: FileDescription из ресурсов версии exe, иначе имя ярлыка/файла без расширения.
/// Для "shell:AppsFolder\\<aumid>" или AUMID: отображаемое имя пакета.
pub fn display_name(path_or_aumid: &str) -> String {
    let s = path_or_aumid.trim();
    if s.is_empty() {
        return String::new();
    }
    let lower = s.to_lowercase();
    if lower.starts_with("shell:appsfolder\\") {
        return shell_display(s).unwrap_or_default();
    }
    // AUMID: есть '!' и это не путь к файлу
    if s.contains('!') && !s.contains('\\') && !s.contains('/') && !s.contains(':') {
        return shell_display(&format!("shell:AppsFolder\\{s}")).unwrap_or_default();
    }
    if lower.ends_with(".exe") {
        if let Some(d) = file_description(s) {
            return d;
        }
        return file_stem(s);
    }
    if let Some(n) = shell_display(s) {
        if !n.is_empty() {
            return n;
        }
    }
    file_stem(s)
}

// ---------------------------------------------------------------- имена

fn file_stem(p: &str) -> String {
    std::path::Path::new(p).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

fn shell_item(path: &str) -> Option<IShellItem> {
    let w = wide(path);
    // SAFETY: строка живёт до конца вызова и заканчивается нулём
    match unsafe { SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(w.as_ptr()), None) } {
        Ok(i) => Some(i),
        Err(e) => {
            crate::log(&format!("icons: SHCreateItemFromParsingName({path}): {e}"));
            None
        }
    }
}

fn shell_display(path: &str) -> Option<String> {
    let item = shell_item(path)?;
    // SAFETY: строку выделяет оболочка, освобождаем через CoTaskMemFree
    unsafe {
        let p = item.GetDisplayName(SIGDN_NORMALDISPLAY).ok()?;
        let s = p.to_string().ok();
        windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const c_void));
        s
    }
}

fn file_description(path: &str) -> Option<String> {
    let w = wide(path);
    // SAFETY: буфер выделен по размеру, который вернул GetFileVersionInfoSizeW
    unsafe {
        let sz = GetFileVersionInfoSizeW(PCWSTR(w.as_ptr()), None);
        if sz == 0 {
            return None;
        }
        let mut buf = vec![0u8; sz as usize];
        GetFileVersionInfoW(PCWSTR(w.as_ptr()), None, sz, buf.as_mut_ptr() as *mut c_void).ok()?;

        let query = |sub: &str| -> Option<(*const c_void, u32)> {
            let q = wide(sub);
            let mut p: *mut c_void = std::ptr::null_mut();
            let mut len = 0u32;
            let ok = VerQueryValueW(buf.as_ptr() as *const c_void, PCWSTR(q.as_ptr()), &mut p, &mut len);
            if ok.as_bool() && !p.is_null() && len > 0 {
                Some((p as *const c_void, len))
            } else {
                None
            }
        };

        // список (язык, кодовая страница); в конце запасные варианты
        let mut tries: Vec<(u16, u16)> = Vec::new();
        if let Some((p, len)) = query("\\VarFileInfo\\Translation") {
            let n = (len as usize) / 4;
            let arr = p as *const u16;
            for i in 0..n {
                tries.push((arr.add(i * 2).read_unaligned(), arr.add(i * 2 + 1).read_unaligned()));
            }
        }
        tries.push((0x0409, 0x04B0));
        tries.push((0x0409, 0x04E4));
        tries.push((0x0000, 0x04B0));
        for (lang, cp) in tries {
            let sub = format!("\\StringFileInfo\\{lang:04x}{cp:04x}\\FileDescription");
            if let Some((p, len)) = query(&sub) {
                let sl = std::slice::from_raw_parts(p as *const u16, len as usize);
                let end = sl.iter().position(|&c| c == 0).unwrap_or(sl.len());
                let s = String::from_utf16_lossy(&sl[..end]).trim().to_string();
                if !s.is_empty() {
                    return Some(s);
                }
            }
        }
        None
    }
}

// ---------------------------------------------------------------- оболочка

fn shell_icon(path: &str, size: u32) -> Option<Icon> {
    if size == 0 {
        return None;
    }
    let item = shell_item(path)?;
    let factory: IShellItemImageFactory = item.cast().ok()?;
    // SAFETY: возвращённый HBITMAP принадлежит нам и удаляется ниже
    let hbm = match unsafe {
        factory.GetImage(SIZE { cx: size as i32, cy: size as i32 }, SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK)
    } {
        Ok(b) => b,
        Err(e) => {
            crate::log(&format!("icons: GetImage({path}): {e}"));
            return None;
        }
    };
    let ic = bitmap_to_icon(hbm);
    // SAFETY: bitmap больше не нужен
    unsafe {
        let _ = DeleteObject(HGDIOBJ(hbm.0));
    }
    fit(ic?, size)
}

/// Читает HBITMAP в 32bpp BGRA сверху вниз. Альфа и премультипликация нормализуются.
fn bitmap_to_icon(hbm: HBITMAP) -> Option<Icon> {
    // SAFETY: GDI-вызовы с корректными структурами и буфером нужного размера
    unsafe {
        let mut bm = BITMAP::default();
        if GetObjectW(HGDIOBJ(hbm.0), std::mem::size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut c_void))
            == 0
        {
            return None;
        }
        let (w, h) = (bm.bmWidth, bm.bmHeight.abs());
        if w <= 0 || h <= 0 {
            return None;
        }
        let mut px = vec![0u8; (w * h * 4) as usize];
        let mut bmi = new_bmi(w, h);
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return None;
        }
        let got = GetDIBits(dc, hbm, 0, h as u32, Some(px.as_mut_ptr() as *mut c_void), &mut bmi, DIB_RGB_COLORS);
        let _ = DeleteDC(dc);
        if got == 0 {
            return None;
        }
        normalize(&mut px);
        Some(Icon { w: w as u32, h: h as u32, pixels: px })
    }
}

fn new_bmi(w: i32, h: i32) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h, // сверху вниз
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// Нулевая альфа везде -> непрозрачная картинка; r,g,b > a -> домножаем (признак непремультиплицированных данных).
fn normalize(px: &mut [u8]) {
    if px.chunks_exact(4).all(|p| p[3] == 0) {
        for p in px.chunks_exact_mut(4) {
            p[3] = 255;
        }
        return;
    }
    for p in px.chunks_exact_mut(4) {
        let a = p[3] as u32;
        if a < 255 && (p[0] as u32 > a || p[1] as u32 > a || p[2] as u32 > a) {
            for c in &mut p[..3] {
                *c = ((*c as u32 * a + 127) / 255) as u8;
            }
        }
    }
}

// ---------------------------------------------------------------- HICON

fn hicon_to_icon(hicon: HICON) -> Option<Icon> {
    // SAFETY: GDI; все созданные объекты освобождаются на каждом пути выхода
    unsafe {
        let mut ii = ICONINFO::default();
        GetIconInfo(hicon, &mut ii).ok()?;
        let mut dims = BITMAP::default();
        let mono = ii.hbmColor.is_invalid();
        let src = if mono { ii.hbmMask } else { ii.hbmColor };
        let ok = GetObjectW(HGDIOBJ(src.0), std::mem::size_of::<BITMAP>() as i32, Some(&mut dims as *mut _ as *mut c_void));
        if !ii.hbmColor.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(ii.hbmColor.0));
        }
        if !ii.hbmMask.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(ii.hbmMask.0));
        }
        if ok == 0 {
            return None;
        }
        let w = dims.bmWidth;
        let h = if mono { dims.bmHeight / 2 } else { dims.bmHeight };
        if w <= 0 || h <= 0 {
            return None;
        }

        // рисуем иконку с альфой на нулевой DIB
        let mut px = draw_icon(hicon, w, h, DI_NORMAL, 0)?;
        if px.chunks_exact(4).all(|p| p[3] == 0) {
            // иконка без альфа-канала: прозрачность берём из маски (DI_MASK на белом фоне)
            let mask = draw_icon(hicon, w, h, DI_MASK, 0xFF)?;
            for (p, m) in px.chunks_exact_mut(4).zip(mask.chunks_exact(4)) {
                if m[0] < 128 {
                    p[3] = 255;
                } else {
                    p.copy_from_slice(&[0, 0, 0, 0]);
                }
            }
            // пустая иконка (бывают в dll): всё прозрачно; normalize сделал бы из неё чёрный квадрат
            if px.chunks_exact(4).all(|p| p[3] == 0) {
                return None;
            }
        }
        normalize(&mut px);
        Some(Icon { w: w as u32, h: h as u32, pixels: px })
    }
}

/// Рисует иконку в DIB w*h, заполненный байтом `fill`, возвращает пиксели.
fn draw_icon(hicon: HICON, w: i32, h: i32, flags: DI_FLAGS, fill: u8) -> Option<Vec<u8>> {
    // SAFETY: DIB-секция живёт до конца функции, данные копируются до удаления
    unsafe {
        let dc: HDC = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return None;
        }
        let bmi = new_bmi(w, h);
        let mut bits: *mut c_void = std::ptr::null_mut();
        let dib = match CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(d) if !bits.is_null() => d,
            _ => {
                let _ = DeleteDC(dc);
                return None;
            }
        };
        let n = (w * h * 4) as usize;
        std::ptr::write_bytes(bits as *mut u8, fill, n);
        let old = SelectObject(dc, HGDIOBJ(dib.0));
        let r = DrawIconEx(dc, 0, 0, hicon, w, h, 0, None, flags);
        let out = if r.is_ok() { Some(std::slice::from_raw_parts(bits as *const u8, n).to_vec()) } else { None };
        SelectObject(dc, old);
        let _ = DeleteObject(HGDIOBJ(dib.0));
        let _ = DeleteDC(dc);
        out
    }
}

// ---------------------------------------------------------------- WIC

fn wic() -> Option<IWICImagingFactory> {
    // SAFETY: COM инициализирован вызывающим потоком
    match unsafe { CoCreateInstance::<_, IWICImagingFactory>(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER) } {
        Ok(f) => Some(f),
        Err(e) => {
            crate::log(&format!("icons: WIC factory: {e}"));
            None
        }
    }
}

fn copy_source(src: &IWICBitmapSource, w: u32, h: u32) -> Option<Vec<u8>> {
    let mut px = vec![0u8; (w * h * 4) as usize];
    // SAFETY: буфер ровно w*h*4, stride = w*4
    unsafe { src.CopyPixels(std::ptr::null(), w * 4, &mut px).ok()? };
    Some(px)
}

/// Декодирует PNG/ICO в 32bpp PBGRA. У ICO берём кадр под нужный размер: самый маленький из тех,
/// что не меньше want (при равных размерах кадр с альфой), иначе самый большой. want = 0: самый большой.
fn decode_file(path: &str, want: u32) -> Option<Icon> {
    let f = wic()?;
    let wp = wide(path);
    // SAFETY: COM-вызовы WIC, строки живут до конца
    unsafe {
        let dec = f
            .CreateDecoderFromFilename(
                PCWSTR(wp.as_ptr()),
                None,
                windows::Win32::Foundation::GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .ok()?;
        let count = dec.GetFrameCount().ok()?.max(1);
        let mut frames = Vec::new();
        for i in 0..count {
            if let Ok(fr) = dec.GetFrame(i) {
                let (mut w, mut h) = (0u32, 0u32);
                if fr.GetSize(&mut w, &mut h).is_ok() && w > 0 && h > 0 {
                    let rich = fr.GetPixelFormat().map(|g| g == GUID_WICPixelFormat32bppBGRA || g == GUID_WICPixelFormat32bppPBGRA).unwrap_or(false);
                    frames.push((fr, w, h, rich));
                }
            }
        }
        let sizes: Vec<(u32, u32, bool)> = frames.iter().map(|f| (f.1, f.2, f.3)).collect();
        let pick = pick_frame(&sizes, want)?;
        let (fr, w, h, _) = frames.swap_remove(pick);
        let conv = f.CreateFormatConverter().ok()?;
        conv.Initialize(&fr, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)
            .ok()?;
        let src: IWICBitmapSource = conv.cast().ok()?;
        let px = copy_source(&src, w, h)?;
        Some(Icon { w, h, pixels: px })
    }
}

/// Какой кадр ICO взять: (ширина, высота, есть ли альфа) -> номер.
fn pick_frame(sizes: &[(u32, u32, bool)], want: u32) -> Option<usize> {
    let side = |i: usize| sizes[i].0.min(sizes[i].1);
    let better = |a: usize, b: usize, smaller: bool| -> bool {
        // a лучше b?
        if side(a) != side(b) {
            return if smaller { side(a) < side(b) } else { side(a) > side(b) };
        }
        sizes[a].2 && !sizes[b].2
    };
    let mut best: Option<usize> = None;
    if want > 0 {
        for i in 0..sizes.len() {
            if side(i) >= want && best.map(|b| better(i, b, true)).unwrap_or(true) {
                best = Some(i);
            }
        }
    }
    if best.is_none() {
        for i in 0..sizes.len() {
            if best.map(|b| better(i, b, false)).unwrap_or(true) {
                best = Some(i);
            }
        }
    }
    best
}

/// Вписывает иконку в квадрат size по центру с сохранением пропорций (WIC, bicubic).
fn fit(ic: Icon, size: u32) -> Option<Icon> {
    if ic.w == size && ic.h == size {
        return Some(ic);
    }
    if ic.w == 0 || ic.h == 0 || size == 0 {
        return None;
    }
    let scale = size as f64 / ic.w.max(ic.h) as f64;
    let nw = ((ic.w as f64 * scale).round() as u32).clamp(1, size);
    let nh = ((ic.h as f64 * scale).round() as u32).clamp(1, size);
    let scaled = if nw == ic.w && nh == ic.h {
        ic.pixels.clone()
    } else {
        let f = wic()?;
        // SAFETY: ic.pixels живёт на время вызовов, результат копируется
        unsafe {
            let bmp = f
                .CreateBitmapFromMemory(ic.w, ic.h, &GUID_WICPixelFormat32bppPBGRA, ic.w * 4, &ic.pixels)
                .map_err(|e| crate::log(&format!("icons: CreateBitmapFromMemory: {e}")))
                .ok()?;
            let src: IWICBitmapSource = bmp.cast().ok()?;
            let sc = f.CreateBitmapScaler().ok()?;
            sc.Initialize(&src, nw, nh, WICBitmapInterpolationModeHighQualityCubic).ok()?;
            let s: IWICBitmapSource = sc.cast().ok()?;
            copy_source(&s, nw, nh)?
        }
    };
    let mut out = vec![0u8; (size * size * 4) as usize];
    let (ox, oy) = ((size - nw) / 2, (size - nh) / 2);
    for y in 0..nh {
        let s = (y * nw * 4) as usize;
        let d = (((y + oy) * size + ox) * 4) as usize;
        out[d..d + (nw * 4) as usize].copy_from_slice(&scaled[s..s + (nw * 4) as usize]);
    }
    Some(Icon { w: size, h: size, pixels: out })
}

// ---------------------------------------------------------------- свои иконки (icons.txt)
//
// %LOCALAPPDATA%\AquaShell\icons.txt: строки «ключ = источник». Ключ: ключ закрепления дока (путь в нижнем
// регистре или aumid:...) или путь программы. Источник: картинка PNG/ICO или «программа.exe,номер»
// (номер иконки в ресурсах, отрицательный = id ресурса). Свои картинки лежат в %LOCALAPPDATA%\AquaShell\icons.

#[cfg(test)]
thread_local! {
    /// В тестах вместо %LOCALAPPDATA%\AquaShell своя временная папка (на поток теста).
    static TEST_BASE: std::cell::RefCell<Option<std::path::PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub fn set_test_base(p: Option<std::path::PathBuf>) {
    TEST_BASE.with(|t| *t.borrow_mut() = p);
}

/// Папка данных AquaShell (создаётся).
pub fn store_dir() -> std::path::PathBuf {
    #[cfg(test)]
    if let Some(p) = TEST_BASE.with(|t| t.borrow().clone()) {
        let _ = std::fs::create_dir_all(&p);
        return p;
    }
    let dir = std::env::var("LOCALAPPDATA").map(|d| format!("{d}\\AquaShell")).unwrap_or_else(|_| ".".into());
    let _ = std::fs::create_dir_all(&dir);
    std::path::PathBuf::from(dir)
}

/// Папка своих картинок %LOCALAPPDATA%\AquaShell\icons (создаётся).
pub fn icons_dir() -> std::path::PathBuf {
    let d = store_dir().join("icons");
    let _ = std::fs::create_dir_all(&d);
    d
}

fn overrides_file() -> std::path::PathBuf {
    store_dir().join("icons.txt")
}

fn norm_key(k: &str) -> String {
    k.trim().trim_matches('"').to_lowercase()
}

fn file_name_of(p: &str) -> &str {
    p.rsplit(['\\', '/']).next().unwrap_or(p)
}

/// Ключ строки icons.txt подходит к пути: тот же путь (без учёта регистра) или тот же exe в другой папке
/// (программы с версией в пути, Discord: app-<версия>\Discord.exe).
fn key_matches(line_key: &str, path: &str) -> bool {
    if line_key.is_empty() || path.is_empty() {
        return false;
    }
    if line_key == path {
        return true;
    }
    line_key.ends_with(".exe") && path.ends_with(".exe") && file_name_of(line_key) == file_name_of(path)
}

fn parse_overrides(text: &str) -> Vec<(String, String)> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| {
            // «ключ = источник»; в путях бывает '=', поэтому сначала ищем « = »
            let (k, v) = l.split_once(" = ").or_else(|| l.split_once('='))?;
            let (k, v) = (norm_key(k), v.trim().trim_matches('"').to_string());
            (!k.is_empty() && !v.is_empty()).then_some((k, v))
        })
        .collect()
}

/// Все свои иконки: (ключ в нижнем регистре, источник).
pub fn read_overrides() -> Vec<(String, String)> {
    std::fs::read_to_string(overrides_file()).map(|t| parse_overrides(&t)).unwrap_or_default()
}

fn lookup(list: &[(String, String)], path: &str) -> Option<String> {
    let p = norm_key(path);
    if p.is_empty() {
        return None;
    }
    list.iter().find(|(k, _)| *k == p).or_else(|| list.iter().find(|(k, _)| key_matches(k, &p))).map(|(_, v)| v.clone())
}

/// Своя иконка для ключа закрепления или пути программы: источник («файл.png» или «программа.exe,номер»).
pub fn override_for(path: &str) -> Option<String> {
    lookup(&read_overrides(), path)
}

/// Задать (Some) или убрать (None) свою иконку. keys: ключ дока первым, дальше другие имена той же программы
/// (путь запуска): их старые строки тоже убираются, чтобы «Вернуть обычную» не упиралась в запись по пути.
/// false: файл не записался.
pub fn set_override(keys: &[&str], spec: Option<&str>) -> bool {
    let ks: Vec<String> = keys.iter().map(|k| norm_key(k)).filter(|k| !k.is_empty()).collect();
    let Some(first) = ks.first().cloned() else { return false };
    let mut list = read_overrides();
    list.retain(|(k, _)| !ks.iter().any(|x| key_matches(k, x)));
    if let Some(s) = spec.map(str::trim).filter(|s| !s.is_empty()) {
        list.push((first, s.to_string()));
    }
    let mut out = String::from("# Свои иконки дока AquaShell: «ключ = картинка.png» или «ключ = программа.exe,номер»\n");
    for (k, v) in &list {
        out.push_str(&format!("{k} = {v}\n"));
    }
    match std::fs::write(overrides_file(), out) {
        Ok(()) => true,
        Err(e) => {
            crate::log(&format!("icons: icons.txt не записался: {e}"));
            false
        }
    }
}

/// Источник иконки из icons.txt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IconSpec {
    /// картинка PNG/ICO (или exe/dll целиком: тогда иконка 0)
    File(String),
    /// файл с ресурсами и номер иконки (отрицательный = id ресурса)
    Res(String, i32),
}

pub fn parse_spec(s: &str) -> Option<IconSpec> {
    let s = s.trim().trim_matches('"');
    if s.is_empty() {
        return None;
    }
    if let Some((f, i)) = s.rsplit_once(',') {
        if let Ok(n) = i.trim().parse::<i32>() {
            let f = f.trim().trim_matches('"');
            if !f.is_empty() {
                return Some(IconSpec::Res(f.to_string(), n));
            }
        }
    }
    Some(IconSpec::File(s.to_string()))
}

/// Строка источника для иконки из ресурсов.
pub fn res_spec(file: &str, index: i32) -> String {
    format!("{file},{index}")
}

fn ext_of(p: &str) -> String {
    std::path::Path::new(p).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default()
}

/// Файл с иконками в ресурсах (exe, dll и родня).
pub fn is_res_file(p: &str) -> bool {
    matches!(ext_of(p).as_str(), "exe" | "dll" | "icl" | "cpl" | "ocx" | "scr" | "mun")
}

/// Иконка по источнику из icons.txt, вписанная в квадрат size.
pub fn from_spec(spec: &str, size: u32) -> Option<Icon> {
    match parse_spec(spec)? {
        IconSpec::Res(f, i) => from_resource(&f, i, size),
        IconSpec::File(f) if is_res_file(&f) => from_resource(&f, 0, size),
        IconSpec::File(f) => from_file(&f, size),
    }
}

/// Сколько иконок в ресурсах файла (ExtractIconExW с номером -1).
pub fn resource_count(file: &str) -> u32 {
    if !std::path::Path::new(file).exists() {
        return 0;
    }
    let w = wide(file);
    // SAFETY: строка с нулём на конце, указатели на иконки не передаём (только подсчёт)
    unsafe { ExtractIconExW(PCWSTR(w.as_ptr()), -1, None, None, 0) }
}

/// Иконка номер index из ресурсов exe/dll размером size. SHDefExtractIconW отдаёт нужный размер
/// (до 256, из кадра PNG внутри ресурса); если не вышло, ExtractIconExW (только 32 px) и растяжение.
pub fn from_resource(file: &str, index: i32, size: u32) -> Option<Icon> {
    if size == 0 {
        return None;
    }
    let w = wide(file);
    let px = size.clamp(16, 256);
    // SAFETY: HICON принадлежит нам и уничтожается после копирования пикселей
    unsafe {
        let mut large = HICON::default();
        let hr = SHDefExtractIconW(PCWSTR(w.as_ptr()), index, 0, Some(&mut large), None, px & 0xFFFF);
        if hr != windows::Win32::Foundation::S_OK || large.is_invalid() {
            large = HICON::default();
            let n = ExtractIconExW(PCWSTR(w.as_ptr()), index, Some(&mut large), None, 1);
            if n == 0 || large.is_invalid() {
                return None;
            }
        }
        let ic = hicon_to_icon(large);
        let _ = DestroyIcon(large);
        fit(ic?, size)
    }
}

fn expand_env(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(a) = rest.find('%') {
        out.push_str(&rest[..a]);
        let after = &rest[a + 1..];
        match after.find('%') {
            Some(b) => {
                let name = &after[..b];
                match std::env::var(name) {
                    Ok(v) if !name.is_empty() => out.push_str(&v),
                    _ => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[b + 1..];
            }
            None => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Ярлык .lnk: (цель, файл иконки и номер, если заданы в ярлыке).
pub fn link_info(lnk: &str) -> Option<(String, Option<(String, i32)>)> {
    // SAFETY: COM инициализирован вызывающим потоком; буферы с запасом
    unsafe {
        let sl: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
        let pf: IPersistFile = sl.cast().ok()?;
        let w = wide(lnk);
        pf.Load(PCWSTR(w.as_ptr()), STGM_READ).ok()?;
        let mut buf = [0u16; 1024];
        let target = match sl.GetPath(&mut buf, std::ptr::null_mut(), 0) {
            Ok(()) => {
                let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
                expand_env(&String::from_utf16_lossy(&buf[..end]))
            }
            Err(_) => String::new(),
        };
        let mut ibuf = [0u16; 1024];
        let mut idx = 0i32;
        let icon = match sl.GetIconLocation(&mut ibuf, &mut idx) {
            Ok(()) => {
                let end = ibuf.iter().position(|&c| c == 0).unwrap_or(ibuf.len());
                let p = expand_env(&String::from_utf16_lossy(&ibuf[..end]));
                (!p.trim().is_empty()).then_some((p, idx))
            }
            Err(_) => None,
        };
        Some((target, icon))
    }
}

/// Файлы с иконками в ресурсах для программы: сам exe, цель ярлыка, файл иконки ярлыка (без повторов).
pub fn resource_files(paths: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |p: String| {
        let p = p.trim().trim_matches('"').to_string();
        if !p.is_empty() && is_res_file(&p) && std::path::Path::new(&p).exists() && !out.iter().any(|x| x.eq_ignore_ascii_case(&p)) {
            out.push(p);
        }
    };
    for p in paths {
        if ext_of(p) == "lnk" {
            if let Some((t, icon)) = link_info(p) {
                add(t);
                if let Some((f, _)) = icon {
                    add(f);
                }
            }
        } else {
            add(p.to_string());
        }
    }
    out
}

/// Картинки PNG/ICO из папки icons по имени.
pub fn folder_icons() -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(icons_dir())
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file() && matches!(ext_of(&p.to_string_lossy()).as_str(), "png" | "ico"))
                .map(|p| p.to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    v.sort_by_key(|p| file_name_of(p).to_lowercase());
    v
}

/// Сохранить иконку в PNG (обычная альфа, как ждут программы просмотра). false: не вышло.
pub fn save_png(ic: &Icon, path: &str) -> bool {
    if ic.w == 0 || ic.h == 0 || ic.pixels.len() < (ic.w * ic.h * 4) as usize {
        return false;
    }
    let mut out = ic.pixels.clone();
    for p in out.chunks_exact_mut(4) {
        let a = p[3] as u32;
        if a > 0 && a < 255 {
            for c in &mut p[..3] {
                *c = ((*c as u32 * 255 + a / 2) / a).min(255) as u8;
            }
        }
    }
    let Some(f) = wic() else { return false };
    // SAFETY: COM-вызовы WIC, буфер живёт до конца
    let r = unsafe {
        (|| -> windows::core::Result<()> {
            let stream = f.CreateStream()?;
            stream.InitializeFromFilename(&windows::core::HSTRING::from(path), windows::Win32::Foundation::GENERIC_WRITE.0)?;
            let enc = f.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
            enc.Initialize(&stream, WICBitmapEncoderNoCache)?;
            let mut frame = None;
            let mut bag = None;
            enc.CreateNewFrame(&mut frame, &mut bag)?;
            let frame = frame.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_POINTER))?;
            frame.Initialize(bag.as_ref())?;
            frame.SetSize(ic.w, ic.h)?;
            let mut fmt = GUID_WICPixelFormat32bppBGRA;
            frame.SetPixelFormat(&mut fmt)?;
            frame.WritePixels(ic.h, ic.w * 4, &out)?;
            frame.Commit()?;
            enc.Commit()?;
            Ok(())
        })()
    };
    if let Err(e) = r {
        crate::log(&format!("icons: PNG {path} не сохранился: {e}"));
        let _ = std::fs::remove_file(path);
        return false;
    }
    true
}

/// Свободное имя в папке icons: «имя.png», «имя 2.png», ...
fn free_name(dir: &std::path::Path, stem: &str, ext: &str) -> std::path::PathBuf {
    let stem: String = stem.chars().map(|c| if "<>:\"/\\|?*".contains(c) { '_' } else { c }).collect();
    let stem = if stem.trim().is_empty() { "icon".to_string() } else { stem };
    let mut p = dir.join(format!("{stem}.{ext}"));
    let mut n = 2;
    while p.exists() {
        p = dir.join(format!("{stem} {n}.{ext}"));
        n += 1;
    }
    p
}

/// Добавить файл в папку icons: PNG/ICO копируется (тот же файл второй раз не копируется), из EXE/DLL
/// сохраняется его главная иконка 256 px в PNG (программу целиком копировать незачем).
/// Ok: путь картинки в папке icons. Err: текст для человека.
pub fn import_file(src: &str) -> Result<String, String> {
    let sp = std::path::Path::new(src);
    if !sp.is_file() {
        return Err("Это не файл".into());
    }
    let dir = icons_dir();
    let stem = sp.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = ext_of(src);
    match ext.as_str() {
        "png" | "ico" => {
            if sp.parent().map(|p| p == dir.as_path()).unwrap_or(false) {
                return Ok(src.to_string());
            }
            if decode_file(src, 32).is_none() {
                return Err("Картинка не читается".into());
            }
            // такой же файл уже есть: берём его
            let data = std::fs::read(src).map_err(|_| "Файл не читается".to_string())?;
            let same = dir.join(format!("{stem}.{ext}"));
            if std::fs::read(&same).map(|d| d == data).unwrap_or(false) {
                return Ok(same.to_string_lossy().into_owned());
            }
            let dst = free_name(&dir, &stem, &ext);
            std::fs::write(&dst, &data).map_err(|_| "Не удалось скопировать в папку icons".to_string())?;
            Ok(dst.to_string_lossy().into_owned())
        }
        e if is_res_file(src) && e != "mun" => {
            let ic = from_resource(src, 0, 256).ok_or_else(|| "В этом файле нет иконок".to_string())?;
            let dst = free_name(&dir, &stem, "png");
            if save_png(&ic, &dst.to_string_lossy()) {
                Ok(dst.to_string_lossy().into_owned())
            } else {
                Err("Не удалось сохранить картинку".into())
            }
        }
        _ => Err("Подходят только PNG, ICO и EXE".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

    fn init() {
        // SAFETY: инициализация COM в потоке теста (повторный вызов безвреден)
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
    }

    #[test]
    fn explorer_icon() {
        init();
        let ic = for_path("C:\\Windows\\explorer.exe", 128).expect("icon");
        assert_eq!((ic.w, ic.h), (128, 128));
        assert_eq!(ic.pixels.len(), 128 * 128 * 4);
        assert!(ic.pixels.chunks_exact(4).any(|p| p[3] > 0 && p[3] < 255));
        assert!(ic.pixels.chunks_exact(4).all(|p| p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]));
    }

    #[test]
    fn recycle_bin() {
        init();
        let ic = for_path("::{645FF040-5081-101B-9F08-00AA002F954E}", 128).expect("bin");
        assert_eq!((ic.w, ic.h), (128, 128));
    }

    #[test]
    fn names() {
        init();
        let n = display_name("C:\\Windows\\explorer.exe");
        println!("name = {n}");
        assert!(!n.is_empty());
        assert!(!display_name("C:\\Windows\\System32\\notepad.exe").is_empty());
    }

    #[test]
    fn file_png() {
        init();
        let mut cands = vec!["C:\\MyDockFinder\\icons\\mac-icon\\app\\Finder.png".to_string()];
        if let Ok(rd) = std::fs::read_dir("C:\\Windows\\Web\\Wallpaper\\Windows") {
            for e in rd.flatten() {
                cands.push(e.path().to_string_lossy().into_owned());
            }
        }
        let p = cands.into_iter().find(|p| std::path::Path::new(p).exists());
        let Some(p) = p else { return };
        let ic = from_file(&p, 96).expect("png");
        assert_eq!((ic.w, ic.h), (96, 96));
    }

    #[test]
    fn window_icon_none_for_bad_hwnd() {
        init();
        assert!(for_window(0, 64).is_none());
    }

    /// Своя временная папка вместо %LOCALAPPDATA%\AquaShell (настоящая не трогается).
    fn temp_base(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("aquashell_icons_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).expect("временная папка");
        set_test_base(Some(p.clone()));
        p
    }

    fn premul_ok(ic: &Icon) -> bool {
        ic.pixels.chunks_exact(4).all(|p| p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3])
    }

    /// Квадрат side x side: цветной круг на прозрачном фоне (premultiplied).
    fn disc(side: u32, rgb: (u8, u8, u8)) -> Icon {
        let mut px = vec![0u8; (side * side * 4) as usize];
        let c = side as f32 / 2.0;
        for y in 0..side {
            for x in 0..side {
                let d = ((x as f32 + 0.5 - c).powi(2) + (y as f32 + 0.5 - c).powi(2)).sqrt();
                let a = ((c - 1.0 - d).clamp(0.0, 1.0) * 255.0) as u32;
                let i = ((y * side + x) * 4) as usize;
                px[i] = (rgb.2 as u32 * a / 255) as u8;
                px[i + 1] = (rgb.1 as u32 * a / 255) as u8;
                px[i + 2] = (rgb.0 as u32 * a / 255) as u8;
                px[i + 3] = a as u8;
            }
        }
        Icon { w: side, h: side, pixels: px }
    }

    /// ICO из PNG-кадров (формат Vista): заголовок, каталог, данные.
    fn write_ico(path: &std::path::Path, pngs: &[(u32, Vec<u8>)]) {
        let mut out = Vec::new();
        out.extend_from_slice(&[0, 0, 1, 0]);
        out.extend_from_slice(&(pngs.len() as u16).to_le_bytes());
        let mut off = 6 + 16 * pngs.len() as u32;
        for (side, data) in pngs {
            let b = if *side >= 256 { 0 } else { *side as u8 };
            out.extend_from_slice(&[b, b, 0, 0]);
            out.extend_from_slice(&1u16.to_le_bytes());
            out.extend_from_slice(&32u16.to_le_bytes());
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
            out.extend_from_slice(&off.to_le_bytes());
            off += data.len() as u32;
        }
        for (_, data) in pngs {
            out.extend_from_slice(data);
        }
        std::fs::write(path, out).expect("ico");
    }

    #[test]
    fn spec_parse() {
        assert_eq!(parse_spec("C:\\a\\b.png"), Some(IconSpec::File("C:\\a\\b.png".into())));
        assert_eq!(parse_spec(" C:\\Windows\\explorer.exe,3 "), Some(IconSpec::Res("C:\\Windows\\explorer.exe".into(), 3)));
        assert_eq!(parse_spec("\"C:\\x y\\shell32.dll\",-16"), Some(IconSpec::Res("C:\\x y\\shell32.dll".into(), -16)));
        // запятая в имени файла, но без номера: это файл
        assert_eq!(parse_spec("C:\\a,b\\c.png"), Some(IconSpec::File("C:\\a,b\\c.png".into())));
        assert_eq!(parse_spec("  "), None);
        assert_eq!(res_spec("C:\\a.exe", 7), "C:\\a.exe,7");
        assert!(is_res_file("C:\\A.EXE") && is_res_file("x.dll") && !is_res_file("x.png"));
    }

    #[test]
    fn ico_frame_pick() {
        let f = [(16, 16, true), (32, 32, false), (32, 32, true), (256, 256, true), (48, 48, true)];
        assert_eq!(pick_frame(&f, 32), Some(2), "32 с альфой");
        assert_eq!(pick_frame(&f, 40), Some(4), "ближайший не меньше");
        assert_eq!(pick_frame(&f, 100), Some(3));
        assert_eq!(pick_frame(&f, 512), Some(3), "больше нет: самый большой");
        assert_eq!(pick_frame(&f, 0), Some(3));
        assert_eq!(pick_frame(&[], 32), None);
    }

    #[test]
    fn overrides_roundtrip() {
        init();
        let base = temp_base("ovr");
        assert_eq!(override_for("c:\\x\\a.exe"), None, "файла ещё нет");
        assert!(set_override(&["C:\\Apps\\Telegram\\Telegram.exe"], Some("C:\\pics\\tg.png")));
        assert!(set_override(&["aumid:microsoft.windowscalculator_8wekyb3d8bbwe!app"], Some("C:\\Windows\\System32\\shell32.dll,12")));
        assert!(set_override(&["c:\\users\\me\\desktop\\blender.lnk", "C:\\Program Files\\Blender\\blender.exe"], Some("C:\\pics\\b=1.ico")));
        let text = std::fs::read_to_string(base.join("icons.txt")).expect("icons.txt");
        assert!(text.starts_with('#'));
        assert!(text.contains("c:\\apps\\telegram\\telegram.exe = C:\\pics\\tg.png"), "{text}");
        // регистр ключа не важен, путь источника сохраняется как есть
        assert_eq!(override_for("C:\\APPS\\TELEGRAM\\TELEGRAM.EXE").as_deref(), Some("C:\\pics\\tg.png"));
        // тот же exe в другой папке (обновление с версией в пути)
        assert_eq!(override_for("c:\\apps\\telegram-2\\telegram.exe").as_deref(), Some("C:\\pics\\tg.png"));
        assert_eq!(override_for("aumid:Microsoft.WindowsCalculator_8wekyb3d8bbwe!App").as_deref(), Some("C:\\Windows\\System32\\shell32.dll,12"));
        assert_eq!(override_for("c:\\users\\me\\desktop\\blender.lnk").as_deref(), Some("C:\\pics\\b=1.ico"), "знак = в источнике");
        assert_eq!(override_for("c:\\other.exe"), None);
        // замена: одна строка на программу
        assert!(set_override(&["c:\\apps\\telegram\\telegram.exe"], Some("C:\\Windows\\explorer.exe,0")));
        assert_eq!(read_overrides().iter().filter(|(k, _)| k.ends_with("telegram.exe")).count(), 1);
        assert_eq!(override_for("c:\\apps\\telegram\\telegram.exe").as_deref(), Some("C:\\Windows\\explorer.exe,0"));
        // «Вернуть обычную» по ключу ярлыка убирает и запись по пути программы
        std::fs::write(base.join("icons.txt"), format!("{}c:\\program files\\blender\\blender.exe = C:\\old.png\n", std::fs::read_to_string(base.join("icons.txt")).unwrap())).unwrap();
        assert!(set_override(&["c:\\users\\me\\desktop\\blender.lnk", "C:\\Program Files\\Blender\\blender.exe"], None));
        assert_eq!(override_for("c:\\users\\me\\desktop\\blender.lnk"), None);
        assert_eq!(override_for("c:\\program files\\blender\\blender.exe"), None);
        assert_eq!(read_overrides().len(), 2, "остальные строки на месте");
        // руками написанный файл: комментарии, пустые строки, без пробелов вокруг =
        std::fs::write(base.join("icons.txt"), "# заметка\n\nC:\\A\\B.exe=C:\\i.png\n  broken line\n").unwrap();
        assert_eq!(override_for("c:\\a\\b.exe").as_deref(), Some("C:\\i.png"));
        assert_eq!(read_overrides().len(), 1);
        set_test_base(None);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn load_png_ico_res() {
        init();
        let base = temp_base("load");
        // exe,номер: иконки из ресурсов нужного размера, premultiplied
        let shell32 = "C:\\Windows\\System32\\shell32.dll";
        let n = resource_count(shell32);
        assert!(n > 100, "в shell32 {n} иконок");
        assert_eq!(resource_count("C:\\nope\\nope.exe"), 0);
        for (spec, size) in [(res_spec(shell32, 3), 64u32), (res_spec("C:\\Windows\\explorer.exe", 0), 256), (format!("{shell32},-16"), 48)] {
            let ic = from_spec(&spec, size).unwrap_or_else(|| panic!("{spec}"));
            assert_eq!((ic.w, ic.h), (size, size), "{spec}");
            assert!(ic.pixels.chunks_exact(4).any(|p| p[3] > 200), "{spec}: пусто");
            assert!(premul_ok(&ic), "{spec}: не premultiplied");
        }
        // exe без номера = иконка 0
        assert!(from_spec("C:\\Windows\\explorer.exe", 32).is_some());
        assert!(from_spec("C:\\Windows\\System32\\shell32.dll,99999", 32).is_none());
        // пустая иконка в dll (imageres 0 в Windows 11): None или с прозрачностью, но не чёрный квадрат
        if let Some(ic) = from_spec("C:\\Windows\\System32\\imageres.dll,0", 48) {
            assert!(ic.pixels.chunks_exact(4).any(|p| p[3] < 255), "сплошной квадрат");
        }

        // PNG: сохраняем и читаем обратно, альфа и premultiplied сохраняются
        let src = disc(200, (40, 160, 255));
        let png = base.join("disc.png");
        assert!(save_png(&src, &png.to_string_lossy()));
        let ic = from_spec(&png.to_string_lossy(), 64).expect("png");
        assert_eq!((ic.w, ic.h), (64, 64));
        assert!(premul_ok(&ic));
        let center = &ic.pixels[((32 * 64 + 32) * 4) as usize..][..4];
        assert!(center[3] == 255 && center[0] > 200 && center[2] < 70, "центр {center:?}");
        assert_eq!(ic.pixels[3], 0, "угол прозрачный");

        // ICO: кадр под размер (красный 32, синий 256)
        let p32 = base.join("r32.png");
        let p256 = base.join("b256.png");
        assert!(save_png(&disc(32, (255, 0, 0)), &p32.to_string_lossy()));
        assert!(save_png(&disc(256, (0, 0, 255)), &p256.to_string_lossy()));
        let ico = base.join("two.ico");
        write_ico(&ico, &[(32, std::fs::read(&p32).unwrap()), (256, std::fs::read(&p256).unwrap())]);
        let small = decode_file(&ico.to_string_lossy(), 32).expect("ico 32");
        assert_eq!((small.w, small.h), (32, 32));
        let big = decode_file(&ico.to_string_lossy(), 128).expect("ico 128");
        assert_eq!((big.w, big.h), (256, 256));
        let ic = from_spec(&ico.to_string_lossy(), 24).expect("ico 24");
        let c = &ic.pixels[((12 * 24 + 12) * 4) as usize..][..4];
        assert!(c[2] > 200 && c[0] < 40, "на 24 px берётся красный кадр 32: {c:?}");
        let ic = from_spec(&ico.to_string_lossy(), 128).expect("ico 128");
        let c = &ic.pixels[((64 * 128 + 64) * 4) as usize..][..4];
        assert!(c[0] > 200 && c[2] < 40, "на 128 px берётся синий кадр 256: {c:?}");
        set_test_base(None);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn import_into_folder() {
        init();
        let base = temp_base("import");
        let outside = std::env::temp_dir().join(format!("aquashell_icons_src_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&outside);
        let png = outside.join("Моя иконка.png");
        assert!(save_png(&disc(64, (255, 200, 0)), &png.to_string_lossy()));
        assert!(folder_icons().is_empty());
        assert!(base.join("icons").is_dir(), "папка icons создаётся");
        let a = import_file(&png.to_string_lossy()).expect("png");
        assert!(a.ends_with("icons\\Моя иконка.png"), "{a}");
        // тот же файл второй раз: не копируется
        assert_eq!(import_file(&png.to_string_lossy()).expect("png 2"), a);
        // другой файл с тем же именем: новое имя
        assert!(save_png(&disc(64, (0, 200, 0)), &png.to_string_lossy()));
        let b = import_file(&png.to_string_lossy()).expect("png 3");
        assert!(b.ends_with("Моя иконка 2.png"), "{b}");
        // exe: главная иконка в PNG 256
        let e = import_file("C:\\Windows\\explorer.exe").expect("exe");
        assert!(e.ends_with("icons\\explorer.png"), "{e}");
        let ic = decode_file(&e, 0).expect("png из exe");
        assert_eq!((ic.w, ic.h), (256, 256));
        // уже в папке icons: как есть
        assert_eq!(import_file(&e).expect("свой"), e);
        // не картинка
        let txt = outside.join("note.txt");
        std::fs::write(&txt, "x").unwrap();
        assert!(import_file(&txt.to_string_lossy()).is_err());
        let bad = outside.join("bad.png");
        std::fs::write(&bad, "not a png").unwrap();
        assert!(import_file(&bad.to_string_lossy()).is_err());
        assert!(import_file("C:\\nope\\nope.png").is_err());
        let list = folder_icons();
        assert_eq!(list.len(), 3, "{list:?}");
        assert!(list[0].ends_with("explorer.png"), "по имени: {list:?}");
        set_test_base(None);
        let _ = std::fs::remove_dir_all(&base);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn lnk_and_sources() {
        init();
        let files = resource_files(&["C:\\Windows\\explorer.exe", "c:\\windows\\EXPLORER.EXE", "C:\\nope.exe", "shell:AppsFolder\\x!y"]);
        assert_eq!(files, vec!["C:\\Windows\\explorer.exe".to_string()]);
        // ярлык из меню Пуск (если есть): цель находится
        let pd = std::env::var("ProgramData").unwrap_or_else(|_| "C:\\ProgramData".into());
        let dir = format!("{pd}\\Microsoft\\Windows\\Start Menu\\Programs");
        let lnk = std::fs::read_dir(&dir).ok().and_then(|rd| {
            rd.flatten().map(|e| e.path()).find(|p| p.extension().map(|x| x.eq_ignore_ascii_case("lnk")).unwrap_or(false) && link_info(&p.to_string_lossy()).map(|(t, _)| t.to_lowercase().ends_with(".exe") && std::path::Path::new(&t).exists()).unwrap_or(false))
        });
        if let Some(l) = lnk {
            let l = l.to_string_lossy().into_owned();
            let f = resource_files(&[&l]);
            println!("ярлык {l}: {f:?}");
            assert!(!f.is_empty());
        }
        assert_eq!(expand_env("%WINDIR%\\x"), format!("{}\\x", std::env::var("WINDIR").unwrap()));
        assert_eq!(expand_env("50%"), "50%");
        assert_eq!(expand_env("%NO_SUCH_VAR_AQ%\\y"), "%NO_SUCH_VAR_AQ%\\y");
    }
}
