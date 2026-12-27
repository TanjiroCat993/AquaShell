//! AquaShell: Dynamic Island для Windows (первая часть будущей замены MyDockFinder).
//! Один процесс, без WebView: D3D11 + DirectComposition + Direct2D. В покое не тратит процессор.
#![windows_subsystem = "windows"]

mod anim;
mod atomic_file;
mod audio;
mod calls;
mod claudeact;
mod agentstatus;
mod discordrpc;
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
mod iconthemes;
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
mod plugins;
mod surround;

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
        settings::refresh_liquid_glass_cache();
        iconthemes::reload();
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
        cursorfind::reload_settings();
    }
}

/// Перезапуск без убийства процесса изнутри обработчика: выходим из цикла, убираем за собой
/// (резерв места дока, панель задач), потом запускаем новый экземпляр.
pub fn request_restart() {
    calls::prepare_restart_handoff();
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
    setting_in(&text, key).map(str::to_string)
}

fn setting_in<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.trim_start_matches('\u{feff}').lines().find_map(|l| {
        let (k, v) = l.split_once('=')?;
        (k.trim() == key).then(|| v.trim())
    })
}

/// Записать настройку, сохранив остальные.
pub fn set_setting(key: &str, value: &str) {
    let _ = update_setting(key, value, |_| true);
}

fn update_setting(key: &str, value: &str, should_write: impl FnOnce(&str) -> bool) -> std::io::Result<bool> {
    let path = std::path::PathBuf::from(settings_path());
    update_setting_at(&path, key, value, should_write, plugins::cache_settings)
}

fn update_setting_at(path: &std::path::Path, key: &str, value: &str, should_write: impl FnOnce(&str) -> bool, saved: impl FnOnce(&str)) -> std::io::Result<bool> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(err),
    };
    if !should_write(&text) {
        return Ok(false);
    }
    let mut out = String::with_capacity(text.len() + key.len() + value.len() + 2);
    let body = text.strip_prefix('\u{feff}').unwrap_or(&text);
    out.push_str(&text[..text.len() - body.len()]);
    for line in body.split_inclusive('\n') {
        if !line.split_once('=').is_some_and(|(name, _)| name.trim() == key) {
            out.push_str(line);
        }
    }
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    if out.len() > text.len() - body.len() && !out.ends_with('\n') {
        out.push_str(eol);
    }
    out.push_str(&format!("{key}={value}{eol}"));
    atomic_file::replace(path, out.as_bytes())?;
    saved(&out);
    Ok(true)
}

/// Размер чёлки относительно макбучного (1.0).
pub fn ui_size() -> f32 {
    setting("size").and_then(|v| v.parse::<f32>().ok()).map(|v| v.clamp(0.5, 1.2)).unwrap_or(1.0)
}

pub fn set_ui_size(v: f32) {
    set_setting("size", &v.to_string());
}

/// A manually repeated, unadorned launch is how Explorer/Start shortcuts open
/// settings. Explicit service/installer/probe/restart/startup invocations never
/// activate another window.
fn duplicate_opens_settings(args:&[String])->bool{
    matches!(args,[ _ ]) || matches!(args,[ _, flag ] if flag=="--settings")
}

#[cfg(test)]
#[test]
fn qa27_only_interactive_duplicate_reopens_settings(){
    let args=|flag:Option<&str>|std::iter::once("aqua_shell.exe".to_owned()).chain(flag.map(str::to_owned)).collect::<Vec<_>>();
    assert!(duplicate_opens_settings(&args(None)));
    assert!(duplicate_opens_settings(&args(Some("--settings"))));
    for flag in ["--startup","--restart","--probe","--installer-probe","--native-banner-guard","--agent-status","--lock-preview"]{
        assert!(!duplicate_opens_settings(&args(Some(flag))));
    }
}

fn main() -> Result<()> {
    // Packager checks this exact contract without creating settings, registry or UI.
    if std::env::args().nth(1).as_deref() == Some("--installer-probe") {
        std::process::exit(73);
    }
    // Explicit, local, data-only activity API; before graphics, singleton and any hooks.
    if let Some(code) = agentstatus::cli(&std::env::args().skip(1).collect::<Vec<_>>()) {
        std::process::exit(code);
    }
    // Before desktop integration, optional hooks, singleton setup or UI creation.
    if std::env::args().nth(1).as_deref() == Some("--native-banner-guard") {
        notify::native_banners::guard_main();
        return Ok(());
    }
    // хук Claude Code (claudeact.rs): до мьютекса и любых окон, ничего в stdout, всегда код 0
    {
        let mut it = std::env::args().skip(1);
        if it.next().as_deref() == Some("--claude-hook") {
            claudeact::hook_main(it.next().as_deref());
            std::process::exit(0);
        }
    }
    std::panic::set_hook(Box::new(|info| log(&format!("PANIC: {info}"))));
    // сторож панели задач: ждёт конца основного процесса и возвращает панель, если тот упал (dock.rs)
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--taskbar-guard") {
        if let Some(pid) = args.get(i + 1).and_then(|p| p.parse::<u32>().ok()) {
            dock::taskbar_guard(pid);
        }
        return Ok(());
    }
    // системные иконки набора в реестр (запуск с правами администратора из настроек): без мьютекса, без окон
    if args.get(1).map(String::as_str) == Some("--restore-icons") {
        std::process::exit(iconthemes::restore_cli());
    }
    if let Some(i) = args.iter().position(|a| a == "--apply-icons") {
        let code = iconthemes::apply_cli(&args[i + 1..]);
        std::process::exit(code);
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
        let restart = args.iter().any(|a| a == "--restart");
        let open_on_duplicate=duplicate_opens_settings(&args);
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
                    if let Ok(h)=FindWindowW(w!("AquaShellIslandHub"),PCWSTR::null()){
                        if h.0.is_null(){return false}
                        if open_on_duplicate{
                            let mut pid=0u32;
                            GetWindowThreadProcessId(h,Some(&mut pid));
                            if pid!=0{let _=AllowSetForegroundWindow(pid);}
                            let _=PostMessageW(Some(h),island::WM_APP_OPEN_SETTINGS,WPARAM(0),LPARAM(0));
                        }
                        return true;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    false
                });
                if alive || open_on_duplicate {
                    return Ok(());
                }
                log("запуск: прежний процесс завис при выходе и держит мьютекс, запускаюсь без него");
                break HANDLE::default();
            }
            break m;
        };
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        settings::refresh_liquid_glass_cache();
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
        plugins::start();
        ccenter::prewarm();
        if args.get(1).is_some_and(|a|a=="--settings"){
            settings::open(hinst,settings::SECTION_NOTCH);
        }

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
