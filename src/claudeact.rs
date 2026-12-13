//! Работа Claude (Claude Code в приложении Claude) в чёлке.
//!
//! Источник данных: хуки Claude Code. Claude запускает «aqua_shell.exe --claude-hook <Событие>»,
//! процесс читает JSON хука из stdin и обновляет файл сессии
//! %USERPROFILE%\.claude\island\sessions\<session_id>.json (USERPROFILE, а не LOCALAPPDATA: приложение
//! Claude из MSIX, и LOCALAPPDATA у него виртуализирован). В stdout хук ничего не пишет (stdout части
//! хуков уходит обратно в Claude) и всегда выходит с кодом 0.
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

fn sessions_dir() -> Option<String> {
    let home = std::env::var("USERPROFILE").ok().filter(|v| !v.is_empty())?;
    Some(format!("{home}\\.claude\\island\\sessions"))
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
    let Some(dir) = sessions_dir() else { return };
    let _ = std::fs::create_dir_all(&dir);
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
        "Stop" | "SessionEnd" | "StopFailure" => {
            if old.is_none() {
                return;
            }
            ("done", "Готово".to_string(), old_started.unwrap_or(now))
        }
        _ => return,
    };
    let cwd = v.get("cwd").str().filter(|c| !c.is_empty()).or_else(|| old.as_ref().and_then(|o| o.get("cwd").str())).unwrap_or("");
    let body = format!(
        "{{\"state\":{},\"event\":{},\"tool\":{},\"detail\":{},\"started_at\":{started},\"updated_at\":{now},\"cwd\":{}}}",
        json::esc(state),
        json::esc(&event),
        json::esc(&tool),
        json::esc(&detail),
        json::esc(cwd)
    );
    // атомарная замена: читатель никогда не видит полфайла
    let tmp = format!("{path}.{}.tmp", std::process::id());
    if std::fs::write(&tmp, body).is_ok() && std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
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
}
