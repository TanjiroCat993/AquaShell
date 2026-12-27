//! Хранитель обоев. Windows иногда сама ставит стандартную картинку (C:\Windows\Web\Wallpaper\...)
//! при входе или после обновления, хотя пользователь выбрал свои обои. Отдельный поток раз в 20 с
//! читает обои каждого монитора через IDesktopWallpaper (вызов в Проводник, доли миллисекунды).
//! Свои обои пользователя запоминаются в wallpaper.txt; если на мониторе вдруг оказалась стандартная
//! картинка Windows, а запомненный файл существует, хранитель возвращает его и пишет об этом в лог.
//! Выключается настройкой wallpaper_guard=0.

use std::time::Duration;
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED};
use windows::Win32::UI::Shell::{DesktopWallpaper, IDesktopWallpaper};

const PERIOD: Duration = Duration::from_secs(20);

pub fn start() {
    let _ = std::thread::Builder::new().name("wallguard".into()).spawn(|| {
        if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
            return;
        }
        // первый проход чуть позже запуска: Проводник после входа ещё раскладывает обои
        std::thread::sleep(Duration::from_secs(8));
        loop {
            if crate::setting("wallpaper_guard").as_deref() != Some("0") {
                check();
            }
            std::thread::sleep(PERIOD);
        }
    });
}

fn store_path() -> String {
    let dir = std::env::var("LOCALAPPDATA").map(|d| format!("{d}\\AquaShell")).unwrap_or_else(|_| ".".into());
    format!("{dir}\\wallpaper.txt")
}

/// Стандартная картинка Windows, которую система ставит сама.
pub(crate) fn is_windows_default(path: &str) -> bool {
    let p = path.trim().to_lowercase().replace('/', "\\");
    p.is_empty() || p.contains("\\windows\\web\\wallpaper\\") || p.ends_with("\\transcodedwallpaper")
}

/// Запомненные обои: строки «id монитора|путь», последняя строка «*|путь» для любого монитора.
fn load() -> Vec<(String, String)> {
    std::fs::read_to_string(store_path())
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('|').map(|(a, b)| (a.to_string(), b.to_string())))
        .collect()
}

fn save(v: &[(String, String)]) {
    let text: String = v.iter().map(|(a, b)| format!("{a}|{b}\n")).collect();
    let _ = std::fs::write(store_path(), text);
}

/// Что вернуть на монитор id: его запомненные обои или общие.
pub(crate) fn wanted(saved: &[(String, String)], id: &str) -> Option<String> {
    saved.iter().find(|(m, _)| m == id).or_else(|| saved.iter().find(|(m, _)| m == "*")).map(|(_, p)| p.clone())
}

fn check() {
    unsafe {
        let Ok(dw) = CoCreateInstance::<_, IDesktopWallpaper>(&DesktopWallpaper, None, CLSCTX_ALL) else { return };
        let Ok(count) = dw.GetMonitorDevicePathCount() else { return };
        let mut now: Vec<(String, String)> = Vec::new();
        for i in 0..count {
            let Ok(id) = dw.GetMonitorDevicePathAt(i) else { continue };
            let idstr = id.to_string().unwrap_or_default();
            let wp = dw.GetWallpaper(PCWSTR(id.0));
            CoTaskMemFree(Some(id.0 as *const _));
            let path = match wp {
                Ok(p) => {
                    let s = p.to_string().unwrap_or_default();
                    CoTaskMemFree(Some(p.0 as *const _));
                    s
                }
                Err(_) => continue,
            };
            now.push((idstr, path));
        }
        if now.is_empty() {
            return;
        }
        let mut saved = load();
        let mut changed = false;
        for (id, path) in &now {
            if is_windows_default(path) {
                let Some(want) = wanted(&saved, id) else { continue };
                if is_windows_default(&want) || !std::path::Path::new(&want).exists() {
                    continue;
                }
                let r = dw.SetWallpaper(&HSTRING::from(id.as_str()), &HSTRING::from(want.as_str()));
                crate::log(&format!("обои: Windows поставила стандартные ({path}), возвращаю свои ({want}): {}", if r.is_ok() { "готово" } else { "ошибка" }));
            } else if wanted(&saved, id).as_deref() != Some(path.as_str()) {
                // пользователь выбрал свои обои: запомнить для этого монитора и как общие
                saved.retain(|(m, _)| m != id && m != "*");
                saved.push((id.clone(), path.clone()));
                saved.push(("*".into(), path.clone()));
                changed = true;
            }
        }
        if changed {
            save(&saved);
        }
    }
}

