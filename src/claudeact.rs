//! Работа Claude (Claude Code в приложении Claude) в чёлке.
//!
//! Источник данных: хуки Claude Code. Claude запускает «aqua_shell.exe --claude-hook <Событие>»,
//! процесс читает JSON хука из stdin и обновляет файл сессии
//! %USERPROFILE%\.claude\island\sessions\<session_id>.json (USERPROFILE, а не LOCALAPPDATA: приложение
//! Claude из MSIX, и LOCALAPPDATA у него виртуализирован). В stdout хук ничего не пишет (stdout части
//! хуков уходит обратно в Claude) и всегда выходит с кодом 0.
//!
//! В файле сессии только то, что нужно чёлке: состояние, событие, имя инструмента, короткое
//! описание действия и время. Рабочую папку (cwd) и другие пути не пишем. По Stop файл остаётся
//! («Готово» ещё 10 секунд), по SessionEnd удаляется. Папке island ставятся права только для
//! текущего пользователя (без Everyone и без наследования от профиля).
//!
//! Чёлка следит за папкой через FindFirstChangeNotificationW: в покое поток спит, просыпается от
//! изменения файлов, а пока что-то показано, ещё раз в секунду (таймеры «готово» и устаревания).

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows::core::PCWSTR;
use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::*;
use windows::Win32::System::Threading::WaitForSingleObject;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::discordrpc::json::{self, Val};

/// Файл без обновлений дольше этого считается брошенным (Claude упал или закрыт).
const STALE: Duration = Duration::from_secs(15 * 60);
/// Сколько показывать «Готово» после конца ответа.
const DONE_KEEP: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq)]
pub struct ClaudeActivity {
    /// идёт ответ (false: только что закончил, показываем «Готово»)
    pub working: bool,
    /// начало текущего запроса
    pub since: SystemTime,
    /// когда закончил (для замороженного таймера «Готово»)
    pub until: Option<SystemTime>,
    /// что делает: «Правит settings.rs», «Думает»
    pub action: String,
    /// сколько сессий работает параллельно
    pub sessions: usize,
}

impl ClaudeActivity {
    /// Секунды с начала запроса (у законченного: длительность ответа).
    pub fn elapsed_secs(&self) -> u64 {
        self.until.unwrap_or_else(SystemTime::now).duration_since(self.since).map(|d| d.as_secs()).unwrap_or(0)
    }
}

static STATE: Mutex<Option<ClaudeActivity>> = Mutex::new(None);
static NOTIFY: AtomicIsize = AtomicIsize::new(0);
static NOTIFY_MSG: AtomicIsize = AtomicIsize::new(0);
static STARTED: AtomicBool = AtomicBool::new(false);

/// Текущая активность Claude (None: ничего не показывать).
pub fn snapshot() -> Option<ClaudeActivity> {
    STATE.lock().ok()?.clone()
}

/// Длина описания действия в файле сессии (в чёлке строка всё равно короткая).
const DETAIL_MAX: usize = 60;

fn island_dir() -> Option<String> {
    let home = std::env::var("USERPROFILE").ok().filter(|v| !v.is_empty())?;
    Some(format!("{home}\\.claude\\island"))
}

fn sessions_dir() -> Option<String> {
    island_dir().map(|dir| format!("{dir}\\sessions"))
}

/// Права на папку island только для текущего пользователя: защищённый DACL с одной записью
/// (полный доступ, наследуется вложенными папками и файлами). Everyone и права, унаследованные
/// от профиля, убираются; SetNamedSecurityInfoW сам переносит новые права на уже лежащие файлы.
pub(crate) fn restrict_to_user(dir: &str) -> Result<(), String> {
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows::Win32::Security::{
        GetSecurityDescriptorDacl, ACL, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    };
    let sid = crate::lockscreen::user_sid().ok_or("SID пользователя не прочитался")?;
    let sddl: Vec<u16> = format!("D:P(A;OICI;FA;;;{sid})").encode_utf16().chain(Some(0)).collect();
    let path: Vec<u16> = dir.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(sddl.as_ptr()), SDDL_REVISION_1, &mut sd, None)
            .map_err(|e| format!("SDDL ({:#x})", e.code().0))?;
        let mut present = windows::core::BOOL(0);
        let mut defaulted = windows::core::BOOL(0);
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let result = match GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted) {
            Ok(()) if present.as_bool() && !dacl.is_null() => {
                let code = SetNamedSecurityInfoW(
                    PCWSTR(path.as_ptr()),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    None,
                    None,
                    Some(dacl as *const ACL),
                    None,
                );
                if code == ERROR_SUCCESS {
                    Ok(())
                } else {
                    Err(format!("SetNamedSecurityInfoW ({})", code.0))
                }
            }
            _ => Err("DACL не собрался".to_string()),
        };
        let _ = LocalFree(Some(HLOCAL(sd.0)));
        result
    }
}

