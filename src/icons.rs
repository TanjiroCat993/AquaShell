//! Иконки приложений для дока в высоком разрешении.
//! Для упакованных программ берём логотип из AppxManifest или AppsFolder по AUMID.
//! Для exe/dll берём самый крупный кадр основной группы RT_GROUP_ICON (до 256 px, включая PNG),
//! у системных программ ищем ресурсы и в SystemResources\*.mun.
//! Запасной путь по exe/AUMID запрашивает 256 px у IShellItemImageFactory. Для окон хостов читаем HICON.
//! Для дока выбираем оформление по альфе и цвету краёв. Для исходных значков оболочки
//! вырезаем маленькое содержимое из большого прозрачного квадрата.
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
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::{
    ExtractIconExW, IShellItem, IShellItemImageFactory, IShellLinkW, SHCreateItemFromParsingName, SHDefExtractIconW,
    ShellLink, SIGDN_NORMALDISPLAY, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, DrawIconEx, GetClassLongPtrW, GetIconInfo, SendMessageTimeoutW, DI_FLAGS, DI_MASK, DI_NORMAL, GCLP_HICON, GCLP_HICONSM, HICON,
    ICONINFO, ICON_BIG, ICON_SMALL, ICON_SMALL2, SMTO_ABORTIFHUNG, SMTO_BLOCK, WM_GETICON,
};

#[path = "icon_palette.rs"]
mod palette;
pub use palette::{IconMode, IconLook, parse_rgb, rgb_hex, choose_custom_color, render as style_icon};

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
/// Сначала родной значок программы в самом крупном размере (native_icon), потом оболочка.
pub fn for_path(path: &str, size: u32) -> Option<Icon> {
    if size == 0 {
        return None;
    }
    // Корзина и Finder (explorer.exe) остаются в обычном виде, без подложки squircle
    let plain = {
        let l = path.trim().trim_matches('"').to_lowercase().replace('/', "\\");
        l.starts_with("::{645ff040") || l.ends_with("\\windows\\explorer.exe")
    };
    if plain {
        return load_path_icon(path, size, fit_content);
    }
    mdf_runpng(path, size).or_else(|| load_path_icon(path, size, fit_dock))
}

const MDF_RUNPNG: &str = "C:\\MyDockFinder\\runpng";

/// Картинка из MyDockFinder (runpng) с именем exe (ayugram.exe -> ayugram.png).
fn mdf_runpng(path: &str, size: u32) -> Option<Icon> {
    let p = path.trim().trim_matches('"');
    if !p.to_lowercase().ends_with(".exe") {
        return None;
    }
    let stem = file_name_of(p).rsplit_once('.')?.0.to_lowercase();
    if stem.is_empty() || stem.contains(['/', '\\', ':']) {
        return None;
    }
    let f = format!("{MDF_RUNPNG}\\{stem}.png");
    if !std::path::Path::new(&f).is_file() {
        return None;
    }
    from_file_plain(&f, size)
}

/// Значок исходной формы для компактных списков приложений.
pub(crate) fn for_path_original(path: &str, size: u32) -> Option<Icon> {
    load_path_icon(path, size, finish)
}

fn load_path_icon(path: &str, size: u32, prepare: fn(Icon, u32) -> Option<Icon>) -> Option<Icon> {
    if size == 0 {
        return None;
    }
    native_icon(path, size)
        .and_then(|ic| prepare(ic, size))
        .map(|ic| sourced(ic, file_name_of(path), "ресурс программы, пакета или ярлыка"))
        .or_else(|| {
            shell_icon(path, size.max(256), size)
                .and_then(|ic| prepare(ic, size))
                .map(|ic| sourced(ic, file_name_of(path), "оболочка Windows"))
        })
}

/// Иконка упакованного (UWP/MSIX) приложения по AppUserModelID: логотип из ресурсов пакета, потом оболочка.
pub fn for_aumid(aumid: &str, size: u32) -> Option<Icon> {
    if size == 0 {
        return None;
    }
    package_logo_for_aumid(aumid, size)
        .and_then(|ic| fit_dock(ic, size))
        .map(|ic| sourced(ic, aumid, "логотип пакета AUMID"))
        .or_else(|| {
            shell_icon(&format!("shell:AppsFolder\\{aumid}"), size.max(256), size)
                .and_then(|ic| fit_dock(ic, size))
                .map(|ic| sourced(ic, aumid, "AppsFolder по AUMID"))
        })
}

fn sourced(icon: Icon, _name: &str, _source: &str) -> Icon {
    #[cfg(debug_assertions)]
    crate::log(&format!("значок {_name}: {_source}"));
    icon
}

/// Как было до третьей очереди: только оболочка, без вырезания (для сравнения в тестах).
#[cfg(test)]
pub fn for_path_shell_only(path: &str, size: u32) -> Option<Icon> {
    let item = shell_item(path)?;
    let factory: IShellItemImageFactory = item.cast().ok()?;
    let hbm = unsafe { factory.GetImage(SIZE { cx: size as i32, cy: size as i32 }, SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK) }.ok()?;
    let ic = bitmap_to_icon(hbm);
    unsafe {
        let _ = DeleteObject(HGDIOBJ(hbm.0));
    }
    fit(ic?, size)
}

/// Иконка самого окна (WM_GETICON / иконка класса).
pub fn for_window(hwnd: isize, size: u32) -> Option<Icon> {
    if size == 0 || hwnd == 0 {
        return None;
    }
    let h = HWND(hwnd as *mut c_void);
    let dpi = unsafe { GetDpiForWindow(h) };
    let read_window = |which| {
        let mut value = 0usize;
        let result = unsafe {
            SendMessageTimeoutW(h, WM_GETICON, WPARAM(which as usize), LPARAM(dpi as isize), SMTO_ABORTIFHUNG | SMTO_BLOCK, 50, Some(&mut value))
        };
        (result.0 != 0 && value != 0).then_some(value)
    };
    let read_class = |which| {
        let value = unsafe { GetClassLongPtrW(h, which) } as usize;
        (value != 0).then_some(value)
    };
    let handle = read_window(ICON_BIG)
        .or_else(|| read_class(GCLP_HICON))
        .or_else(|| read_window(ICON_SMALL2))
        .or_else(|| read_window(ICON_SMALL))
        .or_else(|| read_class(GCLP_HICONSM))?;
    let ic = hicon_to_icon(HICON(handle as *mut c_void))?;
    let icon = fit_dock(ic, size)?;
    #[cfg(debug_assertions)]
    crate::log(&format!("значок окна {hwnd:#x}: WM_GETICON или класс окна"));
    Some(icon)
}

/// Обычная картинка PNG/ICO с автоматическим оформлением для дока.
pub fn from_file(path: &str, size: u32) -> Option<Icon> {
    read_icon_file(path, size).and_then(|ic| fit_dock(ic, size))
}

/// Готовая картинка, вписанная в плитку по видимым границам с исходными пропорциями.
pub fn from_file_plain(path: &str, size: u32) -> Option<Icon> {
    read_icon_file(path, size).and_then(|ic| fit_content(ic, size))
}

fn read_icon_file(path: &str, size: u32) -> Option<Icon> {
    if size == 0 {
        return None;
    }
    decode_file(path, size).or_else(|| {
        crate::log(&format!("icons: не удалось прочитать файл {path}"));
        None
    })
}

/// Человеческое имя приложения: FileDescription из ресурсов версии exe, иначе имя ярлыка/файла без расширения.
/// Для "shell:AppsFolder\\<aumid>" или AUMID: отображаемое имя пакета.
pub fn display_name(path_or_aumid: &str) -> String {
    // Окно Windhawk работает внутри встроенного VSCodium, и exe называет себя «VSCodium».
    if path_or_aumid.to_lowercase().contains("\\windhawk\\") {
        return "Windhawk".into();
    }
    pretty_name(display_name_raw(path_or_aumid))
}

/// Короткие человеческие имена вместо длинных описаний из exe (общая таблица для дока, строки меню и микшера).
fn pretty_name(n: String) -> String {
    let l = n.to_lowercase();
    if l.contains("yandex") && (l.contains("alice") || l.contains("voice assistant") || l == "yandex" || l.contains("browser")) {
        return "Яндекс Браузер".into();
    }
    n
}