// The AquaShell collection is procedural and original, not copied from macOS.
// Generate only on explicit click, preserving existing user files.
pub(crate) fn open_gallery() {
    let _ = std::thread::Builder::new().name("aqua-wallpapers".into()).spawn(|| {
        let Some(base) = std::env::var_os("LOCALAPPDATA") else { return };
        let dir = std::path::PathBuf::from(base).join("AquaShell").join("wallpapers");
        if let Err(e) = create_gallery(&dir) {
            crate::log(&format!("wallpaper gallery: {e}"));
            return;
        }
        if let Err(e) = std::process::Command::new("explorer.exe").arg(&dir).spawn() {
            crate::log(&format!("wallpaper gallery open: {e}"));
        }
    });
}

/// The user's own Wallpaper folder (including a redirected Pictures known
/// folder). Never enumerate or copy its contents: only open the folder on click.
pub(crate) fn open_my_wallpapers() {
    let _ = std::thread::Builder::new().name("aqua-my-wallpapers".into()).spawn(|| {
        use windows::Win32::UI::Shell::{SHGetKnownFolderPath, FOLDERID_Pictures, KF_FLAG_DEFAULT};
        let pictures = unsafe {
            SHGetKnownFolderPath(&FOLDERID_Pictures, KF_FLAG_DEFAULT, None).ok().and_then(|p| {
                let s = p.to_string().ok();
                CoTaskMemFree(Some(p.0.cast()));
                s.filter(|v| !v.is_empty()).map(std::path::PathBuf::from)
            })
        };
        let dir = pictures.as_deref().and_then(|p| choose_wallpaper_dir(p, |d| d.is_dir()));
        if let Some(dir) = dir {
            if let Err(e) = std::process::Command::new("explorer.exe").arg(dir).spawn() {
                crate::log(&format!("my wallpaper folder: {e}"));
                open_windows_background();
            }
        } else {
            open_windows_background();
        }
    });
}

fn choose_wallpaper_dir(pictures: &std::path::Path, is_dir: impl Fn(&std::path::Path) -> bool) -> Option<std::path::PathBuf> {
    if !pictures.is_absolute() { return None; }
    let wallpapers = pictures.join("Wallpapers");
    if is_dir(&wallpapers) {
        Some(wallpapers)
    } else if is_dir(pictures) {
        Some(pictures.to_path_buf())
    } else {
        None
    }
}

pub(crate) fn open_windows_background() {
    if let Err(e) = std::process::Command::new("explorer.exe").arg("ms-settings:personalization-background").spawn() {
        crate::log(&format!("wallpaper settings: {e}"));
    }
}