/// Создать папку сессий; если папки island ещё не было, сразу закрыть её от других пользователей.
fn ensure_dirs() -> Option<String> {
    let island = island_dir()?;
    let sessions = sessions_dir()?;
    let fresh = !std::path::Path::new(&island).exists();
    std::fs::create_dir_all(&sessions).ok()?;
    if fresh {
        let _ = restrict_to_user(&island);
    }
    Some(sessions)
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn ms_time(ms: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(ms)
}

// ---------------- хук (отдельный короткий процесс) ----------------

/// «aqua_shell.exe --claude-hook <Событие>». Ничего не пишет в stdout, ошибки глотает.
pub fn hook_main(event_arg: Option<&str>) {
    let _ = std::panic::catch_unwind(|| hook(event_arg));
}

fn hook(event_arg: Option<&str>) {
    use std::io::Read;
    let mut input = String::new();
    let _ = std::io::stdin().take(16 * 1024 * 1024).read_to_string(&mut input);
    let v = json::parse(input.trim()).unwrap_or(Val::Null);
    let event = v.get("hook_event_name").str().map(str::to_string).or_else(|| event_arg.map(str::to_string)).unwrap_or_default();
    let sid: String = v.get("session_id").str().unwrap_or("default").chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').take(80).collect();
    let sid = if sid.is_empty() { "default".to_string() } else { sid };
    if event == "SessionEnd" {
        // Сессия закрыта: файл больше не нужен. По Stop не удаляем, иначе «Готово» пропадёт сразу.
        if let Some(dir) = sessions_dir() {
            let _ = std::fs::remove_file(format!("{dir}\\{sid}.json"));
        }
        return;
    }
    let Some(dir) = ensure_dirs() else { return };
    let path = format!("{dir}\\{sid}.json");
    let old = std::fs::read_to_string(&path).ok().and_then(|t| json::parse(&t));
    let old_started = old.as_ref().and_then(|o| o.get("started_at").num()).map(|n| n as u64);
    let old_state = old.as_ref().and_then(|o| o.get("state").str().map(str::to_string));
    let now = now_ms();
    let tool = v.get("tool_name").str().unwrap_or("").to_string();
    let (state, detail, started) = match event.as_str() {
        "UserPromptSubmit" => ("working", "Думает".to_string(), now),
        "PreToolUse" => {
            // новый запрос без UserPromptSubmit (хук не настроен): начинаем отсчёт сейчас
            let started = if old_state.as_deref() == Some("working") { old_started.unwrap_or(now) } else { now };
            ("working", describe(&tool, v.get("tool_input")), started)
        }
        "PostToolUse" | "PostToolUseFailure" => {
            if old_state.as_deref() != Some("working") {
                return;
            }
            ("working", "Думает".to_string(), old_started.unwrap_or(now))
        }
        "Notification" => {
            if old_state.as_deref() != Some("working") {
                return;
            }
            ("working", "Ждёт подтверждения".to_string(), old_started.unwrap_or(now))
        }
        "Stop" | "StopFailure" => {
            if old.is_none() {
                return;
            }
            ("done", "Готово".to_string(), old_started.unwrap_or(now))
        }
        _ => return,
    };
    let body = session_body(state, &event, &tool, &detail, started, now);
    // атомарная замена: читатель никогда не видит полфайла
    let tmp = format!("{path}.{}.tmp", std::process::id());
    if std::fs::write(&tmp, body).is_ok() && std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// JSON файла сессии: без cwd и путей, описание действия не длиннее DETAIL_MAX символов.
fn session_body(state: &str, event: &str, tool: &str, detail: &str, started: u64, now: u64) -> String {
    format!(
        "{{\"state\":{},\"event\":{},\"tool\":{},\"detail\":{},\"started_at\":{started},\"updated_at\":{now}}}",
        json::esc(state),
        json::esc(event),
        json::esc(&short(tool, 40)),
        json::esc(&short(detail, DETAIL_MAX))
    )
}

fn file_name(p: &str) -> String {
    p.rsplit(['\\', '/']).next().unwrap_or(p).to_string()
}

fn short(s: &str, n: usize) -> String {
    let s = s.trim().lines().next().unwrap_or("");
    if s.chars().count() > n {
        s.chars().take(n.saturating_sub(1)).collect::<String>() + "…"
    } else {
        s.to_string()
    }
}

/// Что делает инструмент, по-человечески.
pub fn describe(tool: &str, input: &Val) -> String {
    let file = input.get("file_path").str().or_else(|| input.get("notebook_path").str()).map(file_name);
    match tool {
        "Edit" | "MultiEdit" | "NotebookEdit" => file.map(|f| format!("Правит {f}")).unwrap_or_else(|| "Правит файл".into()),
        "Write" => file.map(|f| format!("Пишет {f}")).unwrap_or_else(|| "Пишет файл".into()),
        "Read" => file.map(|f| format!("Читает {f}")).unwrap_or_else(|| "Читает файл".into()),
        "Bash" | "PowerShell" => match input.get("description").str().filter(|d| !d.trim().is_empty()) {
            Some(d) => format!("Запускает: {}", short(d, 48)),
            None => "Запускает команду".into(),
        },
        "Grep" | "Glob" => "Ищет в файлах".into(),
        "WebSearch" => "Ищет в интернете".into(),
        "WebFetch" => "Читает страницу".into(),
        "Task" | "Agent" => "Запускает помощника".into(),
        "TodoWrite" => "Обновляет план".into(),
        t if t.starts_with("mcp__") => "Работает с инструментом".into(),
        "" => "Думает".into(),
        t => format!("Работает: {}", short(t, 32)),
    }
}

// ---------------- слежение в чёлке ----------------

/// Запустить слежение. notify получает сообщение msg при каждом изменении.
pub fn start(notify: HWND, msg: u32) {
    NOTIFY.store(notify.0 as isize, Ordering::Release);
    NOTIFY_MSG.store(msg as isize, Ordering::Release);
    if STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let Some(dir) = sessions_dir() else { return };
    let r = std::thread::Builder::new().name("claudeact".into()).spawn(move || watch(dir));
    if r.is_err() {
        crate::log("Claude: поток слежения не запустился");
    }
}

/// Остановить уведомления (поток спит в ожидании и умрёт вместе с процессом).
pub fn shutdown() {
    NOTIFY.store(0, Ordering::Release);
}

fn notify() {
    let h = NOTIFY.load(Ordering::Acquire);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(h as *mut _)), NOTIFY_MSG.load(Ordering::Acquire) as u32, WPARAM(0), LPARAM(0));
        }
    }
}

