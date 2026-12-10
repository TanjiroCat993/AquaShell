//! AquaShell: Dynamic Island для Windows (первая часть будущей замены MyDockFinder).
//! Один процесс, без WebView: D3D11 + DirectComposition + Direct2D. В покое не тратит процессор.
#![windows_subsystem = "windows"]

mod anim;
mod audio;
mod calls;
mod capture;
mod gfx;
mod glass;
mod island;
mod lockscreen;
mod media;
mod menu;
mod preview;
mod settings;
mod sound;
mod winlist;
mod icons;
mod jumplist;
mod dock;
mod dockglass;
mod menubar;
mod ccenter;
mod mixer;
mod iconpick;
mod genie;
mod genie_capture;
mod genie_draw;
mod pins;
mod aboutpc;
mod appactions;
mod notify;
mod trafficlights;
mod updater;
mod wallguard;
mod tray;
mod cursorfind;
mod shotguard;

use std::io::Write;

use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::WindowsAndMessaging::*;

static RESTART: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static SETTINGS_DIRTY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Настройки поменялись (окно настроек, меню): модули перечитают их в главном цикле, вне своих обработчиков.
pub fn settings_changed() {
    SETTINGS_DIRTY.store(true, std::sync::atomic::Ordering::Release);
    unsafe {
        let _ = PostThreadMessageW(windows::Win32::System::Threading::GetCurrentThreadId(), WM_NULL, WPARAM(0), LPARAM(0));
    }
}

/// Выйти из AquaShell красиво: чёлка доигрывает уход, потом цикл заканчивается и всё убирается.
pub fn request_exit() {
    unsafe {
        match FindWindowW(w!("AquaShellIsland"), PCWSTR::null()) {
            Ok(h) if !h.0.is_null() => {
                let _ = PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            _ => PostQuitMessage(0),
        }
    }
}

fn apply_settings_if_changed() {
    if SETTINGS_DIRTY.swap(false, std::sync::atomic::Ordering::AcqRel) {
        dock::reload_settings();
        genie::reload_settings();
        preview::reload_settings();
        island::reload_settings();
        menubar::reload_settings();
        ccenter::reload_settings();
        mixer::reload_settings();
        settings::reload_settings();
        iconpick::reload_settings();
        notify::reload_settings();
        trafficlights::reload_settings();
    }
}

/// Перезапуск без убийства процесса изнутри обработчика: выходим из цикла, убираем за собой
/// (резерв места дока, панель задач), потом запускаем новый экземпляр.
pub fn request_restart() {
    RESTART.store(true, std::sync::atomic::Ordering::Release);
    unsafe { PostQuitMessage(0) };
}

pub fn log(s: &str) {
    let dir = std::env::var("LOCALAPPDATA").map(|d| format!("{d}\\AquaShell")).unwrap_or_else(|_| ".".into());
    let _ = std::fs::create_dir_all(&dir);
    let path = format!("{dir}\\log.txt");
    // лог не растёт бесконечно
    if std::fs::metadata(&path).map(|m| m.len() > 512 * 1024).unwrap_or(false) {
        let _ = std::fs::rename(&path, format!("{dir}\\log.old.txt"));
    }
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        Ok(mut f) => {
            if let Err(e) = writeln!(f, "[{t}] {s}") {
                log_fallback(&format!("[{t}] запись в {path}: {e}; строка: {s}"));
            }
        }
        // раньше ошибка глоталась молча (при запуске из автозагрузки лог не писался): пишем причину в запасной файл
        Err(e) => log_fallback(&format!("[{t}] открыть {path}: {e}; строка: {s}")),
    }
}

fn log_fallback(line: &str) {
    let tmp = std::env::var("TEMP").unwrap_or_else(|_| ".".into());
    let path = format!(r"{tmp}\aquashell-log-error.txt");
    if std::fs::metadata(&path).map(|m| m.len() > 256 * 1024).unwrap_or(false) {
        let _ = std::fs::remove_file(&path);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{line}");
    }
}

fn settings_path() -> String {
    let dir = std::env::var("LOCALAPPDATA").map(|d| format!("{d}\\AquaShell")).unwrap_or_else(|_| ".".into());
    let _ = std::fs::create_dir_all(&dir);
    format!("{dir}\\settings.txt")
}

/// Настройка из settings.txt (строки «ключ=значение»).
pub fn setting(key: &str) -> Option<String> {
    let text = std::fs::read_to_string(settings_path()).ok()?;
    text.lines().find_map(|l| {
        let (k, v) = l.split_once('=')?;
        (k.trim() == key).then(|| v.trim().to_string())
    })
}

/// Записать настройку, сохранив остальные.
pub fn set_setting(key: &str, value: &str) {
    let text = std::fs::read_to_string(settings_path()).unwrap_or_default();
    let mut lines: Vec<String> = text.lines().filter(|l| l.split_once('=').map(|(k, _)| k.trim() != key).unwrap_or(!l.trim().is_empty())).map(|l| l.to_string()).collect();
    lines.push(format!("{key}={value}"));
    let _ = std::fs::write(settings_path(), lines.join("\n") + "\n");
}

/// Размер чёлки относительно макбучного (1.0).
pub fn ui_size() -> f32 {
    setting("size").and_then(|v| v.parse::<f32>().ok()).map(|v| v.clamp(0.5, 1.2)).unwrap_or(1.0)
}

pub fn set_ui_size(v: f32) {
    set_setting("size", &v.to_string());
}