fn create_gallery(dir: &std::path::Path) -> std::io::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(dir)?;
    for (i, name) in ["Aqua - Polar light.bmp", "Aqua - Alpine dusk.bmp", "Aqua - Pacific fog.bmp"].iter().enumerate() {
        match std::fs::OpenOptions::new().write(true).create_new(true).open(dir.join(name)) {
            Ok(mut file) => file.write_all(&wallpaper_bmp(1920, 1080, i))?,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {},
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn wallpaper_bmp(width: u32, height: u32, palette: usize) -> Vec<u8> {
    let colors = [
        [[12., 28., 53.], [46., 111., 145.], [158., 217., 218.], [29., 69., 111.]],
        [[39., 27., 54.], [91., 81., 138.], [243., 170., 133.], [45., 48., 81.]],
        [[11., 39., 48.], [53., 109., 111.], [174., 209., 190.], [27., 74., 84.]],
    ][palette % 3];
    let row = ((width as usize * 3 + 3) / 4) * 4;
    let size = 54 + row * height as usize;
    let mut out = vec![0u8; size];
    out[0..2].copy_from_slice(b"BM");
    out[2..6].copy_from_slice(&(size as u32).to_le_bytes());
    out[10..14].copy_from_slice(&54u32.to_le_bytes());
    out[14..18].copy_from_slice(&40u32.to_le_bytes());
    out[18..22].copy_from_slice(&width.to_le_bytes());
    out[22..26].copy_from_slice(&height.to_le_bytes());
    out[26..28].copy_from_slice(&1u16.to_le_bytes());
    out[28..30].copy_from_slice(&24u16.to_le_bytes());
    out[34..38].copy_from_slice(&((size - 54) as u32).to_le_bytes());
    let smooth = |v: f32| { let t = v.clamp(0.0, 1.0); t * t * (3.0 - 2.0 * t) };
    for (y, line) in out[54..].chunks_exact_mut(row).enumerate() {
        let v = 1.0 - y as f32 / height.max(1) as f32;
        for (x, pixel) in line[..width as usize * 3].chunks_exact_mut(3).enumerate() {
            let u = x as f32 / width.max(1) as f32;
            let horizon = 0.53 + 0.10 * (u * 5.2 + palette as f32).sin() + 0.037 * (u * 10.1).cos();
            let soft = smooth((v - horizon + 0.22) / 0.4);
            let glow = (-((u - 0.71).powi(2) * 5.0 + (v - horizon + 0.05).powi(2) * 24.0)).exp() * 0.78;
            let foreground = smooth((v - 0.69 - 0.09 * (u * 6.4 + palette as f32).cos()) / 0.10);
            let noise = (((x as u32).wrapping_mul(73856093) ^ (y as u32).wrapping_mul(19349663)) & 127) as f32 / 127.0 - 0.5;
            for k in 0..3 {
                let base = colors[0][k] * (1.0 - soft) + colors[1][k] * soft;
                let lit = base * (1.0 - glow) + colors[2][k] * glow;
                pixel[2-k] = (lit * (1.0 - foreground) + colors[3][k] * foreground + noise * 1.8).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qa27_user_wallpaper_directory_choice() {
        let pictures = std::path::Path::new(r"D:\Redirected\My Pictures");
        let wallpapers = pictures.join("Wallpapers");
        assert_eq!(choose_wallpaper_dir(pictures, |d| d == wallpapers.as_path() || d == pictures), Some(wallpapers.clone()));
        assert_eq!(choose_wallpaper_dir(pictures, |d| d == pictures), Some(pictures.to_path_buf()));
        assert_eq!(choose_wallpaper_dir(pictures, |_| false), None);
        assert_eq!(choose_wallpaper_dir(std::path::Path::new("relative"), |_| true), None);
    }

    #[test]
    fn qa27_original_wallpaper_formats() {
        let a = wallpaper_bmp(31, 17, 0);
        let b = wallpaper_bmp(31, 17, 1);
        assert_eq!(&a[..2], b"BM");
        assert_eq!(u32::from_le_bytes(a[2..6].try_into().unwrap()) as usize, a.len());
        assert_eq!(a.len(), 54 + 96 * 17);
        assert_eq!(u32::from_le_bytes(a[18..22].try_into().unwrap()), 31);
        assert_ne!(a, b);
        assert_eq!(a, wallpaper_bmp(31, 17, 0));
    }

    #[test]
    fn defaults_and_choice() {
        assert!(is_windows_default("C:\\Windows\\web\\wallpaper\\Windows\\img0.jpg"));
        assert!(is_windows_default(""));
        assert!(!is_windows_default("D:\\Wallpapers\\mac.png"));
        let saved = vec![("a".to_string(), "x.png".to_string()), ("*".to_string(), "y.png".to_string())];
        assert_eq!(wanted(&saved, "a").as_deref(), Some("x.png"));
        assert_eq!(wanted(&saved, "b").as_deref(), Some("y.png"));
    }
}