fn watch(dir: String) {
    let _ = std::fs::create_dir_all(&dir);
    // Старые установки: папка создана до этой версии и наследует права профиля (там бывает Everyone).
    if let Some(island) = island_dir() {
        match restrict_to_user(&island) {
            Ok(()) => crate::log("Claude: папка сессий доступна только текущему пользователю"),
            Err(e) => crate::log(&format!("Claude: права папки сессий не поменялись: {e}")),
        }
    }
    let wdir: Vec<u16> = dir.encode_utf16().chain(Some(0)).collect();
    let change = unsafe { FindFirstChangeNotificationW(PCWSTR(wdir.as_ptr()), false, FILE_NOTIFY_CHANGE_LAST_WRITE | FILE_NOTIFY_CHANGE_FILE_NAME) };
    let change = match change {
        Ok(h) if !h.is_invalid() => Some(h),
        _ => {
            crate::log("Claude: не удалось следить за папкой сессий, проверяю раз в секунду");
            None
        }
    };
    loop {
        let act = scan(&dir);
        let shown = act.is_some();
        let changed = STATE.lock().map(|mut g| {
            if *g != act {
                *g = act;
                true
            } else {
                false
            }
        });
        if changed.unwrap_or(false) {
            notify();
        }
        // пока что-то показано: раз в секунду (истечение «Готово» и устаревших файлов); иначе ждём изменений
        let timeout = if shown || change.is_none() { 1000 } else { 60_000 };
        match change {
            Some(h) => unsafe {
                let r = WaitForSingleObject(h, timeout);
                if r == WAIT_OBJECT_0 {
                    let _ = FindNextChangeNotification(h);
                    // хуки пишут пачкой (Pre/Post подряд): склеиваем
                    std::thread::sleep(Duration::from_millis(60));
                }
            },
            None => std::thread::sleep(Duration::from_millis(timeout as u64)),
        }
    }
}