fn main() -> Result<()> {
    std::panic::set_hook(Box::new(|info| log(&format!("PANIC: {info}"))));
    // сторож панели задач: ждёт конца основного процесса и возвращает панель, если тот упал (dock.rs)
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--taskbar-guard") {
        if let Some(pid) = args.get(i + 1).and_then(|p| p.parse::<u32>().ok()) {
            dock::taskbar_guard(pid);
        }
        return Ok(());
    }
    if std::env::args().any(|a| a == "--tray-probe") {
        // служебное: значки трея в лог
        tray::probe();
        // --tray-probe click N [left|right]: щёлкнуть по значку N (проверка)
        if let Some(i) = args.iter().position(|a| a == "click") {
            let n: i32 = args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(-1);
            let how = if args.get(i + 2).map(|s| s.as_str()) == Some("right") { tray::Click::Right } else { tray::Click::Left };
            if let Some(ic) = tray::icons().into_iter().find(|t| t.index == n) {
                tray::click(&ic, how);
                std::thread::sleep(std::time::Duration::from_millis(900));
            }
        }
        return Ok(());
    }
    if std::env::args().any(|a| a == "--probe") {
        // служебное: что сейчас звучит и что нашёл запасной путь (в лог)
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        for s in sound::sounding().unwrap_or_default() {
            log(&format!("probe: звучит {} пик {:.4}", s.exe, s.peak));
        }
        log(&format!("probe: найдено {:?}", sound::detect(None)));
        log(&format!("probe: как будто играл browser.exe: {:?}", sound::detect(Some("browser.exe"))));
        return Ok(());
    }
    unsafe {
        // один экземпляр
        // после перезапуска старый процесс ещё жив пару сотен мс: подождём его
        let restart = std::env::args().any(|a| a == "--restart");
        let mut tries = 0;
        let _m = loop {
            let m = CreateMutexW(None, true, w!("Local\\AquaShellIsland"))?;
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(m);
                if restart && tries < 50 {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    continue;
                }
                // мьютекс занят, но окон оболочки нет: прежний процесс завис при выходе
                // (такой «зомби» не убивается и держит мьютекс до перезагрузки). Ждём 3 с,
                // вдруг другой экземпляр только запускается, и если окна так и нет, работаем без мьютекса.
                let alive = (0..30).any(|_| {
                    if FindWindowW(w!("AquaShellIsland"), PCWSTR::null()).is_ok_and(|h| !h.0.is_null()) {
                        return true;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    false
                });
                if alive {
                    return Ok(());
                }
                log("запуск: прежний процесс завис при выходе и держит мьютекс, запускаюсь без него");
                break HANDLE::default();
            }
            break m;
        };
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        // шейдеры стекла компилируем заранее: окна (настройки, меню) потом открываются сразу
        dockglass::prewarm_shaders();

        let hinst: HINSTANCE = GetModuleHandleW(None)?.into();
        // чёлки: на каждом мониторе своя (или только на основном), см. island.rs
        island::start(hinst)?;
        lockscreen::start(hinst);
        if args.iter().any(|a| a == "--lock-preview") {
            // служебное: показать экран блокировки на 3 с без настоящей блокировки (проверка вида)
            lockscreen::preview();
        }
        log("запущен");
        dock::start(hinst);
        genie::start(hinst);
        trafficlights::start(hinst);
        menubar::start(hinst);
        notify::start(hinst);
        updater::start();
        wallguard::start();
        cursorfind::start();
        shotguard::start();
        ccenter::prewarm();

        let mut msg = MSG::default();
        'outer: loop {
            apply_settings_if_changed();
            lockscreen::update();
            let animating = island::wants_frames() || dock::wants_frames() || settings::wants_frames() || menubar::wants_frames() || ccenter::wants_frames() || mixer::wants_frames() || preview::wants_frames() || iconpick::wants_frames() || genie::wants_frames() || aboutpc::wants_frames() || lockscreen::wants_frames() || notify::wants_frames() || trafficlights::wants_frames();
            if animating {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == WM_QUIT {
                        break 'outer;
                    }
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                // кадры всех окон, потом ждём следующий кадр композиции (vsync один на всех)
                if genie::wants_frames() {
                    genie::frame();
                }
                island::frame();
                dock::frame();
                menubar::frame();
                if ccenter::wants_frames() {
                    ccenter::frame();
                }
                if mixer::wants_frames() {
                    mixer::frame();
                }
                if preview::wants_frames() {
                    preview::frame();
                }
                if settings::wants_frames() {
                    settings::frame();
                }
                if iconpick::wants_frames() {
                    iconpick::frame();
                }
                if aboutpc::wants_frames() {
                    aboutpc::frame();
                }
                if notify::wants_frames() {
                    notify::frame();
                }
                if trafficlights::wants_frames() {
                    trafficlights::frame();
                }
                lockscreen::update();
                dock::wait_vblank();
            } else {
                // покой: спим, пока не придёт сообщение (0% CPU)
                let r = GetMessageW(&mut msg, None, 0, 0);
                if r.0 <= 0 {
                    break;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        notify::shutdown();
        lockscreen::shutdown();
        aboutpc::shutdown();
        iconpick::shutdown();
        trafficlights::shutdown();
        cursorfind::shutdown();
        genie::shutdown();
        island::shutdown();
        preview::shutdown();
        mixer::shutdown();
        ccenter::shutdown();
        menubar::shutdown();
        shotguard::shutdown();
        dock::shutdown();
        log("выход");
        if RESTART.load(std::sync::atomic::Ordering::Acquire) {
            if let Ok(exe) = std::env::current_exe() {
                let _ = std::process::Command::new(exe).arg("--restart").spawn();
            }
        }
        let _ = PCWSTR::null();
        // всё уже убрано: завершаемся сразу, без выгрузки DLL и деструкторов
        // (на выходе процесс дважды повисал навсегда с одним потоком и держал мьютекс)
        let _ = windows::Win32::System::Threading::TerminateProcess(windows::Win32::System::Threading::GetCurrentProcess(), 0);
    }
    Ok(())
}
