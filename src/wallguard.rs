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

#[cfg(test)]
mod tests {
    use super::*;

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