fn display_name_raw(path_or_aumid: &str) -> String {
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

fn shell_icon(path: &str, request: u32, size: u32) -> Option<Icon> {
    if size == 0 {
        return None;
    }
    let item = shell_item(path)?;
    let factory: IShellItemImageFactory = item.cast().ok()?;
    // SAFETY: возвращённый HBITMAP принадлежит нам и удаляется ниже
    let get = |px: u32| unsafe { factory.GetImage(SIZE { cx: px as i32, cy: px as i32 }, SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK) };
    let hbm = get(request).or_else(|e| if request != size { get(size) } else { Err(e) }).ok()?;
    let ic = bitmap_to_icon(hbm);
    // SAFETY: bitmap больше не нужен
    unsafe {
        let _ = DeleteObject(HGDIOBJ(hbm.0));
    }
    ic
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

pub(crate) fn hicon_to_icon(hicon: HICON) -> Option<Icon> {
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
            let mut px = copy_source(&s, nw, nh)?;
            // бикубическое уменьшение даёт выбросы у краёв: цвет не может быть больше альфы (premultiplied)
            for p in px.chunks_exact_mut(4) {
                let a = p[3];
                for c in &mut p[..3] {
                    *c = (*c).min(a);
                }
            }
            px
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

// ---------------------------------------------------------------- маленький значок в большом квадрате

// Правая и нижняя границы не включаются.
type IconBounds = (u32, u32, u32, u32);

/// Границы видимого содержимого (альфа > 8).
fn content_box(ic: &Icon) -> Option<IconBounds> {
    alpha_box(ic, 8)
}

fn alpha_box(ic: &Icon, threshold: u8) -> Option<IconBounds> {
    let (mut l, mut t, mut r, mut b) = (u32::MAX, u32::MAX, 0u32, 0u32);
    for y in 0..ic.h {
        for x in 0..ic.w {
            if icon_pixel(ic, x, y)[3] > threshold {
                l = l.min(x);
                t = t.min(y);
                r = r.max(x + 1);
                b = b.max(y + 1);
            }
        }
    }
    (r > l && b > t).then_some((l, t, r, b))
}

#[derive(Debug, PartialEq, Eq)]
enum IconShape {
    Rounded,
    Square,
    ExtendEdges { bounds: IconBounds, color: [u8; 3] },
    Tile,
}

const CONTOUR_ALPHA: u8 = 191;
const OPAQUE_ALPHA: u8 = 240;

fn icon_pixel(ic: &Icon, x: u32, y: u32) -> &[u8] {
    let start = (y as usize * ic.w as usize + x as usize) * 4;
    &ic.pixels[start..start + 4]
}

/// Признаки скруглённого квадрата: симметричные срезы углов и широкие стороны.
/// Проверяем силуэт по альфе, чтобы отличить его от круга.
fn already_rounded_square(ic: &Icon, (l, t, r, b): IconBounds) -> bool {
    let (w, h) = ((r - l) as f32, (b - t) as f32);
    if w.min(h) < 8.0 || (w - h).abs() > w.max(h) * 0.06 {
        return false;
    }
    let solid = |x: f32, y: f32| {
        let x = l + ((0.5 + 0.5 * x) * w) as u32;
        let y = t + ((0.5 + 0.5 * y) * h) as u32;
        icon_pixel(ic, x, y)[3] > CONTOUR_ALPHA
    };
    [-1.0, 1.0].into_iter().all(|x| {
        [-1.0, 1.0].into_iter().all(|y| {
            let corner_x = if x < 0.0 { l } else { r - 1 };
            let corner_y = if y < 0.0 { t } else { b - 1 };
            solid(0.76 * x, 0.76 * y) && solid(0.92 * x, 0.50 * y)
                && solid(0.50 * x, 0.92 * y) && icon_pixel(ic, corner_x, corner_y)[3] <= CONTOUR_ALPHA
        })
    })
}

/// Берём первые непрозрачные пиксели вдоль каждой стороны, пропуская углы.
/// Небольшая глубина поиска позволяет захватить фон у неровной границы.
fn uniform_edge_color(ic: &Icon, (l, t, r, b): IconBounds) -> Option<[u8; 3]> {
    let (w, h) = (r - l, b - t);
    let mut samples = Vec::new();
    for edge in 0..4 {
        let (length, depth) = if edge < 2 { (w, h) } else { (h, w) };
        let span = length / 10..length - length / 10;
        let before = samples.len();
        for i in span.clone() {
            for d in 0..depth.div_ceil(16) {
                let (x, y) = match edge {
                    0 => (l + i, t + d),
                    1 => (l + i, b - 1 - d),
                    2 => (l + d, t + i),
                    _ => (r - 1 - d, t + i),
                };
                let p = icon_pixel(ic, x, y);
                if p[3] >= OPAQUE_ALPHA {
                    let a = u16::from(p[3]);
                    samples.push([p[0], p[1], p[2]].map(|c| {
                        ((u16::from(c.min(p[3])) * 255 + a / 2) / a) as u8
                    }));
                    break;
                }
            }
        }
        if (samples.len() - before) * 4 < span.len() * 3 {
            return None;
        }
    }

    // Медиана не смещается от деталей рисунка, доходящих до кромки.
    let mid = samples.len() / 2;
    let mut median = [0; 3];
    for (c, channel) in median.iter_mut().enumerate() {
        let (_, p, _) = samples.select_nth_unstable_by_key(mid, |p| p[c]);
        *channel = p[c];
    }
    let mut sum = [0u64; 3];
    let mut count = 0u64;
    for p in &samples {
        if (0..3).all(|c| p[c].abs_diff(median[c]) <= 24) {
            for c in 0..3 {
                sum[c] += u64::from(p[c]);
            }
            count += 1;
        }
    }
    if count * 100 < samples.len() as u64 * 85 {
        return None;
    }
    Some(sum.map(|c| ((c + count / 2) / count) as u8))
}

fn classify_icon(ic: &Icon) -> IconShape {
    let Some(bounds @ (l, t, r, b)) = alpha_box(ic, CONTOUR_ALPHA) else {
        return IconShape::Tile;
    };
    let opaque = (t..b)
        .map(|y| (l..r).filter(|&x| icon_pixel(ic, x, y)[3] >= OPAQUE_ALPHA).count())
        .sum::<usize>();
    let area = (r - l) as usize * (b - t) as usize;
    if bounds == (0, 0, ic.w, ic.h) && opaque == area {
        return IconShape::Square;
    }
    if opaque * 100 >= area * 85 && already_rounded_square(ic, bounds) {
        return IconShape::Rounded;
    }
    if (r - l).min(b - t) >= 8 && opaque * 100 >= area * 82 {
        if let Some(color) = uniform_edge_color(ic, bounds) {
            return IconShape::ExtendEdges { bounds, color };
        }
    }
    IconShape::Tile
}

fn crop_icon(ic: &Icon, (l, t, r, b): IconBounds) -> Icon {
    let mut pixels = Vec::with_capacity(((r - l) * (b - t) * 4) as usize);
    for y in t..b {
        let start = ((y * ic.w + l) * 4) as usize;
        pixels.extend_from_slice(&ic.pixels[start..start + ((r - l) * 4) as usize]);
    }
    Icon { w: r - l, h: b - t, pixels }
}

fn crop_content(ic: &Icon) -> Option<Icon> {
    let bounds = content_box(ic)?;
    (bounds != (0, 0, ic.w, ic.h)).then(|| crop_icon(ic, bounds))
}

fn fit_content(ic: Icon, size: u32) -> Option<Icon> {
    fit(crop_content(&ic).unwrap_or(ic), size)
}

/// Рисуем непрозрачный фон и накладываем по центру изображение в premultiplied BGRA.
fn draw_centered(ic: &mut Icon, art: &Icon, background: impl Fn(u32) -> [u8; 3]) {
    for (y, row) in ic.pixels.chunks_exact_mut(ic.w as usize * 4).enumerate() {
        let [b, g, r] = background(y as u32);
        for p in row.chunks_exact_mut(4) {
            p.copy_from_slice(&[b, g, r, 255]);
        }
    }
    let x = (ic.w - art.w) / 2;
    let y = (ic.h - art.h) / 2;
    let stride = art.w as usize * 4;
    for (dy, src) in art.pixels.chunks_exact(stride).enumerate() {
        let start = ((y as usize + dy) * ic.w as usize + x as usize) * 4;
        for (dst, p) in ic.pixels[start..start + stride].chunks_exact_mut(4).zip(src.chunks_exact(4)) {
            let inverse = u16::from(255 - p[3]);
            for c in 0..3 {
                dst[c] = p[c].saturating_add(((u16::from(dst[c]) * inverse + 127) / 255) as u8);
            }
        }
    }
}

fn tile_gradient(art: &Icon) -> (f32, f32) {
    let mut color = [0u64; 3];
    let mut alpha = 0u64;
    for p in art.pixels.chunks_exact(4) {
        alpha += u64::from(p[3]);
        for c in 0..3 {
            color[c] += u64::from(p[c]);
        }
    }
    let luma = color[0] as f32 * 0.0722 + color[1] as f32 * 0.7152 + color[2] as f32 * 0.2126;
    if luma < alpha as f32 * 0.48 { (246.0, 224.0) } else { (62.0, 42.0) }
}

/// Сглаженный край суперэллипса. Маска одинаково умножает альфу и цветовые каналы.
fn mask_squircle(ic: &mut Icon) {
    let half = ic.w as f32 / 2.0;
    for (y, row) in ic.pixels.chunks_exact_mut(ic.w as usize * 4).enumerate() {
        let ay = ((y as f32 + 0.5 - half) / half).abs();
        let y4 = ay.powi(4);
        for (x, p) in row.chunks_exact_mut(4).enumerate() {
            let ax = ((x as f32 + 0.5 - half) / half).abs();
            let x4 = ax.powi(4);
            let slope = 5.0 * x4.hypot(y4);
            let distance = (1.0 - (ax * x4 + ay * y4)) * half / slope.max(0.001);
            let coverage = ((0.5 + distance).clamp(0.0, 1.0) * 255.0).round() as u16;
            if coverage < 255 {
                for c in p {
                    *c = ((u16::from(*c) * coverage + 127) / 255) as u8;
                }
            }
        }
    }
}

fn fit_dock(ic: Icon, size: u32) -> Option<Icon> {
    // Для классификации нужны исходные поля.
    fit(ic, size).map(dock_shape)
}

fn dock_shape(mut ic: Icon) -> Icon {
    let side = ic.w;
    if side != ic.h || side < 16 {
        return ic;
    }
    match classify_icon(&ic) {
        IconShape::Rounded => return crop_content(&ic).and_then(|cut| fit(cut, side)).unwrap_or(ic),
        IconShape::Square => {}
        IconShape::ExtendEdges { bounds, color } => {
            let art = crop_icon(&ic, bounds);
            draw_centered(&mut ic, &art, |_| color);
        }
        IconShape::Tile => {
            let Some(bounds) = content_box(&ic) else { return ic };
            let art = crop_icon(&ic, bounds);
            let (top, bottom) = tile_gradient(&art);
            // Поле в 12% с каждой стороны плитки.
            let inner = (side as f32 * 0.76).round() as u32;
            let Some(art) = fit(art, inner) else { return ic };
            draw_centered(&mut ic, &art, |y| {
                let t = y as f32 / (side - 1) as f32;
                [(top + (bottom - top) * t).round() as u8; 3]
            });
        }
    }
    mask_squircle(&mut ic);
    ic
}

// ---------------------------------------------------------------- «Квадратные значки» (как в macOS Tahoe)

/// Настройка «Квадратные значки»: круглый значок (Discord, Telegram, Happ) или значок с прозрачными
/// краями вписываем в скруглённый квадрат (суперэллипс) с подложкой. Квадраты на всю площадь
/// и готовые скруглённые квадраты не трогаем. Форму определяем по альфе: углы, контур, кольцо внутри.
/// Считается один раз при загрузке значка, результат хранит кеш вызывающего (кеш значков дока).
/// Rounded-square mask for Windows shortcut .ico files, including already square art.
pub fn system_squircle(ic: Icon) -> Icon {
    let mut out = squarify(ic);
    if out.w == out.h && out.w >= 16 && out.pixels.len() == (out.w * out.h * 4) as usize { mask_squircle(&mut out); }
    out
}

pub fn squarify(ic: Icon) -> Icon {
    if ic.w == 0 || ic.h == 0 || ic.pixels.len() < (ic.w * ic.h * 4) as usize {
        return ic;
    }
    // неквадратную картинку сначала вписываем в квадрат с прозрачными полями
    let ic = if ic.w == ic.h {
        ic
    } else {
        match fit(ic.clone(), ic.w.max(ic.h)) {
            Some(s) => s,
            None => return ic,
        }
    };
    let side = ic.w;
    if side < 16 {
        return ic;
    }
    let shape = classify_icon(&ic);
    if matches!(shape, IconShape::Square | IconShape::Rounded) || fills_square(&ic) {
        return ic;
    }
    let mut out = Icon { w: side, h: side, pixels: vec![0; (side * side * 4) as usize] };
    // светлая или тёмная нейтральная подложка: нужна тонкая кромка
    let mut rim = None;
    match shape {
        // край почти сплошной и одного цвета: продолжаем его до краёв квадрата
        IconShape::ExtendEdges { bounds, color } => {
            let art = crop_icon(&ic, bounds);
            draw_centered(&mut out, &art, |_| color);
        }
        _ => {
            let Some(cut @ (_, t, _, b)) = content_box(&ic) else { return ic };
            let contour = alpha_box(&ic, CONTOUR_ALPHA).unwrap_or(cut);
            let art = crop_icon(&ic, cut);
            let art_side = art.w.max(art.h) as f32;
            if let Some(fill) = round_fill(&ic, contour) {
                // свой круглый фон: заливаем сквиркл его цветом (с вертикальным градиентом),
                // край круга сливается с подложкой и остаётся только рисунок
                let inner = ((side as f32 * 0.96).round() as u32).clamp(1, side);
                let k = inner as f32 / art_side;
                let cy = (t + b) as f32 / 2.0;
                let half = side as f32 / 2.0;
                let Some(art) = fit(art, inner) else { return ic };
                draw_centered(&mut out, &art, |y| fill.at(cy + (y as f32 + 0.5 - half) / k));
            } else {
                // прозрачный рисунок без своего фона: нейтральная плитка, значок на 76% стороны
                let (top, bottom) = tile_gradient(&art);
                let inner = ((side as f32 * 0.76).round() as u32).clamp(1, side);
                let Some(art) = fit(art, inner) else { return ic };
                draw_centered(&mut out, &art, |y| {
                    let t = y as f32 / (side - 1) as f32;
                    [(top + (bottom - top) * t).round() as u8; 3]
                });
                rim = Some(top > 128.0);
            }
        }
    }
    if let Some(light) = rim {
        squircle_rim(&mut out, light);
    }
    mask_squircle(&mut out);
    out
}

/// Квадрат на всю площадь: все четыре угловых участка (1/16 стороны) почти сплошь непрозрачны.
fn fills_square(ic: &Icon) -> bool {
    let n = ic.w.min(ic.h);
    let patch = (n / 16).max(2).min(n);
    [(0, 0), (ic.w - patch, 0), (0, ic.h - patch), (ic.w - patch, ic.h - patch)].iter().all(|&(x0, y0)| {
        let solid = (y0..y0 + patch)
            .map(|y| (x0..x0 + patch).filter(|&x| icon_pixel(ic, x, y)[3] > CONTOUR_ALPHA).count())
            .sum::<usize>();
        solid * 4 >= (patch * patch) as usize * 3
    })
}

/// Цвет подложки по вертикали: base + slope * y (y в пикселях исходной картинки).
struct RoundFill {
    base: [f32; 3],
    slope: [f32; 3],
}

impl RoundFill {
    fn at(&self, y: f32) -> [u8; 3] {
        [0, 1, 2].map(|c| (self.base[c] + self.slope[c] * y).round().clamp(0.0, 255.0) as u8)
    }
}

/// Значок на собственном круглом фоне: кольца на 80% и 88% вписанного эллипса почти целиком
/// непрозрачны и одного цвета (допускаем плавный вертикальный градиент, как у Telegram).
/// Возвращает цвет фона; None, если кольцо прозрачное (звезда, треугольник) или пёстрое (Chrome).
fn round_fill(ic: &Icon, (l, t, r, b): IconBounds) -> Option<RoundFill> {
    let (w, h) = ((r - l) as f32, (b - t) as f32);
    if w.min(h) < 16.0 || (w - h).abs() > w.max(h) * 0.1 {
        return None;
    }
    let (cx, cy) = ((l + r) as f32 / 2.0, (t + b) as f32 / 2.0);
    const STEPS: usize = 96;
    let mut samples: Vec<(f32, [f32; 3])> = Vec::with_capacity(STEPS * 2);
    let mut total = 0usize;
    for ring in [0.80f32, 0.88] {
        for i in 0..STEPS {
            let a = i as f32 * std::f32::consts::TAU / STEPS as f32;
            let x = (cx + a.cos() * ring * w / 2.0).clamp(l as f32, (r - 1) as f32) as u32;
            let y = (cy + a.sin() * ring * h / 2.0).clamp(t as f32, (b - 1) as f32) as u32;
            total += 1;
            let p = icon_pixel(ic, x, y);
            if p[3] >= OPAQUE_ALPHA {
                let alpha = f32::from(p[3]);
                samples.push((y as f32, [p[0], p[1], p[2]].map(|c| f32::from(c.min(p[3])) * 255.0 / alpha)));
            }
        }
    }
    if samples.is_empty() || samples.len() * 100 < total * 90 {
        return None;
    }
    // наименьшие квадраты по y для каждого канала
    let n = samples.len() as f32;
    let my = samples.iter().map(|s| s.0).sum::<f32>() / n;
    let vy = samples.iter().map(|s| (s.0 - my).powi(2)).sum::<f32>().max(1e-3);
    let mut base = [0f32; 3];
    let mut slope = [0f32; 3];
    for c in 0..3 {
        let mc = samples.iter().map(|s| s.1[c]).sum::<f32>() / n;
        let cov = samples.iter().map(|s| (s.0 - my) * (s.1[c] - mc)).sum::<f32>();
        slope[c] = cov / vy;
        base[c] = mc - slope[c] * my;
    }
    let fill = RoundFill { base, slope };
    let close = samples
        .iter()
        .filter(|(y, col)| {
            let want = fill.at(*y);
            (0..3).all(|c| (col[c] - f32::from(want[c])).abs() <= 36.0)
        })
        .count();
    (close * 100 >= samples.len() * 85).then_some(fill)
}

/// Тонкая кромка по краю сквиркла: светлую плитку слегка затемняем, тёмную слегка осветляем,
/// чтобы подложка не сливалась со стеклом дока. Зовётся до mask_squircle, пиксели ещё непрозрачны.
fn squircle_rim(ic: &mut Icon, light: bool) {
    let half = ic.w as f32 / 2.0;
    let width = (ic.w as f32 / 64.0).max(1.0);
    let strength = if light { 0.10 } else { 0.14 };
    for (y, row) in ic.pixels.chunks_exact_mut(ic.w as usize * 4).enumerate() {
        let ay = ((y as f32 + 0.5 - half) / half).abs();
        let y4 = ay.powi(4);
        for (x, p) in row.chunks_exact_mut(4).enumerate() {
            let ax = ((x as f32 + 0.5 - half) / half).abs();
            let x4 = ax.powi(4);
            let slope = 5.0 * x4.hypot(y4);
            let distance = (1.0 - (ax * x4 + ay * y4)) * half / slope.max(0.001);
            if !(0.0..width).contains(&distance) {
                continue;
            }
            let k = strength * (1.0 - distance / width);
            // после draw_centered альфа везде 255, осветляем к белому
            for c in &mut p[..3] {
                let v = f32::from(*c);
                let nv = if light { v * (1.0 - k) } else { v + (255.0 - v) * k };
                *c = nv.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// Значок занимает малую часть картинки (оболочка кладёт 32/48 px в прозрачный квадрат 256):
/// вырезаем квадрат вокруг содержимого с небольшим полем, иначе возвращаем как есть.
fn unbox(ic: Icon) -> Icon {
    let side = ic.w.min(ic.h);
    if side < 64 || ic.pixels.len() < (ic.w * ic.h * 4) as usize {
        return ic;
    }
    let Some((l, t, r, b)) = content_box(&ic) else { return ic };
    let (bw, bh) = (r - l, b - t);
    if bw.max(bh) as f32 > side as f32 * 0.62 {
        return ic;
    }
    // квадрат по центру содержимого, поле 6% (как у обычных значков)
    let n = ((bw.max(bh) as f32 * 1.06).ceil() as u32).clamp(1, side);
    let cx = (l + r) as i64 / 2;
    let cy = (t + b) as i64 / 2;
    let x0 = (cx - n as i64 / 2).clamp(0, (ic.w - n) as i64) as u32;
    let y0 = (cy - n as i64 / 2).clamp(0, (ic.h - n) as i64) as u32;
    crop_icon(&ic, (x0, y0, x0 + n, y0 + n))
}

/// Вписать в квадрат size, предварительно вырезав маленький значок из большого прозрачного квадрата.
fn finish(ic: Icon, size: u32) -> Option<Icon> {
    fit(unbox(ic), size)
}

// ---------------------------------------------------------------- родные значки (ресурсы exe/dll)

/// Родной значок по пути: упакованная программа (WindowsApps) = логотип пакета, exe/dll = самый крупный
/// кадр иконки 0, ярлык = его иконка или цель. None: пусть решает оболочка.
fn native_icon(path: &str, size: u32) -> Option<Icon> {
    let p = path.trim().trim_matches('"');
    let lower = p.to_lowercase();
    if lower.contains("\\windowsapps\\") && lower.ends_with(".exe") {
        if let Some(ic) = package_logo_for_exe(p, size) {
            return Some(ic);
        }
    }
    match ext_of(p).as_str() {
        "exe" | "dll" => res_icon(p, 0),
        "lnk" => {
            let (target, icon) = link_info(p)?;
            if let Some((f, i)) = icon {
                if is_res_file(&f) {
                    if let Some(ic) = res_icon(&f, i) {
                        return Some(ic);
                    }
                } else if matches!(ext_of(&f).as_str(), "ico" | "png") {
                    if let Some(ic) = read_icon_file(&f, size) {
                        return Some(ic);
                    }
                }
            }
            let t = target.to_lowercase();
            if !t.is_empty() && !t.ends_with(".lnk") {
                return native_icon(&target, size);
            }
            None
        }
        _ => None,
    }
}

/// Имя ресурса: число (MAKEINTRESOURCE) или строка.
#[derive(Clone, Debug, PartialEq)]
enum ResName {
    Id(u16),
    Name(Vec<u16>),
}

struct NameEnum {
    names: Vec<ResName>,
    limit: usize,
}

unsafe extern "system" fn enum_names(_m: windows::Win32::Foundation::HMODULE, _t: PCWSTR, name: PCWSTR, l: isize) -> windows::core::BOOL {
    let ctx = &mut *(l as *mut NameEnum);
    let v = name.0 as usize;
    if v < 0x10000 {
        ctx.names.push(ResName::Id(v as u16));
    } else {
        let mut n = 0usize;
        while *name.0.add(n) != 0 {
            n += 1;
        }
        let mut s = std::slice::from_raw_parts(name.0, n).to_vec();
        s.push(0);
        ctx.names.push(ResName::Name(s));
    }
    windows::core::BOOL((ctx.names.len() < ctx.limit) as i32)
}

/// Кадр из каталога группы иконок: (сторона, бит на пиксель, id ресурса RT_ICON).
#[derive(Clone, Copy, Debug, PartialEq)]
struct GroupEntry {
    w: u32,
    h: u32,
    bits: u16,
    id: u16,
}

/// Разбор GRPICONDIR (6 байт заголовка, записи по 14 байт). Ширина 0 = 256.
fn parse_group(data: &[u8]) -> Vec<GroupEntry> {
    if data.len() < 6 {
        return Vec::new();
    }
    let rd16 = |o: usize| u16::from_le_bytes([data[o], data[o + 1]]);
    if rd16(2) != 1 {
        return Vec::new();
    }
    let n = rd16(4) as usize;
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let o = 6 + i * 14;
        if o + 14 > data.len() {
            break;
        }
        let w = if data[o] == 0 { 256 } else { data[o] as u32 };
        let h = if data[o + 1] == 0 { 256 } else { data[o + 1] as u32 };
        out.push(GroupEntry { w, h, bits: rd16(o + 6), id: rd16(o + 12) });
    }
    out
}

/// Какой кадр группы взять под размер want: самый маленький из тех, что не меньше want (при равных
/// больше бит), иначе самый большой.
fn pick_entry(entries: &[GroupEntry], want: u32) -> Option<usize> {
    let sizes: Vec<(u32, u32, bool)> = entries.iter().map(|e| (e.w, e.h, e.bits >= 32)).collect();
    let i = pick_frame(&sizes, want)?;
    // среди кадров той же стороны берём с наибольшей глубиной цвета
    let side = entries[i].w.min(entries[i].h);
    entries.iter().enumerate().filter(|(_, e)| e.w.min(e.h) == side).max_by_key(|(_, e)| e.bits).map(|(j, _)| j)
}

/// Байты ресурса (живут, пока загружен модуль).
unsafe fn res_bytes<'a>(m: windows::Win32::Foundation::HMODULE, name: PCWSTR, kind: PCWSTR) -> Option<&'a [u8]> {
    use windows::Win32::System::LibraryLoader::{FindResourceW, LoadResource, LockResource, SizeofResource};
    let r = FindResourceW(Some(m), name, kind);
    if r.is_invalid() {
        return None;
    }
    let n = SizeofResource(Some(m), r) as usize;
    let g = LoadResource(Some(m), r).ok()?;
    let p = LockResource(g) as *const u8;
    if p.is_null() || n == 0 {
        return None;
    }
    Some(std::slice::from_raw_parts(p, n))
}

/// Картинка PNG из памяти через WIC (32bpp PBGRA).
fn decode_png_bytes(data: &[u8]) -> Option<Icon> {
    let f = wic()?;
    // SAFETY: data живёт до конца функции, пиксели копируются
    unsafe {
        let stream = f.CreateStream().ok()?;
        stream.InitializeFromMemory(data).ok()?;
        let dec = f.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnDemand).ok()?;
        let fr = dec.GetFrame(0).ok()?;
        let (mut w, mut h) = (0u32, 0u32);
        fr.GetSize(&mut w, &mut h).ok()?;
        if w == 0 || h == 0 || w > 1024 || h > 1024 {
            return None;
        }
        let conv = f.CreateFormatConverter().ok()?;
        conv.Initialize(&fr, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom).ok()?;
        let src: IWICBitmapSource = conv.cast().ok()?;
        let px = copy_source(&src, w, h)?;
        Some(Icon { w, h, pixels: px })
    }
}

/// Кадр RT_ICON в пиксели: PNG через WIC, классический DIB через CreateIconFromResourceEx.
unsafe fn icon_frame(m: windows::Win32::Foundation::HMODULE, e: &GroupEntry) -> Option<Icon> {
    use windows::Win32::UI::WindowsAndMessaging::{CreateIconFromResourceEx, LR_DEFAULTCOLOR, RT_ICON};
    let data = res_bytes(m, PCWSTR(e.id as usize as *const u16), RT_ICON)?;
    if data.starts_with(&[0x89, b'P', b'N', b'G']) {
        return decode_png_bytes(data);
    }
    let hicon = CreateIconFromResourceEx(data, true, 0x0003_0000, e.w as i32, e.h as i32, LR_DEFAULTCOLOR).ok()?;
    let ic = hicon_to_icon(hicon);
    let _ = DestroyIcon(hicon);
    ic
}

/// Самый крупный подходящий кадр иконки index из ресурсов файла (index < 0: id ресурса -index), без масштаба.
fn res_icon_raw(file: &str, index: i32) -> Option<Icon> {
    use windows::Win32::Foundation::FreeLibrary;
    use windows::Win32::System::LibraryLoader::{EnumResourceNamesW, LoadLibraryExW, LOAD_LIBRARY_AS_DATAFILE, LOAD_LIBRARY_AS_IMAGE_RESOURCE};
    use windows::Win32::UI::WindowsAndMessaging::RT_GROUP_ICON;
    let w = wide(file);
    // SAFETY: модуль загружен только как данные и выгружается в конце; указатели на ресурсы не выходят наружу
    unsafe {
        let m = LoadLibraryExW(PCWSTR(w.as_ptr()), None, LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE).ok()?;
        let res = (|| {
            let name = if index < 0 {
                ResName::Id((-index).clamp(1, 0xFFFF) as u16)
            } else {
                let mut ctx = NameEnum { names: Vec::new(), limit: index as usize + 1 };
                let _ = EnumResourceNamesW(Some(m), RT_GROUP_ICON, Some(enum_names), &mut ctx as *mut NameEnum as isize);
                ctx.names.get(index as usize)?.clone()
            };
            let pname = match &name {
                ResName::Id(id) => PCWSTR(*id as usize as *const u16),
                ResName::Name(s) => PCWSTR(s.as_ptr()),
            };
            let entries = parse_group(res_bytes(m, pname, RT_GROUP_ICON)?);
            // от крупного к мелкому: битый кадр не мешает взять следующий
            let mut order: Vec<usize> = (0..entries.len()).collect();
            if let Some(best) = pick_entry(&entries, 1024) {
                order.retain(|&i| i != best);
                order.sort_by_key(|&i| std::cmp::Reverse((entries[i].w.min(entries[i].h), entries[i].bits)));
                order.insert(0, best);
            }
            order.iter().find_map(|&i| icon_frame(m, &entries[i]))
        })();
        let _ = FreeLibrary(m);
        res
    }
}

/// Иконка index из ресурсов exe/dll: самый крупный родной кадр. У системных exe Windows 10/11
/// ресурсы лежат отдельно (C:\Windows\SystemResources\имя.mun): ищем и там.
fn res_icon(file: &str, index: i32) -> Option<Icon> {
    if !std::path::Path::new(file).exists() {
        return None;
    }
    res_icon_raw(file, index).or_else(|| {
        let name = file_name_of(file);
        let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
        let parent = std::path::Path::new(file).parent()?.to_str()?;
        if !parent.eq_ignore_ascii_case(&windir)
            && !["System32", "SysWOW64"].iter().any(|dir| parent.eq_ignore_ascii_case(&format!("{windir}\\{dir}")))
        {
            return None;
        }
        let mun = format!("{windir}\\SystemResources\\{name}.mun");
        std::path::Path::new(&mun).exists().then(|| res_icon_raw(&mun, index)).flatten()
    })
}

// ---------------------------------------------------------------- логотипы пакетов MSIX

/// Квалификаторы имени ресурса пакета: «Square44x44Logo.targetsize-256_altform-unplated.png».
/// Возвращает (категория, сторона в px): чем больше категория, тем лучше для дока; None: не подходит
/// (высокая контрастность, светлая тема, чужое имя).
fn asset_rank(file: &str, stem: &str, base_px: u32) -> Option<(u32, u32)> {
    let f = file.to_lowercase();
    let stem = stem.to_lowercase();
    let rest = f.strip_prefix(&stem)?;
    let quals = rest.strip_suffix(".png")?;
    let quals = match quals.strip_prefix('.') {
        Some(q) => q,
        None if quals.is_empty() => "",
        None => return None,
    };
    let (mut target, mut scale, mut unplated) = (None, None, false);
    for q in quals.split('_').filter(|q| !q.is_empty()) {
        if let Some(v) = q.strip_prefix("targetsize-") {
            target = v.parse::<u32>().ok();
        } else if let Some(v) = q.strip_prefix("scale-") {
            scale = v.parse::<u32>().ok();
        } else if q == "altform-unplated" {
            unplated = true;
        } else if q.starts_with("contrast-") || q == "altform-lightunplated" || q == "theme-light" || q.starts_with("altform-") {
            return None;
        }
    }
    Some(match (target, scale) {
        (Some(t), _) => (if unplated { 3 } else { 2 }, t),
        (None, Some(s)) => (1, base_px * s / 100),
        (None, None) => (0, base_px),
    })
}

/// Сторона логотипа по имени: Square44x44Logo = 44, Square150x150Logo = 150.
fn base_px_of(stem: &str) -> u32 {
    let l = stem.to_lowercase();
    l.strip_prefix("square").and_then(|r| r.split('x').next()).and_then(|n| n.parse().ok()).unwrap_or(44)
}

/// Лучший файл логотипа среди имён в папке: высшая категория, в ней самый маленький не меньше want,
/// иначе самый большой. Возвращает (имя, сторона).
fn pick_asset(files: &[String], stem: &str, want: u32) -> Option<(String, u32)> {
    let base = base_px_of(stem);
    let ranked: Vec<(&String, u32, u32)> = files.iter().filter_map(|f| asset_rank(f, stem, base).map(|(c, s)| (f, c, s))).collect();
    let best_cat = ranked.iter().map(|r| r.1).max()?;
    let cands: Vec<&(&String, u32, u32)> = ranked.iter().filter(|r| r.1 == best_cat).collect();
    let pick = cands.iter().filter(|r| r.2 >= want).min_by_key(|r| r.2).or_else(|| cands.iter().max_by_key(|r| r.2))?;
    Some((pick.0.clone(), pick.2))
}

/// Значение атрибута name="..." в куске XML (первое вхождение, перед именем пробел).
fn xml_attr(text: &str, name: &str) -> Option<String> {
    let mut from = 0;
    while let Some(i) = text[from..].find(name) {
        let at = from + i;
        let before = text[..at].chars().last().map(|c| c.is_whitespace()).unwrap_or(false);
        let after = &text[at + name.len()..];
        if before {
            if let Some(v) = after.trim_start().strip_prefix('=') {
                let v = v.trim_start();
                if let Some(q) = v.chars().next().filter(|c| *c == '"' || *c == '\'') {
                    if let Some(end) = v[1..].find(q) {
                        return Some(v[1..1 + end].to_string());
                    }
                }
            }
        }
        from = at + name.len();
    }
    None
}

/// Логотипы приложения из AppxManifest.xml: (Square44x44Logo, Square150x150Logo) относительно корня пакета.
/// Приложение ищем по Id (из AUMID) или по Executable; иначе первое.
fn manifest_logos(manifest: &str, app_id: Option<&str>, exe_rel: Option<&str>) -> Option<(Option<String>, Option<String>)> {
    let mut blocks: Vec<&str> = Vec::new();
    let mut rest = manifest;
    while let Some(i) = rest.find("<Application ") {
        let b = &rest[i..];
        let end = b[1..].find("<Application ").map(|e| e + 1).unwrap_or(b.len());
        let end = b[..end].find("</Application>").map(|e| e + 14).unwrap_or(end);
        blocks.push(&b[..end]);
        rest = &b[end..];
    }
    let tag = |b: &str| -> String { b[..b.find('>').unwrap_or(b.len())].to_string() };
    let norm = |s: &str| s.replace('/', "\\").to_lowercase();
    let chosen = blocks
        .iter()
        .find(|b| app_id.map(|id| xml_attr(&tag(b), "Id").map(|v| v.eq_ignore_ascii_case(id)).unwrap_or(false)).unwrap_or(false))
        .or_else(|| blocks.iter().find(|b| exe_rel.map(|e| xml_attr(&tag(b), "Executable").map(|v| norm(&v) == norm(e)).unwrap_or(false)).unwrap_or(false)))
        .or_else(|| blocks.first())?;
    Some((xml_attr(chosen, "Square44x44Logo"), xml_attr(chosen, "Square150x150Logo")))
}

/// Лучший логотип пакета: Square44x44Logo (targetsize, без подложки), если он мелкий, ещё Square150x150Logo.
fn package_logo(root: &std::path::Path, app_id: Option<&str>, exe_rel: Option<&str>, size: u32) -> Option<Icon> {
    let text = std::fs::read(root.join("AppxManifest.xml")).ok()?;
    let text = String::from_utf8_lossy(&text);
    let (small, big) = manifest_logos(&text, app_id, exe_rel)?;
    let want = size.clamp(16, 256);
    let find = |rel: &str| -> Option<(std::path::PathBuf, u32)> {
        let rel = rel.replace('/', "\\");
        let full = root.join(&rel);
        let dir = full.parent()?.to_path_buf();
        let stem = full.file_stem()?.to_string_lossy().into_owned();
        let files: Vec<String> = std::fs::read_dir(&dir).ok()?.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        let (name, side) = pick_asset(&files, &stem, want)?;
        Some((dir.join(name), side))
    };
    let mut best = small.as_deref().and_then(find);
    if best.as_ref().map(|b| b.1 < want * 3 / 5).unwrap_or(true) {
        if let Some(b) = big.as_deref().and_then(find) {
            if best.as_ref().map(|s| b.1 > s.1).unwrap_or(true) {
                best = Some(b);
            }
        }
    }
    let (path, _) = best?;
    decode_file(&path.to_string_lossy(), 0)
}

/// Exe внутри WindowsApps: корень пакета и путь exe относительно него.
fn package_root_of_exe(exe: &str) -> Option<(std::path::PathBuf, String)> {
    let lower = exe.to_lowercase();
    let key = "\\windowsapps\\";
    let i = lower.find(key)? + key.len();
    let rest = &exe[i..];
    let j = rest.find('\\')?;
    Some((std::path::PathBuf::from(&exe[..i + j]), rest[j + 1..].to_string()))
}

fn package_logo_for_exe(exe: &str, size: u32) -> Option<Icon> {
    let (root, rel) = package_root_of_exe(exe)?;
    package_logo(&root, None, Some(&rel), size)
}

/// Корень установленного пакета по семейству (Имя_Издатель): реестр AppModel\Repository\Packages
/// (только чтение), из имеющихся версий самая новая, папка которой есть на диске.
fn package_root_of_family(family: &str) -> Option<std::path::PathBuf> {
    use windows::Win32::System::Registry::{RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_READ, RRF_RT_REG_SZ};
    let (name, publisher) = family.rsplit_once('_')?;
    let (pre, suf) = (format!("{}_", name.to_lowercase()), format!("_{}", publisher.to_lowercase()));
    let sub = wide("Software\\Classes\\Local Settings\\Software\\Microsoft\\Windows\\CurrentVersion\\AppModel\\Repository\\Packages");
    // SAFETY: чтение реестра с буферами фиксированного размера, ключ закрывается
    unsafe {
        let mut hk = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(sub.as_ptr()), None, KEY_READ, &mut hk).is_err() {
            return None;
        }
        let mut best: Option<(Vec<u32>, std::path::PathBuf)> = None;
        let mut i = 0u32;
        loop {
            let mut buf = [0u16; 512];
            let mut n = buf.len() as u32;
            if RegEnumKeyExW(hk, i, Some(windows::core::PWSTR(buf.as_mut_ptr())), &mut n, None, None, None, None).is_err() {
                break;
            }
            i += 1;
            let full = String::from_utf16_lossy(&buf[..n as usize]);
            let l = full.to_lowercase();
            let parts: Vec<&str> = l.split('_').collect();
            // Имя_Версия_Архитектура_Ресурс_Издатель; пакеты ресурсов (часть «Ресурс» не пустая) не нужны
            if !(l.starts_with(&pre) && l.ends_with(&suf)) || parts.len() != 5 || !parts[3].is_empty() {
                continue;
            }
            let ver: Vec<u32> = parts[1].split('.').map(|v| v.parse().unwrap_or(0)).collect();
            let key = wide(&full);
            let val = wide("PackageRootFolder");
            let mut data = [0u16; 1024];
            let mut cb = (data.len() * 2) as u32;
            if RegGetValueW(hk, PCWSTR(key.as_ptr()), PCWSTR(val.as_ptr()), RRF_RT_REG_SZ, None, Some(data.as_mut_ptr() as *mut c_void), Some(&mut cb)).is_err() {
                continue;
            }
            let len = data.iter().position(|&c| c == 0).unwrap_or(data.len());
            let root = std::path::PathBuf::from(String::from_utf16_lossy(&data[..len]));
            if root.join("AppxManifest.xml").exists() && best.as_ref().map(|b| ver > b.0).unwrap_or(true) {
                best = Some((ver, root));
            }
        }
        let _ = RegCloseKey(hk);
        best.map(|b| b.1)
    }
}

/// Логотип упакованного приложения по AUMID «Семейство!Приложение».
fn package_logo_for_aumid(aumid: &str, size: u32) -> Option<Icon> {
    let (family, app) = aumid.trim().split_once('!')?;
    let root = package_root_of_family(family)?;
    package_logo(&root, Some(app), None, size)
}

/// Картинка из памяти (PNG/ICO/BMP, например логотип из уведомления) в плитке дока и исходная сторона в px.
pub fn from_bytes(data: &[u8], size: u32) -> Option<(Icon, u32)> {
    if size == 0 || data.is_empty() {
        return None;
    }
    let ic = decode_png_bytes(data)?;
    let side = ic.w.min(ic.h);
    Some((fit_dock(ic, size)?, side))
}

/// IconUri из Software\Classes\AppUserModelId\<AUMID> (сначала HKCU, потом HKLM): так Windows сама
/// находит значок уведомлений непакетных программ (Firefox, Gemini, системные Windows.SystemToast.*).
fn registered_icon_uri(aumid: &str) -> Option<String> {
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
    if aumid.is_empty() || aumid.contains(['\\', '/']) {
        return None;
    }
    let sub = wide(&format!("Software\\Classes\\AppUserModelId\\{aumid}"));
    let val = wide("IconUri");
    for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
        let mut data = [0u16; 1024];
        let mut cb = (data.len() * 2) as u32;
        // SAFETY: буфер фиксированного размера, строки с нулём на конце
        let ok = unsafe { RegGetValueW(root, PCWSTR(sub.as_ptr()), PCWSTR(val.as_ptr()), RRF_RT_REG_SZ, None, Some(data.as_mut_ptr() as *mut c_void), Some(&mut cb)) }.is_ok();
        if ok {
            let len = data.iter().position(|&c| c == 0).unwrap_or(data.len());
            let s = String::from_utf16_lossy(&data[..len]).trim().to_string();
            if !s.is_empty() {
                return Some(s);
            }
        }
    }
    None
}

/// Значок по зарегистрированному IconUri AUMID: картинка на диске или «файл,номер» из ресурсов.
/// ms-resource:// и прочие URI пакетов не читаем (для пакетов есть for_aumid).
pub fn for_registered_aumid(aumid: &str, size: u32) -> Option<Icon> {
    if size == 0 {
        return None;
    }
    let uri = expand_env(&registered_icon_uri(aumid)?);
    let uri = uri.strip_prefix("file:///").map(|s| s.replace('/', "\\")).unwrap_or(uri);
    if uri.starts_with('@') || uri.contains("://") {
        return None;
    }
    let exists = |f: &str| std::path::Path::new(f.trim().trim_matches('"')).is_file();
    let ic = match parse_spec(&uri)? {
        IconSpec::Res(f, i) if exists(&f) && i != 0 => from_resource(&f, i, size),
        IconSpec::Res(f, _) if exists(&f) => for_path(&f, size),
        IconSpec::File(f) if exists(&f) && is_res_file(&f) => for_path(&f, size),
        IconSpec::File(f) if exists(&f) => read_icon_file(&f, size).and_then(|ic| fit_dock(ic, size)),
        _ => None,
    }?;
    Some(sourced(ic, aumid, "IconUri из AppUserModelId"))
}

/// Общий значок «приложение» из оболочки (SIID_APPLICATION), когда своего не нашлось.
pub fn generic_app(size: u32) -> Option<Icon> {
    use windows::Win32::UI::Shell::{SHGetStockIconInfo, SHGSI_ICONLOCATION, SHSTOCKICONINFO, SIID_APPLICATION};
    let mut info = SHSTOCKICONINFO { cbSize: std::mem::size_of::<SHSTOCKICONINFO>() as u32, ..Default::default() };
    // SAFETY: структура с верным cbSize, дескрипторов не получаем (только путь и номер)
    unsafe { SHGetStockIconInfo(SIID_APPLICATION, SHGSI_ICONLOCATION, &mut info) }.ok()?;
    let len = info.szPath.iter().position(|&c| c == 0).unwrap_or(info.szPath.len());
    let path = String::from_utf16_lossy(&info.szPath[..len]);
    if path.is_empty() {
        return None;
    }
    from_resource(&expand_env(&path), info.iIcon, size)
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
        IconSpec::File(f) => from_file_plain(&f, size),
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
    // родной кадр из ресурсов: самый крупный, уменьшаем сами (без растяжения средствами GDI)
    if let Some(ic) = res_icon(file, index).and_then(|ic| fit_content(ic, size)) {
        return Some(ic);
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
        fit_content(ic?, size)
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

    fn synthetic_icon(side: u32, mut pixel: impl FnMut(u32, u32) -> [u8; 4]) -> Icon {
        let mut pixels = Vec::with_capacity((side * side * 4) as usize);
        for y in 0..side {
            for x in 0..side {
                pixels.extend_from_slice(&pixel(x, y));
            }
        }
        Icon { w: side, h: side, pixels }
    }

    #[test]
    fn dock_preserves_rounded_squares() {
        init();
        let square = synthetic_icon(96, |x, y| {
            let dx = x.abs_diff(47).saturating_sub(26);
            let dy = y.abs_diff(47).saturating_sub(26);
            if dx * dx + dy * dy <= 18 * 18 { [40, 80, 160, 255] } else { [0; 4] }
        });
        assert_eq!(classify_icon(&square), IconShape::Rounded);
        let normalized = dock_shape(square);
        assert_eq!(content_box(&normalized), Some((0, 0, 96, 96)));
        assert_eq!(icon_pixel(&normalized, 0, 0), &[0; 4]);

        let mut squircle = synthetic_icon(96, |_, _| [124, 64, 220, 255]);
        mask_squircle(&mut squircle);
        assert_eq!(classify_icon(&squircle), IconShape::Rounded);
        assert_eq!(dock_shape(squircle.clone()).pixels, squircle.pixels);
    }

    #[test]
    fn dock_masks_opaque_square_in_place() {
        let square = synthetic_icon(96, |x, y| [x as u8, y as u8, 200, 255]);
        assert_eq!(classify_icon(&square), IconShape::Square);
        let out = dock_shape(square.clone());
        assert_eq!(icon_pixel(&out, 0, 0), &[0; 4]);
        assert_eq!(icon_pixel(&out, 48, 48), icon_pixel(&square, 48, 48));
        assert_eq!(icon_pixel(&out, 48, 0), icon_pixel(&square, 48, 0));
        assert!(out.pixels.chunks_exact(4).any(|p| (1..255).contains(&p[3])));
        assert!(premul_ok(&out));
    }

    #[test]
    fn dock_extends_uniform_edges_around_centered_art() {
        let icon = synthetic_icon(96, |x, y| {
            if !(9..77).contains(&x) || !(12..70).contains(&y)
                || ((20..32).contains(&x) && y < 15) || ((49..54).contains(&y) && x > 73)
            {
                [0; 4]
            } else if (34..52).contains(&x) && (32..50).contains(&y) {
                [50, 90, 230, 255]
            } else {
                [4, 5, 6, 255]
            }
        });
        assert_eq!(classify_icon(&icon), IconShape::ExtendEdges {
            bounds: (9, 12, 77, 70),
            color: [4, 5, 6],
        });
        let out = dock_shape(icon);
        assert_eq!(icon_pixel(&out, 48, 48), &[50, 90, 230, 255]);
        assert_eq!(icon_pixel(&out, 48, 6), &[4, 5, 6, 255]);
        assert_eq!(icon_pixel(&out, 27, 19), &[4, 5, 6, 255]);
        assert_eq!(icon_pixel(&out, 0, 0), &[0; 4]);
        assert!(premul_ok(&out));
    }

    #[test]
    fn dock_tiles_freeform_icons() {
        assert_eq!(classify_icon(&disc(96, (80, 80, 80))), IconShape::Tile);
        let multicolor = synthetic_icon(96, |x, y| {
            if (12..84).contains(&x) && (12..84).contains(&y) {
                if x < 48 { [30, 25, 25, 255] } else { [230, 220, 240, 255] }
            } else {
                [0; 4]
            }
        });
        assert_eq!(classify_icon(&multicolor), IconShape::Tile);

        for (value, dark_tile) in [(235, true), (44, false)] {
            let cross = synthetic_icon(100, |x, y| {
                if ((8..84).contains(&x) && (45..61).contains(&y))
                    || ((38..54).contains(&x) && (15..91).contains(&y))
                {
                    [value, value, value, 255]
                } else {
                    [0; 4]
                }
            });
            assert_eq!(classify_icon(&cross), IconShape::Tile);
            let out = dock_shape(cross);
            assert_eq!(icon_pixel(&out, 12, 50), &[value, value, value, 255]);
            assert_eq!(icon_pixel(&out, 0, 0), &[0; 4]);
            let top = icon_pixel(&out, 20, 22);
            let bottom = icon_pixel(&out, 20, 77);
            assert_eq!(top[3], 255);
            assert_eq!(bottom[3], 255);
            assert!(top[0] > bottom[0]);
            assert_eq!(top[0] < 128, dark_tile);
            assert!(premul_ok(&out));
        }
        let empty = synthetic_icon(96, |_, _| [0; 4]);
        assert_eq!(dock_shape(empty.clone()).pixels, empty.pixels);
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
        let plain = from_file_plain(&png.to_string_lossy(), 64).expect("исходный png");
        assert_eq!(ic.pixels, plain.pixels);
        assert_eq!(content_box(&ic), Some((0, 0, 64, 64)));
        assert_eq!(icon_pixel(&ic, 8, 4)[3], 0);
        let automatic = from_file(&png.to_string_lossy(), 64).expect("автоматическое оформление");
        assert_eq!(icon_pixel(&automatic, 8, 4)[3], 255);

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

    #[test]
    fn group_dir_and_pick() {
        // GRPICONDIR: 3 кадра 16/32 бит, 48/32, 256 (0)/32
        let mut d = vec![0u8, 0, 1, 0, 3, 0];
        for (w, bits, id) in [(16u8, 32u16, 1u16), (48, 32, 2), (0, 32, 3)] {
            d.extend_from_slice(&[w, w, 0, 0, 1, 0]);
            d.extend_from_slice(&bits.to_le_bytes());
            d.extend_from_slice(&1000u32.to_le_bytes());
            d.extend_from_slice(&id.to_le_bytes());
        }
        let e = parse_group(&d);
        assert_eq!(e.len(), 3);
        assert_eq!((e[2].w, e[2].h, e[2].id), (256, 256, 3));
        assert_eq!(pick_entry(&e, 128), Some(2), "под 128 берём 256");
        assert_eq!(pick_entry(&e, 40), Some(1));
        assert_eq!(pick_entry(&e, 1024), Some(2), "больше нет: самый крупный");
        // 8-битный и 32-битный кадр одной стороны: берём 32
        let e2 = vec![GroupEntry { w: 48, h: 48, bits: 8, id: 1 }, GroupEntry { w: 48, h: 48, bits: 32, id: 2 }];
        assert_eq!(pick_entry(&e2, 256), Some(1));
        assert!(parse_group(&[0, 0, 2, 0, 1, 0]).is_empty(), "не иконки (курсоры)");
        assert!(parse_group(&[1, 2]).is_empty());
    }

    #[test]
    fn package_asset_pick() {
        let files: Vec<String> = [
            "Square44x44Logo.png",
            "Square44x44Logo.scale-200.png",
            "Square44x44Logo.scale-400.png",
            "Square44x44Logo.targetsize-48.png",
            "Square44x44Logo.targetsize-256.png",
            "Square44x44Logo.targetsize-48_altform-unplated.png",
            "Square44x44Logo.targetsize-256_altform-unplated.png",
            "Square44x44Logo.targetsize-256_altform-lightunplated.png",
            "Square44x44Logo.targetsize-256_contrast-black.png",
            "Square150x150Logo.scale-400.png",
            "SmallTile.png",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(pick_asset(&files, "Square44x44Logo", 128), Some(("Square44x44Logo.targetsize-256_altform-unplated.png".into(), 256)));
        assert_eq!(pick_asset(&files, "Square44x44Logo", 40), Some(("Square44x44Logo.targetsize-48_altform-unplated.png".into(), 48)));
        // только scale-*: размер считается от 44
        let only_scale: Vec<String> = files.iter().filter(|f| !f.contains("targetsize")).cloned().collect();
        assert_eq!(pick_asset(&only_scale, "Square44x44Logo", 128), Some(("Square44x44Logo.scale-400.png".into(), 176)));
        assert_eq!(pick_asset(&files, "Square150x150Logo", 128), Some(("Square150x150Logo.scale-400.png".into(), 600)));
        assert_eq!(pick_asset(&files, "Wide310x150Logo", 128), None);
        assert_eq!(base_px_of("Square71x71Logo"), 71);
        assert_eq!(asset_rank("square44x44logo.targetsize-32_altform-unplated.png", "Square44x44Logo", 44), Some((3, 32)));
        assert_eq!(asset_rank("Square44x44LogoX.png", "Square44x44Logo", 44), None);
    }

    #[test]
    fn manifest_parse() {
        let m = r#"<?xml version="1.0"?><Package><Applications>
            <Application Id="Claude" Executable="app\Claude.exe" EntryPoint="Windows.FullTrustApplication">
              <uap:VisualElements DisplayName="Claude" Square150x150Logo="Assets\Square150x150Logo.png" Square44x44Logo="Assets\Square44x44Logo.png" />
            </Application>
            <Application Id="SshAskpass" Executable="app\resources\askpass.exe">
              <uap:VisualElements Square150x150Logo="Assets\Other150.png" Square44x44Logo='Assets\Other44.png' />
            </Application></Applications></Package>"#;
        assert_eq!(manifest_logos(m, Some("Claude"), None), Some((Some("Assets\\Square44x44Logo.png".into()), Some("Assets\\Square150x150Logo.png".into()))));
        assert_eq!(manifest_logos(m, None, Some("app/resources/askpass.exe")).unwrap().0.as_deref(), Some("Assets\\Other44.png"));
        assert_eq!(manifest_logos(m, Some("нет такого"), None).unwrap().0.as_deref(), Some("Assets\\Square44x44Logo.png"), "иначе первое");
        assert_eq!(manifest_logos("<Package/>", None, None), None);
        assert_eq!(xml_attr(r#"<a xId="1" Id="2">"#, "Id").as_deref(), Some("2"));
        let (root, rel) = package_root_of_exe("C:\\Program Files\\WindowsApps\\Claude_18.35363.0.0_x64__pzs8sxrjxfjjc\\app\\Claude.exe").unwrap();
        assert_eq!(root, std::path::PathBuf::from("C:\\Program Files\\WindowsApps\\Claude_18.35363.0.0_x64__pzs8sxrjxfjjc"));
        assert_eq!(rel, "app\\Claude.exe");
        assert!(package_root_of_exe("C:\\Windows\\explorer.exe").is_none());
    }

    #[test]
    fn unbox_small_in_big() {
        init();
        // 48 px значок в левом верхнем углу прозрачного 256 (так SHIL_JUMBO отдаёт exe без крупного кадра)
        let mut big = Icon { w: 256, h: 256, pixels: vec![0; 256 * 256 * 4] };
        for y in 0..48 {
            for x in 0..48 {
                big.pixels[((y * 256 + x) * 4) as usize..((y * 256 + x) * 4 + 4) as usize].copy_from_slice(&[40, 80, 160, 255]);
            }
        }
        let u = unbox(big.clone());
        assert!(u.w == u.h && u.w >= 48 && u.w <= 52, "вырезан квадрат вокруг значка: {}", u.w);
        let f = finish(big, 128).unwrap();
        let (l, t, r, b) = content_box(&f).unwrap();
        assert!(r - l >= 118 && b - t >= 118, "после вписывания значок крупный: {:?}", (l, t, r, b));
        // обычный значок с полями не трогаем
        let d = disc(256, (200, 50, 50));
        assert_eq!(unbox(d.clone()).w, 256);
        // пустая картинка: как есть
        let e = Icon { w: 128, h: 128, pixels: vec![0; 128 * 128 * 4] };
        assert_eq!(unbox(e).w, 128);
    }

    #[test]
    fn native_exe_icon_big() {
        init();
        // у notepad.exe (или его .mun) есть кадр 256: родной значок крупный и не пустой
        let ic = res_icon_raw("C:\\Windows\\System32\\notepad.exe", 0)
            .or_else(|| res_icon_raw("C:\\Windows\\SystemResources\\notepad.exe.mun", 0))
            .or_else(|| res_icon_raw("C:\\Windows\\System32\\imageres.dll", 0))
            .expect("значок");
        println!("родной кадр {}x{}", ic.w, ic.h);
        assert!(ic.w >= 48 && premul_ok(&ic));
        let f = for_path("C:\\Windows\\System32\\notepad.exe", 128).expect("notepad");
        assert_eq!((f.w, f.h), (128, 128));
        assert!(premul_ok(&f));
        // нет файла: None, без паники
        assert!(res_icon("C:\\нет\\такого.exe", 0).is_none());
    }

    /// Значки дока (dock.txt только читаем, плюс программы с открытыми окнами): до (оболочка) и после
    /// (родной крупный кадр / логотип пакета) в PNG: верхний ряд до, нижний после, справа то же в 64 px.
    #[test]
    fn dock_icons_before_after_png() {
        init();
        let mut paths: Vec<String> = Vec::new();
        let dock = std::env::var("LOCALAPPDATA").map(|d| format!("{d}\\AquaShell\\dock.txt")).unwrap_or_default();
        if let Ok(t) = std::fs::read_to_string(&dock) {
            for l in t.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#') && *l != "---") {
                paths.push(l.to_string());
            }
        }
        for w in crate::winlist::list() {
            if !w.exe.is_empty() && !paths.iter().any(|p| p.eq_ignore_ascii_case(&w.exe)) {
                paths.push(w.exe.clone());
            }
        }
        for extra in ["C:\\Program Files\\Yandex\\YandexBrowser\\Application\\browser.exe", "C:\\Program Files\\AyuGram\\AyuGram.exe"] {
            if std::path::Path::new(extra).exists() && !paths.iter().any(|p| p.eq_ignore_ascii_case(extra)) {
                paths.push(extra.to_string());
            }
        }
        let discord = std::env::var("LOCALAPPDATA").map(|d| format!("{d}\\Discord")).unwrap_or_default();
        if let Ok(rd) = std::fs::read_dir(&discord) {
            let mut apps: Vec<std::path::PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| p.join("Discord.exe").exists()).collect();
            apps.sort();
            if let Some(a) = apps.last() {
                let p = a.join("Discord.exe").to_string_lossy().into_owned();
                if !paths.iter().any(|x| x.to_lowercase().ends_with("discord.exe")) {
                    paths.push(p);
                }
            }
        }
        paths.retain(|p| !p.to_lowercase().contains("fnaf") && !p.to_lowercase().contains("cheatengine"));
        assert!(!paths.is_empty());
        // для наглядности: до трёх программ из Program Files, у которых оболочка отдаёт мелкий значок в квадрате
        let mut found = 0;
        'scan: for root in ["C:\\Program Files", "C:\\Program Files (x86)"] {
            let Ok(rd) = std::fs::read_dir(root) else { continue };
            for app in rd.flatten().take(120) {
                let Ok(files) = std::fs::read_dir(app.path()) else { continue };
                for f in files.flatten().take(12) {
                    let p = f.path().to_string_lossy().into_owned();
                    if !p.to_lowercase().ends_with(".exe") || paths.iter().any(|x| x.eq_ignore_ascii_case(&p)) {
                        continue;
                    }
                    let Some(b) = for_path_shell_only(&p, 128) else { continue };
                    if let Some((l, t, r, bb)) = content_box(&b) {
                        if (r - l).max(bb - t) < 79 && !paths.iter().any(|x| file_name_of(x).eq_ignore_ascii_case(file_name_of(&p))) {
                            println!("мелкий значок у оболочки: {p} ({}x{})", r - l, bb - t);
                            paths.push(p);
                            found += 1;
                            if found >= 3 {
                                break 'scan;
                            }
                        }
                    }
                }
            }
        }
        let (cell, small, gap) = (128u32, 64u32, 16u32);
        let n = paths.len() as u32;
        let w = gap + n * (cell + gap) + gap + n * (small + gap / 2) + gap;
        let h = gap + 2 * (cell + gap);
        let mut sheet = vec![0u8; (w * h * 4) as usize];
        for p in sheet.chunks_exact_mut(4) {
            p.copy_from_slice(&[38, 34, 32, 255]);
        }
        let blit = |sheet: &mut Vec<u8>, ic: &Icon, x0: u32, y0: u32| {
            for y in 0..ic.h {
                for x in 0..ic.w {
                    let s = ((y * ic.w + x) * 4) as usize;
                    let d = (((y0 + y) * w + x0 + x) * 4) as usize;
                    let a = ic.pixels[s + 3] as u32;
                    for c in 0..3 {
                        sheet[d + c] = (ic.pixels[s + c] as u32 + sheet[d + c] as u32 * (255 - a) / 255).min(255) as u8;
                    }
                }
            }
        };
        for (i, p) in paths.iter().enumerate() {
            let before = if p.to_lowercase().starts_with("shell:") { None } else { for_path_shell_only(p, cell) };
            let after = match p.strip_prefix("shell:AppsFolder\\") {
                Some(a) => for_aumid(a, cell),
                None => for_path(p, cell),
            };
            let amax = |i: &Option<Icon>| i.as_ref().map(|i| i.pixels.chunks_exact(4).map(|p| p[3]).max().unwrap_or(0)).unwrap_or(0);
            println!("{p}: до {} (альфа до {}), после {} (альфа до {})", before.is_some(), amax(&before), after.is_some(), amax(&after));
            let x = gap + i as u32 * (cell + gap);
            let xs = gap + n * (cell + gap) + gap + i as u32 * (small + gap / 2);
            for (row, ic) in [(0u32, before), (1, after)] {
                if let Some(ic) = ic {
                    let y = gap + row * (cell + gap);
                    blit(&mut sheet, &ic, x, y);
                    if let Some(s) = fit(ic.clone(), small) {
                        blit(&mut sheet, &s, xs, y + (cell - small) / 2);
                    }
                }
            }
        }
        let out = format!("{}\\icons_dock_before_after.png", env!("CARGO_MANIFEST_DIR"));
        assert!(save_png(&Icon { w, h, pixels: sheet }, &out));
        println!("PNG: {out}");
    }

    #[test]
    fn squarify_fills_round_icons_and_keeps_squares() {
        init();
        // круг со своим фоном и белым знаком в середине: сквиркл цвета круга
        let mut round = disc(128, (88, 101, 242));
        for y in 54..74u32 {
            for x in 54..74u32 {
                let i = ((y * 128 + x) * 4) as usize;
                round.pixels[i..i + 4].copy_from_slice(&[255; 4]);
            }
        }
        let out = squarify(round);
        assert_eq!((out.w, out.h), (128, 128));
        assert_eq!(icon_pixel(&out, 0, 0), &[0; 4]);
        let edge = icon_pixel(&out, 64, 2);
        assert!(edge[3] == 255 && edge[0].abs_diff(242) <= 6 && edge[1].abs_diff(101) <= 6 && edge[2].abs_diff(88) <= 6, "{edge:?}");
        assert!(icon_pixel(&out, 64, 64).iter().all(|&c| c >= 250));
        assert!(premul_ok(&out));

        // квадрат на всю площадь и готовый сквиркл не меняются
        let square = synthetic_icon(96, |x, y| [x as u8, y as u8, 200, 255]);
        assert_eq!(squarify(square.clone()).pixels, square.pixels);
        let mut squircle = synthetic_icon(96, |_, _| [124, 64, 220, 255]);
        mask_squircle(&mut squircle);
        assert_eq!(squarify(squircle.clone()).pixels, squircle.pixels);

        // тёмный крест без своего фона: светлая нейтральная плитка
        let cross = synthetic_icon(96, |x, y| {
            if (40..56).contains(&x) || (40..56).contains(&y) { [20, 20, 20, 255] } else { [0; 4] }
        });
        let out = squarify(cross);
        assert_eq!(icon_pixel(&out, 0, 0), &[0; 4]);
        let bg = icon_pixel(&out, 20, 6);
        assert!(bg[3] == 255 && bg[..3].iter().all(|&c| c >= 225), "{bg:?}");
        assert!(premul_ok(&out));
    }
}