struct Sess {
    working: bool,
    started: u64,
    updated: u64,
    detail: String,
}

fn scan(dir: &str) -> Option<ClaudeActivity> {
    let now = now_ms();
    let mut list = Vec::new();
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&p) else { continue };
        let Some(v) = json::parse(&text) else { continue };
        let updated = v.get("updated_at").num().unwrap_or(0.0) as u64;
        let age = now.saturating_sub(updated);
        let working = v.get("state").str() == Some("working");
        if age > STALE.as_millis() as u64 {
            // брошенные файлы убираем, чтобы папка не росла
            if age > 24 * 3600 * 1000 {
                let _ = std::fs::remove_file(&p);
            }
            continue;
        }
        if !working && age > DONE_KEEP.as_millis() as u64 {
            continue;
        }
        list.push(Sess { working, started: v.get("started_at").num().unwrap_or(updated as f64) as u64, updated, detail: v.get("detail").str().unwrap_or("").to_string() });
    }
    let n_working = list.iter().filter(|s| s.working).count();
    // главная: последняя обновлённая работающая, иначе последняя законченная
    let best = list.iter().filter(|s| s.working).max_by_key(|s| s.updated).or_else(|| list.iter().max_by_key(|s| s.updated))?;
    Some(ClaudeActivity {
        working: best.working,
        since: ms_time(best.started.min(best.updated.max(best.started))),
        until: (!best.working).then(|| ms_time(best.updated)),
        action: if best.detail.is_empty() { "Думает".into() } else { best.detail.clone() },
        sessions: n_working,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_tools() {
        let v = json::parse(r#"{"file_path":"C:\\x\\src\\settings.rs"}"#).unwrap();
        assert_eq!(describe("Edit", &v), "Правит settings.rs");
        assert_eq!(describe("Grep", &Val::Null), "Ищет в файлах");
        assert_eq!(describe("Bash", &Val::Null), "Запускает команду");
    }

    #[test]
    fn session_file_has_no_paths() {
        let long = format!("Правит {}.rs", "очень_длинное_имя_файла_".repeat(8));
        let body = session_body("working", "PreToolUse", "Edit", &long, 1, 2);
        let v = json::parse(&body).unwrap();
        assert!(v.get("cwd").str().is_none());
        assert!(!body.contains("cwd"));
        assert!(v.get("detail").str().unwrap().chars().count() <= DETAIL_MAX);
        assert_eq!(v.get("state").str(), Some("working"));
        assert_eq!(v.get("started_at").num(), Some(1.0));
    }

    #[test]
    fn island_acl_only_current_user() {
        use windows::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
        use windows::Win32::Security::{ACL, DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
        let root = std::env::temp_dir().join(format!("aqua-island-acl-{}", std::process::id()));
        let file = root.join("sessions").join("t.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "{}").unwrap();
        let result = restrict_to_user(root.to_str().unwrap());
        // сколько записей в DACL (после смены прав: одна, текущий пользователь)
        let aces = |p: &std::path::Path| unsafe {
            let w: Vec<u16> = p.to_str().unwrap().encode_utf16().chain(Some(0)).collect();
            let mut dacl: *mut ACL = std::ptr::null_mut();
            let mut sd = PSECURITY_DESCRIPTOR::default();
            let code = GetNamedSecurityInfoW(PCWSTR(w.as_ptr()), SE_FILE_OBJECT, DACL_SECURITY_INFORMATION, None, None, Some(&mut dacl), None, &mut sd);
            let n = (code == ERROR_SUCCESS && !dacl.is_null()).then(|| (*dacl).AceCount);
            let _ = LocalFree(Some(HLOCAL(sd.0)));
            n
        };
        let (dir_aces, file_aces) = (aces(&root), aces(&file));
        // файл после смены прав по-прежнему читается и переписывается
        let rw = std::fs::write(&file, "{\"a\":1}").is_ok() && std::fs::read_to_string(&file).is_ok();
        let _ = std::fs::remove_dir_all(&root);
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(dir_aces, Some(1));
        assert_eq!(file_aces, Some(1));
        assert!(rw);
    }
}
