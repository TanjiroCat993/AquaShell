//! Discord local RPC: свой клиент именованного канала \\.\pipe\discord-ipc-N.
//! Знает, в каком голосовом канале пользователь, выключены ли микрофон и звук, и умеет
//! переключать их и выходить из канала. Работает в своём потоке, в покое почти не тратит процессор
//! (канал проверяется раз в 150 мс через PeekNamedPipe, без Discord раз в 5 с).
//!
//! Вход: один раз AUTHORIZE (окно подтверждения в Discord) с PKCE, обмен кода на токен через WinHTTP,
//! дальше AUTHENTICATE сохранённым токеном и обновление по refresh token. Токены лежат в
//! %LOCALAPPDATA%\AquaShell\discord_token.txt и никогда не пишутся в лог.
//! Ключи settings.txt: discord_client_id (ID приложения из Developer Portal), необязательные
//! discord_client_secret (если Discord откажет в обмене без секрета) и discord_http_proxy
//! (HTTP-прокси вида 127.0.0.1:10870 для запросов к discord.com).

//! Локальные OAuth-токены и секрет защищаются DPAPI текущего пользователя.
//! Старые открытые значения мигрируют атомарно; при ошибке не используются.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::core::PCWSTR;
use windows::Win32::Foundation::*;
use windows::Win32::Storage::FileSystem::*;

pub const CLIENT_ID_KEY: &str = "discord_client_id";
pub const SECRET_KEY: &str = "discord_client_secret";
pub const PROXY_KEY: &str = "discord_http_proxy";
const REDIRECT_KEY: &str = "discord_redirect_uri";

const OP_HANDSHAKE: u32 = 0;
const OP_FRAME: u32 = 1;
const OP_CLOSE: u32 = 2;
const OP_PING: u32 = 3;
const OP_PONG: u32 = 4;

/// Discord stable разрешает 2 подключения в минуту: между попытками не меньше 30 с.
const RECONNECT_GAP: Duration = Duration::from_secs(30);
const NO_DISCORD_POLL: Duration = Duration::from_secs(5);
const PUMP: Duration = Duration::from_millis(150);

/// Состояние связи с Discord (для строки в настройках).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Link {
    /// ID приложения не задан
    #[default]
    Off,
    NoDiscord,
    /// канал открыт, но доступа нет (нужно нажать «Подключить Discord»)
    NeedAuth,
    /// ждём подтверждения в окне Discord
    Waiting,
    Denied,
    AuthFailed(AuthIssue),
    Ready,
}

/// Actionable OAuth failures. A partner-scope restriction is not a user refusal.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AuthIssue {
    InvalidRedirectSetting,
    MissingRedirect,
    UnregisteredRedirect,
    InvalidRedirectUrl,
    RedirectRejected,
    RedirectNotAllowedInRpc,
    InvalidApplicationType,
    InvalidOrigin,
    AccessDenied,
    ScopeNotApproved,
    InvalidClient,
    Cancelled,
    TimedOut,
    Network,
    TokenExchange,
    Other,
}

impl AuthIssue {
    fn label(self) -> &'static str {
        match self {
            Self::InvalidRedirectSetting => "Проверьте redirect URI",
            Self::MissingRedirect => "Не указан redirect URI",
            Self::UnregisteredRedirect => "Redirect URI не совпал с зарегистрированным",
            Self::InvalidRedirectUrl => "Discord не принял формат Redirect URI",
            Self::RedirectRejected => "Discord отклонил Redirect URI",
            Self::RedirectNotAllowedInRpc => "Redirect URI недопустим в команде RPC AUTHORIZE",
            Self::InvalidApplicationType => "Discord не разрешил тип приложения",
            Self::InvalidOrigin => "Discord отклонил RPC origin",
            Self::AccessDenied => "Discord отклонил доступ (access_denied)",
            Self::ScopeNotApproved => "Discord не разрешил RPC-права",
            Self::InvalidClient => "Проверьте Application ID",
            Self::Cancelled => "Доступ отклонён пользователем",
            Self::TimedOut => "Подтверждение не получено",
            Self::Network => "Нет связи с discord.com",
            Self::TokenExchange => "Ошибка обмена OAuth2",
            Self::Other => "Ошибка авторизации Discord",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RpcCall {
    pub channel_id: String,
    pub channel: String,
    pub guild: String,
    pub self_mute: bool,
    pub self_deaf: bool,
    /// с какого момента мы видим пользователя в канале
    pub since: Instant,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    pub link: Link,
    pub pid: u32,
    /// exe Discord, который держит канал (нижний регистр) и полный путь к нему
    pub exe: String,
    pub path: String,
    pub call: Option<RpcCall>,
}

enum Cmd {
    Reload,
    Connect,
    Mute,
    Deaf,
    Leave,
    Quit,
}

static STATE: Mutex<Option<Status>> = Mutex::new(None);
static TX: Mutex<Option<Sender<Cmd>>> = Mutex::new(None);
static STARTED: AtomicBool = AtomicBool::new(false);
static NONCE: AtomicU64 = AtomicU64::new(1);

/// Текущее состояние RPC.
pub fn snapshot() -> Status {
    STATE.lock().ok().and_then(|g| g.clone()).unwrap_or_default()
}

/// RPC подключён и авторизован: звонки Discord берём только отсюда.
pub fn ready() -> bool {
    STATE.lock().ok().and_then(|g| g.as_ref().map(|s| s.link == Link::Ready)).unwrap_or(false)
}

/// Строка состояния для настроек.
pub fn status_text() -> &'static str {
    match snapshot().link {
        Link::Ready => "Подключено",
        Link::NoDiscord => "Discord не запущен",
        Link::Denied => "Отказано",
        Link::AuthFailed(issue) => issue.label(),
        Link::Waiting => "Подтвердите доступ в окне Discord",
        Link::Off | Link::NeedAuth => "Не подключено",
    }
}

fn send(c: Cmd) {
    if let Ok(g) = TX.lock() {
        if let Some(tx) = g.as_ref() {
            let _ = tx.send(c);
        }
    }
}

/// Кнопка «Подключить Discord»: начать авторизацию (окно подтверждения в Discord).
pub fn connect() {
    start();
    send(Cmd::Connect);
}

/// ID приложения поменялся: переподключиться.
pub fn reload() {
    send(Cmd::Reload);
}

pub fn toggle_mute() {
    send(Cmd::Mute);
}

pub fn toggle_deaf() {
    send(Cmd::Deaf);
}

pub fn leave() {
    send(Cmd::Leave);
}

pub fn shutdown() {
    send(Cmd::Quit);
}

/// Запустить поток RPC (повторный вызов ничего не делает).
pub fn start() {
    if STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let (tx, rx) = channel::<Cmd>();
    if let Ok(mut g) = TX.lock() {
        *g = Some(tx);
    }
    let r = std::thread::Builder::new().name("discordrpc".into()).spawn(move || run(rx));
    if r.is_err() {
        crate::log("Discord RPC: поток не запустился");
    }
}

fn publish(f: impl FnOnce(&mut Status)) {
    let changed = if let Ok(mut g) = STATE.lock() {
        let mut s = g.clone().unwrap_or_default();
        let old = s.clone();
        f(&mut s);
        let changed = s != old;
        *g = Some(s);
        changed
    } else {
        false
    };
    if changed {
        crate::calls::refresh();
    }
}

fn set_link(link: Link) {
    publish(|s| {
        s.link = link;
        if link != Link::Ready {
            s.call = None;
        }
    });
}

fn client_id() -> Option<String> {
    crate::setting(CLIENT_ID_KEY).map(|v| v.trim().to_string()).filter(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()))
}

enum End {
    Quit,
    Reload,
    Closed,
    /// Discord не принял ID приложения: ждём нового ID
    BadId,
}

fn run(rx: Receiver<Cmd>) {
    migrate_plaintext();
    let mut next_try = Instant::now();
    let mut last_open: Option<Instant> = None;
    let mut want_auth = false;
    loop {
        // ждём следующей попытки, но команды принимаем
        loop {
            let now = Instant::now();
            if now >= next_try {
                break;
            }
            match rx.recv_timeout(next_try - now) {
                Ok(Cmd::Quit) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(Cmd::Connect) | Ok(Cmd::Reload) => {
                    if matches!(snapshot().link, Link::Denied | Link::AuthFailed(_)) {
                        set_link(Link::NeedAuth);
                    }
                    // нажатие кнопки помним до подключения
                    want_auth |= crate::setting(CLIENT_ID_KEY).is_some();
                    let earliest = last_open.map(|t| t + RECONNECT_GAP).unwrap_or(now);
                    next_try = earliest.max(now);
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => break,
            }
        }
        let Some(id) = client_id() else {
            set_link(Link::Off);
            want_auth = false;
            next_try = Instant::now() + Duration::from_secs(3600);
            continue;
        };
        let Some(mut conn) = Conn::open() else {
            set_link(Link::NoDiscord);
            next_try = Instant::now() + NO_DISCORD_POLL;
            continue;
        };
        last_open = Some(Instant::now());
        publish(|s| {
            s.exe = conn.exe.clone();
            s.path = conn.path.clone();
            s.pid = conn.pid;
        });
        let end = session(&mut conn, &id, &rx, &mut want_auth);
        drop(conn);
        let now = Instant::now();
        match end {
            End::Quit => {
                set_link(Link::Off);
                return;
            }
            End::Reload | End::Closed => {
                if !matches!(snapshot().link, Link::Denied | Link::AuthFailed(_)) {
                    set_link(Link::NoDiscord);
                }
                next_try = last_open.map(|t| t + RECONNECT_GAP).unwrap_or(now).max(now + Duration::from_secs(1));
            }
            End::BadId => {
                set_link(Link::AuthFailed(AuthIssue::InvalidClient));
                next_try = now + Duration::from_secs(3600);
            }
        }
    }
}

fn session(c: &mut Conn, id: &str, rx: &Receiver<Cmd>, want_auth: &mut bool) -> End {
    match c.handshake(id) {
        Ok(()) => {}
        Err(RpcErr::Closed(code, _)) if code == 4000 || code == 4007 => {
            crate::log(&format!("Discord RPC: Discord не принял ID приложения (RPC {code})"));
            return End::BadId;
        }
        Err(e) => {
            crate::log(&format!("Discord RPC: рукопожатие не удалось: {}", e.text()));
            return End::Closed;
        }
    }
    let mut authed = false;
    if let Some(tok) = Token::load(id) {
        let now = unix_secs();
        if tok.expires > now + 60 {
            authed = c.authenticate(&tok.access).is_ok();
        }
        if !authed && !tok.refresh.is_empty() {
            match refresh_token(id, &tok.refresh) {
                Some(t2) => {
                    t2.save(id);
                    authed = c.authenticate(&t2.access).is_ok();
                }
                None => crate::log("Discord RPC: токен не обновился, нужно подключить Discord заново"),
            }
        }
        if !c.alive {
            return End::Closed;
        }
    }
    let mut ready = false;
    loop {
        if !authed {
            if *want_auth {
                *want_auth = false;
                set_link(Link::Waiting);
                match authorize(c, id) {
                    Ok(tok) => {
                        match c.authenticate(&tok.access) {
                            Ok(())=>{tok.save(id);authed=true;}
                            Err(e)=>{set_link(Link::AuthFailed(authenticate_issue(&e)));}
                        }
                    }
                    Err(AuthErr::Failure(issue)) => set_link(Link::AuthFailed(issue)),
                    Err(AuthErr::Io) => return End::Closed,
                }
            } else if !matches!(snapshot().link, Link::Denied | Link::AuthFailed(_) | Link::NeedAuth) {
                set_link(Link::NeedAuth);
            }
        }
        if authed && !ready {
            ready = true;
            c.setup();
            publish(|s| s.link = Link::Ready);
            c.publish_call();
        }
        if c.need_channel {
            c.refresh_channel();
            c.publish_call();
        }
        if !c.alive {
            return End::Closed;
        }
        match rx.recv_timeout(PUMP) {
            Ok(Cmd::Quit) | Err(RecvTimeoutError::Disconnected) => return End::Quit,
            Ok(Cmd::Reload) => {
                if client_id().as_deref() != Some(id) {
                    return End::Reload;
                }
            }
            Ok(Cmd::Connect) => {
                if !authed {
                    *want_auth = true;
                }
            }
            Ok(Cmd::Mute) if ready => {
                let v = !c.self_mute;
                c.set_voice(&format!("{{\"mute\":{v}}}"));
            }
            Ok(Cmd::Deaf) if ready => {
                let v = !c.self_deaf;
                c.set_voice(&format!("{{\"deaf\":{v}}}"));
            }
            Ok(Cmd::Leave) if ready => {
                if let Err(e) = c.request("SELECT_VOICE_CHANNEL", "{\"channel_id\":null}", None, Duration::from_secs(5)) {
                    crate::log(&format!("Discord RPC: выйти из канала не удалось: {}", e.text()));
                }
            }
            Ok(_) | Err(RecvTimeoutError::Timeout) => {}
        }
        if let Err(e) = c.pump() {
            crate::log(&format!("Discord RPC: связь закрыта: {}", e.text()));
            return End::Closed;
        }
    }
}

// ---------------- канал ----------------

#[link(name = "kernel32.dll", kind = "raw-dylib", modifiers = "+verbatim")]
unsafe extern "system" {
    fn PeekNamedPipe(h: *mut c_void, buf: *mut c_void, size: u32, read: *mut u32, avail: *mut u32, left: *mut u32) -> i32;
    fn GetNamedPipeServerProcessId(h: *mut c_void, pid: *mut u32) -> i32;
    #[link_name = "ReadFile"]
    fn PipeRead(h: *mut c_void, buf: *mut u8, len: u32, read: *mut u32, overlapped: *mut c_void) -> i32;
    #[link_name = "WriteFile"]
    fn PipeWrite(h: *mut c_void, buf: *const u8, len: u32, written: *mut u32, overlapped: *mut c_void) -> i32;
}

#[derive(Debug)]
enum RpcErr {
    Io,
    Closed(i64, String),
    Rpc(i64, String),
    Timeout,
}

impl RpcErr {
    fn text(&self) -> String {
        match self {
            RpcErr::Io => "ошибка канала".into(),
            RpcErr::Closed(c, _) => format!("Discord закрыл связь (RPC {c})"),
            RpcErr::Rpc(c, _) => format!("ошибка RPC {c}"),
            RpcErr::Timeout => "нет ответа".into(),
        }
    }
}

struct Conn {
    h: HANDLE,
    pid: u32,
    alive: bool,
    exe: String,
    path: String,
    self_mute: bool,
    self_deaf: bool,
    channel_id: Option<String>,
    call: Option<RpcCall>,
    need_channel: bool,
    guilds: HashMap<String, String>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.h);
        }
    }
}

impl Conn {
    fn open() -> Option<Conn> {
        for i in 0..10 {
            let name: Vec<u16> = format!("\\\\.\\pipe\\discord-ipc-{i}").encode_utf16().chain(Some(0)).collect();
            let h = unsafe {
                CreateFileW(PCWSTR(name.as_ptr()), (GENERIC_READ | GENERIC_WRITE).0, FILE_SHARE_NONE, None, OPEN_EXISTING, FILE_FLAGS_AND_ATTRIBUTES(0), None)
            };
            let Ok(h) = h else { continue };
            if h.is_invalid() {
                continue;
            }
            let mut pid = 0u32;
            let path = if unsafe { GetNamedPipeServerProcessId(h.0, &mut pid) } != 0 { crate::calls::exe_path(pid) } else { String::new() };
            let exe = path.rsplit('\\').next().unwrap_or("").to_lowercase();
            // Unknown/brokered IPC is not evidence of a Discord desktop call.
            if !crate::calls::is_discord_exe(&exe) {
                let _ = unsafe { CloseHandle(h) };
                continue;
            }
            return Some(Conn {
                h,
                pid,
                alive: true,
                exe,
                path,
                self_mute: false,
                self_deaf: false,
                channel_id: None,
                call: None,
                need_channel: false,
                guilds: HashMap::new(),
            });
        }
        None
    }

    fn write_frame(&mut self, op: u32, payload: &str) -> Result<(), RpcErr> {
        let mut buf = Vec::with_capacity(8 + payload.len());
        buf.extend_from_slice(&op.to_le_bytes());
        buf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        buf.extend_from_slice(payload.as_bytes());
        let mut done = 0usize;
        while done < buf.len() {
            let mut n = 0u32;
            let rest = &buf[done..];
            if unsafe { PipeWrite(self.h.0, rest.as_ptr(), rest.len() as u32, &mut n, std::ptr::null_mut()) } == 0 || n == 0 {
                self.alive = false;
                return Err(RpcErr::Io);
            }
            done += n as usize;
        }
        Ok(())
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), RpcErr> {
        let mut done = 0usize;
        while done < buf.len() {
            let mut n = 0u32;
            let rest = &mut buf[done..];
            if unsafe { PipeRead(self.h.0, rest.as_mut_ptr(), rest.len() as u32, &mut n, std::ptr::null_mut()) } == 0 || n == 0 {
                self.alive = false;
                return Err(RpcErr::Io);
            }
            done += n as usize;
        }
        Ok(())
    }

    /// Есть ли в канале готовый кадр (заголовок). Ошибка: канал закрыт.
    fn available(&mut self) -> Result<bool, RpcErr> {
        let mut avail = 0u32;
        if unsafe { PeekNamedPipe(self.h.0, std::ptr::null_mut(), 0, std::ptr::null_mut(), &mut avail, std::ptr::null_mut()) } == 0 {
            self.alive = false;
            return Err(RpcErr::Io);
        }
        Ok(avail >= 8)
    }

    /// Прочитать кадр, ждать не дольше timeout. PING отвечается сам, CLOSE превращается в ошибку.
    fn read_frame(&mut self, timeout: Duration) -> Result<Option<String>, RpcErr> {
        let t0 = Instant::now();
        loop {
            if self.available()? {
                let mut head = [0u8; 8];
                self.read_exact(&mut head)?;
                let op = u32::from_le_bytes([head[0], head[1], head[2], head[3]]);
                let len = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
                if len > 8 * 1024 * 1024 {
                    self.alive = false;
                    return Err(RpcErr::Io);
                }
                let mut body = vec![0u8; len];
                self.read_exact(&mut body)?;
                let text = String::from_utf8_lossy(&body).into_owned();
                match op {
                    OP_PING => {
                        self.write_frame(OP_PONG, &text)?;
                        continue;
                    }
                    OP_CLOSE => {
                        self.alive = false;
                        let v = json::parse(&text).unwrap_or(json::Val::Null);
                        return Err(RpcErr::Closed(v.get("code").num().unwrap_or(0.0) as i64, v.get("message").str().unwrap_or("").to_string()));
                    }
                    OP_FRAME => return Ok(Some(text)),
                    _ => continue,
                }
            }
            if t0.elapsed() >= timeout {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    fn handshake(&mut self, id: &str) -> Result<(), RpcErr> {
        self.write_frame(OP_HANDSHAKE, &format!("{{\"v\":1,\"client_id\":{}}}", json::esc(id)))?;
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(10) {
            let Some(text) = self.read_frame(Duration::from_secs(10))? else { break };
            let v = json::parse(&text).unwrap_or(json::Val::Null);
            if v.get("evt").str() == Some("READY") {
                return Ok(());
            }
            if v.get("evt").str() == Some("ERROR") {
                let d = v.get("data");
                return Err(RpcErr::Rpc(d.get("code").num().unwrap_or(0.0) as i64, d.get("message").str().unwrap_or("").into()));
            }
        }
        Err(RpcErr::Timeout)
    }

    /// Команда с ожиданием ответа (по nonce). События, пришедшие по пути, обрабатываются.
    fn request(&mut self, cmd: &str, args: &str, evt: Option<&str>, timeout: Duration) -> Result<json::Val, RpcErr> {
        let nonce = format!("aq{}", NONCE.fetch_add(1, Ordering::Relaxed));
        let evt = evt.map(json::esc).unwrap_or_else(|| "null".into());
        self.write_frame(OP_FRAME, &format!("{{\"cmd\":{},\"args\":{args},\"evt\":{evt},\"nonce\":{}}}", json::esc(cmd), json::esc(&nonce)))?;
        let t0 = Instant::now();
        loop {
            let left = timeout.saturating_sub(t0.elapsed());
            if left.is_zero() {
                return Err(RpcErr::Timeout);
            }
            let Some(text) = self.read_frame(left)? else { return Err(RpcErr::Timeout) };
            let v = json::parse(&text).unwrap_or(json::Val::Null);
            if v.get("nonce").str() == Some(nonce.as_str()) {
                if v.get("evt").str() == Some("ERROR") {
                    let d = v.get("data");
                    return Err(RpcErr::Rpc(d.get("code").num().unwrap_or(0.0) as i64, d.get("message").str().unwrap_or("").into()));
                }
                return Ok(v.get("data").clone());
            }
            self.on_event(&v);
        }
    }

    fn authenticate(&mut self, token: &str) -> Result<(), RpcErr> {
        let r = self.request("AUTHENTICATE", &format!("{{\"access_token\":{}}}", json::esc(token)), None, Duration::from_secs(10));
        if let Err(e) = &r {
            crate::log(&format!("Discord RPC: AUTHENTICATE не прошёл: {}, {}", e.text(), authenticate_issue(e).label()));
        }
        r.map(|_| ())
    }

    /// Подписки и начальное состояние после входа.
    fn setup(&mut self) {
        for evt in ["VOICE_CHANNEL_SELECT", "VOICE_SETTINGS_UPDATE", "VOICE_CONNECTION_STATUS"] {
            if let Err(e) = self.request("SUBSCRIBE", "{}", Some(evt), Duration::from_secs(5)) {
                crate::log(&format!("Discord RPC: подписка {evt} не удалась: {}", e.text()));
            }
        }
        if let Ok(v) = self.request("GET_VOICE_SETTINGS", "{}", None, Duration::from_secs(5)) {
            self.apply_settings(&v);
        }
        self.refresh_channel();
    }

    fn apply_settings(&mut self, v: &json::Val) {
        if let Some(m) = v.get("mute").bool() {
            self.self_mute = m;
        }
        if let Some(d) = v.get("deaf").bool() {
            self.self_deaf = d;
        }
        if let Some(c) = self.call.as_mut() {
            c.self_mute = self.self_mute;
            c.self_deaf = self.self_deaf;
        }
    }

    fn set_voice(&mut self, args: &str) {
        match self.request("SET_VOICE_SETTINGS", args, None, Duration::from_secs(5)) {
            Ok(v) => {
                self.apply_settings(&v);
                self.publish_call();
            }
            Err(e) => crate::log(&format!("Discord RPC: SET_VOICE_SETTINGS не прошёл: {}", e.text())),
        }
    }

    fn refresh_channel(&mut self) {
        self.need_channel = false;
        let v = match self.request("GET_SELECTED_VOICE_CHANNEL", "{}", None, Duration::from_secs(5)) {
            Ok(v) => v,
            Err(e) => {
                self.channel_id = None;
                self.call = None;
                crate::log(&format!("Discord RPC: GET_SELECTED_VOICE_CHANNEL не прошёл: {}", e.text()));
                return;
            }
        };
        let Some(id) = v.get("id").str().map(str::to_string) else {
            self.channel_id = None;
            self.call = None;
            return;
        };
        let guild_id = v.get("guild_id").str().map(str::to_string);
        let guild = match guild_id {
            Some(g) => match self.guilds.get(&g) {
                Some(name) => name.clone(),
                None => {
                    let name = self
                        .request("GET_GUILD", &format!("{{\"guild_id\":{},\"timeout\":5}}", json::esc(&g)), None, Duration::from_secs(7))
                        .ok()
                        .and_then(|d| d.get("name").str().map(str::to_string))
                        .unwrap_or_default();
                    self.guilds.insert(g, name.clone());
                    name
                }
            },
            None => String::new(),
        };
        let mut name = v.get("name").str().unwrap_or("").to_string();
        if name.is_empty() {
            name = "Личный звонок".into();
        }
        let since = match (&self.call, &self.channel_id) {
            (Some(c), Some(old)) if *old == id => c.since,
            _ => Instant::now(),
        };
        self.channel_id = Some(id.clone());
        self.call = Some(RpcCall { channel_id: id, channel: name, guild, self_mute: self.self_mute, self_deaf: self.self_deaf, since });
    }

    fn on_event(&mut self, v: &json::Val) {
        if v.get("cmd").str() != Some("DISPATCH") {
            return;
        }
        let d = v.get("data");
        match v.get("evt").str() {
            Some("VOICE_CHANNEL_SELECT") => {
                if d.get("channel_id").str().is_none() {
                    self.channel_id = None;
                    self.call = None;
                    self.need_channel = false;
                    self.publish_call();
                } else {
                    self.need_channel = true;
                }
            }
            Some("VOICE_SETTINGS_UPDATE") => {
                self.apply_settings(d);
                self.publish_call();
            }
            Some("VOICE_CONNECTION_STATUS") => {
                // Do not credit disconnected intervals or merge two channels.
                match d.get("state").str() {
                    Some("DISCONNECTED") => {
                        self.call = None;
                        self.channel_id = None;
                        self.need_channel = false;
                        self.publish_call();
                    }
                    Some("VOICE_CONNECTED") if self.call.is_none() => self.need_channel = true,
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn publish_call(&self) {
        let call = self.call.clone();
        publish(|s| {
            if s.link == Link::Ready {
                s.call = call;
            }
        });
    }

    /// Разобрать пришедшие события, не блокируя.
    fn pump(&mut self) -> Result<(), RpcErr> {
        while let Some(text) = self.read_frame(Duration::ZERO)? {
            let v = json::parse(&text).unwrap_or(json::Val::Null);
            self.on_event(&v);
        }
        Ok(())
    }
}

// ---------------- авторизация ----------------

enum AuthErr {
    Failure(AuthIssue),
    Io,
}

const DEFAULT_REDIRECT: &str = "http://localhost";

/// OAuth redirect must be supplied exactly as registered. Plain HTTP is only
/// accepted on a loopback host; no fragment, userinfo, control or whitespace.
fn validated_redirect(configured: Option<&str>) -> Result<String, AuthIssue> {
    let uri = configured.unwrap_or(DEFAULT_REDIRECT).trim();
    let uri = if uri.is_empty() { DEFAULT_REDIRECT } else { uri };
    let invalid = AuthIssue::InvalidRedirectSetting;
    if uri.chars().any(|c| c.is_control() || c.is_whitespace() || c == '\\' || c == '#') || !uri.is_ascii() {
        return Err(invalid);
    }
    let (scheme, tail) = uri.split_once("://").ok_or(invalid)?;
    let authority = tail.split(['/', '?']).next().ok_or(invalid)?;
    if authority.is_empty() || authority.contains('@') { return Err(invalid); }
    let (host, port) = if let Some(after) = authority.strip_prefix('[') {
        let (host, rest) = after.split_once(']').ok_or(invalid)?;
        if rest.is_empty() { (host, None) } else { (host, Some(rest.strip_prefix(':').ok_or(invalid)?)) }
    } else {
        match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        }
    };
    if host.is_empty() || port.is_some_and(|p| !p.bytes().all(|b| b.is_ascii_digit()) || p.parse::<u16>().ok().filter(|n| *n > 0).is_none()) { return Err(invalid); }
    let loopback = host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1";
    let host_ok = if authority.starts_with('[') {
        host.parse::<std::net::Ipv6Addr>().is_ok()
    } else {
        host.split('.').all(|label| !label.is_empty() && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !label.starts_with('-') && !label.ends_with('-'))
    };
    if !host_ok || (!(scheme == "https") && !(scheme == "http" && loopback)) { return Err(invalid); }
    Ok(uri.to_string())
}

/// Display and clipboard operations must never turn a returned callback URL
/// (which can carry an authorization code or tokens) into a stored setting.
/// A registered URI's scheme, host, port and path are preserved byte-for-byte.
/// Queries are deliberately not accepted in this UI: their content may be
/// sensitive, and AquaShell needs only the configured desktop callback path.
fn redirect_for_ui(configured: Option<&str>) -> Result<String,AuthIssue> {
    let uri=validated_redirect(configured)?;
    if uri.len()>2048 || uri.contains('?'){return Err(AuthIssue::InvalidRedirectSetting)}
    Ok(uri)
}

/// Exact configured value, or the default. Do not display malformed or
/// potentially credential-bearing clipboard/configuration strings.
pub fn redirect_uri_display() -> String {
    redirect_for_ui(crate::setting(REDIRECT_KEY).as_deref())
        .unwrap_or_else(|_|"Неверный или небезопасный Redirect URI".into())
}

pub fn set_redirect_uri(value:&str)->bool {
    if value.trim().is_empty(){return false}
    let Ok(uri)=redirect_for_ui(Some(value)) else {return false};
    // update_setting is atomic, returns its real result; no OAuth connect or
    // reload, because Reload may request authorization while reconnecting.
    if crate::update_setting(REDIRECT_KEY,&uri, |_| true).is_err(){return false}
    if crate::setting(REDIRECT_KEY).as_deref()!=Some(uri.as_str()){return false}
    crate::settings_changed();
    true
}

pub fn paste_redirect_uri()->bool {
    clipboard_text().is_some_and(|text|set_redirect_uri(&text))
}

pub fn copy_redirect_uri()->bool {
    redirect_for_ui(crate::setting(REDIRECT_KEY).as_deref()).is_ok_and(|uri|write_clipboard_text(&uri))
}

fn classify_oauth_error(msg: &str) -> AuthIssue {
    // Limit untrusted input before parsing. No server string, URL, credential,
    // or OAuth code is used as a log line or displayed to the user.
    let low: String=msg.chars().take(4096).collect::<String>().to_ascii_lowercase();
    let has=|words:&[&str]|words.iter().any(|word|low.contains(*word));
    if has(&["user denied","user rejected","user cancelled","user canceled","cancelled by user","canceled by user"]) {
        return AuthIssue::Cancelled;
    }
    if has(&["invalid_scope","approved partner","rpc permission","approved tester","not on the tester","scope_not_approved"])
        || low.contains("scope")&&has(&["invalid","not allowed","not approved","unauthorized","not authorized","permission"]) {
        return AuthIssue::ScopeNotApproved;
    }
    if has(&["invalid_client_type","invalid application type","unsupported application type","public client required",
        "must be a public client","not a public client","application type is not allowed","client type is not allowed"]) {
        return AuthIssue::InvalidApplicationType;
    }
    let redirect=has(&["redirect_uri","redirect uri","redirect url"]);
    if redirect && low.contains("rpc")&&has(&["cannot be used","not allowed","not supported","is forbidden"]) {
        return AuthIssue::RedirectNotAllowedInRpc;
    }
    if redirect&&has(&["missing","required","not provided","not specified"]) {return AuthIssue::MissingRedirect;}
    if redirect&&has(&["mismatch","not registered","unregistered","does not match","did not match"]) {return AuthIssue::UnregisteredRedirect;}
    if redirect&&has(&["malformed","invalid url","invalid scheme","invalid uri format","invalid redirect url","invalid redirect uri format","invalid redirect uri syntax"]) {
        return AuthIssue::InvalidRedirectUrl;
    }
    if redirect{return AuthIssue::RedirectRejected;}
    if has(&["access_denied","access denied"]){return AuthIssue::AccessDenied;}
    if has(&["cancel","closed by user"]){return AuthIssue::Cancelled;}
    if has(&["invalid_client","invalid client"]){return AuthIssue::InvalidClient;}
    if has(&["invalid origin","origin is not allowed"]){return AuthIssue::InvalidOrigin;}
    AuthIssue::Other
}

fn authenticate_issue(err:&RpcErr)->AuthIssue {
    match err {
        RpcErr::Rpc(code,msg)=>{
            let issue=classify_rpc_authorize_error(*code,msg);
            if issue==AuthIssue::Other{AuthIssue::TokenExchange}else{issue}
        }
        RpcErr::Closed(4000,_)=>AuthIssue::InvalidClient,
        RpcErr::Closed(4001,_)=>AuthIssue::InvalidOrigin,
        RpcErr::Closed(_,_)|RpcErr::Io=>AuthIssue::Network,
        RpcErr::Timeout=>AuthIssue::TimedOut,
    }
}

fn classify_rpc_authorize_error(code:i64,msg:&str)->AuthIssue {
    let issue=classify_oauth_error(msg);
    if issue!=AuthIssue::Other{return issue}
    // Official Discord RPC errors: permissions, invalid client ID, origin, token.
    // 5000 is only a generic OAuth error, not evidence of a particular cause.
    match code {
        4006=>AuthIssue::ScopeNotApproved,
        4007=>AuthIssue::InvalidClient,
        4008=>AuthIssue::InvalidOrigin,
        4009=>AuthIssue::TokenExchange,
        _=>AuthIssue::Other,
    }
}
/// Discord local RPC AUTHORIZE does not accept a redirect_uri argument.
/// Its documented argument structure contains response_type, scopes and PKCE.
/// The selected URI is instead used without normalization in the HTTP exchange.
/// https://github.com/discord/discord-api-docs/blob/main/developers/topics/rpc.mdx#authorize
fn authorization_args(id: &str, scopes: &[&str], challenge: &str) -> String {
    let list = scopes.iter().map(|s| json::esc(s)).collect::<Vec<_>>().join(",");
    format!("{{\"client_id\":{},\"scopes\":[{list}],\"response_type\":\"code\",\"code_challenge\":{},\"code_challenge_method\":\"S256\"}}",
        json::esc(id), json::esc(challenge))
}

fn authorize(c: &mut Conn, id: &str) -> Result<Token, AuthErr> {
    // Snapshot once: a settings change during consent cannot change the URI
    // or verifier sent for this authorization code.
    let redirect = validated_redirect(crate::setting(REDIRECT_KEY).as_deref()).map_err(AuthErr::Failure)?;
    let scopes = ["rpc","rpc.voice.read","rpc.voice.write"];
    let verifier = b64url(&random_bytes(32));
    let challenge = b64url(&sha256(verifier.as_bytes()));
    let args = authorization_args(id, &scopes, &challenge);
    // One explicit authorization request. Do not try another redirect or
    // another scope set after Discord/user refuses access.
    match c.request("AUTHORIZE", &args, None, Duration::from_secs(180)) {
        Ok(d) => {
            let Some(code) = d.get("code").str().filter(|v| !v.is_empty()) else {
                crate::log("Discord RPC: AUTHORIZE без кода");
                return Err(AuthErr::Failure(AuthIssue::Other));
            };
            exchange_code(id, code, &verifier, &redirect).map_err(AuthErr::Failure)
        }
        Err(RpcErr::Rpc(code, msg)) => {
            let issue = classify_rpc_authorize_error(code,&msg);
            crate::log(&format!("Discord RPC: AUTHORIZE ({code}): {}", issue.label()));
            Err(AuthErr::Failure(issue))
        }
        Err(RpcErr::Timeout) => {
            crate::log("Discord RPC: окно подтверждения не дождалось ответа");
            Err(AuthErr::Failure(AuthIssue::TimedOut))
        }
        Err(_) => Err(AuthErr::Io),
    }
}
struct Token {
    access: String,
    refresh: String,
    /// unix-секунды
    expires: u64,
}

fn token_path() -> String {
    let dir = std::env::var("LOCALAPPDATA").map(|d| format!("{d}\\AquaShell")).unwrap_or_else(|_| ".".into());
    let _ = std::fs::create_dir_all(&dir);
    format!("{dir}\\discord_token.txt")
}

/// Read encrypted tokens or migrate a legacy plaintext file atomically.
/// Fail closed if DPAPI or migration fails; do not remove the previous file.
fn read_token_file_at(path: &std::path::Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    if raw.trim().is_empty() { return None; }
    if dpapi::is_protected(&raw) {
        return dpapi::unprotect(&raw);
    }
    if !write_token_file_at(path, &raw) {
        return None;
    }
    Some(raw)
}

fn read_token_file() -> Option<String> {
    read_token_file_at(std::path::Path::new(&token_path()))
}

fn write_token_file_at(path: &std::path::Path, body: &str) -> bool {
    let Some(sealed) = dpapi::protect(body) else { return false; };
    crate::atomic_file::replace(path, format!("{sealed}\n").as_bytes()).is_ok()
}

fn write_token_file(body: &str) -> bool {
    let written = write_token_file_at(std::path::Path::new(&token_path()), body);
    if !written { crate::log("Discord RPC: токен не сохранён (DPAPI/запись)"); }
    written
}

/// При запуске: открытые секреты из старых версий сразу шифруем, даже если Discord не запущен.
fn migrate_plaintext() {
    let _ = read_token_file();
    let _ = secret();
}

impl Token {
    fn load(id: &str) -> Option<Token> {
        let text = read_token_file()?;
        let get = |k: &str| text.lines().find_map(|l| l.split_once('=').filter(|(kk, _)| kk.trim() == k).map(|(_, v)| v.trim().to_string()));
        if get("client").as_deref() != Some(id) {
            return None;
        }
        Some(Token { access: get("access")?, refresh: get("refresh").unwrap_or_default(), expires: get("expires").and_then(|v| v.parse().ok()).unwrap_or(0) })
    }

    fn save(&self, id: &str) {
        let body = format!("client={id}\naccess={}\nrefresh={}\nexpires={}\n", self.access, self.refresh, self.expires);
        write_token_file(&body);
    }

    fn from_response(v: &json::Val) -> Option<Token> {
        let access = v.get("access_token").str()?.to_string();
        let refresh = v.get("refresh_token").str().unwrap_or("").to_string();
        let expires = unix_secs() + v.get("expires_in").num().unwrap_or(604800.0).max(60.0) as u64;
        Some(Token { access, refresh, expires })
    }
}

fn unix_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn secret() -> Option<String> {
    let raw = crate::setting(SECRET_KEY).map(|v| v.trim().to_string()).filter(|v| !v.is_empty())?;
    if dpapi::is_protected(&raw) {
        let plain = dpapi::unprotect(&raw).filter(|v| !v.trim().is_empty());
        if plain.is_none() {
            crate::log("Discord RPC: secret не расшифровался, задайте его заново");
        }
        return plain.map(|v| v.trim().to_string());
    }
    let sealed = dpapi::protect(&raw)?;
    let saved = crate::update_setting(SECRET_KEY, &sealed, |text| crate::setting_in(text, SECRET_KEY) == Some(raw.as_str()));
    if !matches!(saved, Ok(true)) {
        // Setting changed or could not be saved: never use the plaintext snapshot.
        return None;
    }
    crate::log("Discord RPC: прежний secret зашифрован DPAPI");
    Some(raw)
}

#[cfg(test)]
fn redact(mut text: String, secrets: &[&str]) -> String {
    for s in secrets.iter().map(|s| s.trim()).filter(|s| s.len() >= 4) {
        text = text.replace(s, "***");
    }
    text
}

/// Секреты Discord на диске: DPAPI текущего пользователя Windows (CryptProtectData без окон),
/// в тексте «dpapi1:<hex>». Расшифровать может только эта учётная запись на этом ПК.
pub(crate) mod dpapi {
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB};

    pub const PREFIX: &str = "dpapi1:";
    /// Своя дополнительная энтропия: блок AquaShell не подходит для чужих вызовов DPAPI «как есть».
    const ENTROPY: &[u8] = b"AquaShell.discord.v1";

    pub fn is_protected(text: &str) -> bool {
        text.trim_start().starts_with(PREFIX)
    }

    fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 }
    }

    /// Забрать результат DPAPI, затереть его и освободить (LocalFree).
    unsafe fn take(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        if out.pbData.is_null() {
            return Vec::new();
        }
        let bytes = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        std::ptr::write_bytes(out.pbData, 0, out.cbData as usize);
        let _ = LocalFree(Some(HLOCAL(out.pbData.cast())));
        bytes
    }

    pub fn protect(plain: &str) -> Option<String> {
        let input = blob(plain.as_bytes());
        let entropy = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB::default();
        unsafe {
            CryptProtectData(&input, PCWSTR::null(), Some(&entropy as *const _), None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out).ok()?;
            let sealed = take(out);
            Some(format!("{PREFIX}{}", sealed.iter().map(|b| format!("{b:02x}")).collect::<String>()))
        }
    }

    pub fn unprotect(text: &str) -> Option<String> {
        let hex = text.trim().strip_prefix(PREFIX)?;
        if hex.len() % 2 != 0 || !hex.is_ascii() {
            return None;
        }
        let data = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok()).collect::<Option<Vec<u8>>>()?;
        let input = blob(&data);
        let entropy = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB::default();
        unsafe {
            CryptUnprotectData(&input, None, Some(&entropy as *const _), None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out).ok()?;
            let mut plain = take(out);
            let text = String::from_utf8(plain.clone()).ok();
            plain.fill(0);
            text
        }
    }
}

fn exchange_form(id: &str, code: &str, verifier: &str, redirect: &str) -> Vec<(&'static str, String)> {
    vec![("grant_type", "authorization_code".to_string()), ("code", code.to_string()), ("redirect_uri", redirect.to_string()),
        ("client_id", id.to_string()), ("code_verifier", verifier.to_string())]
}

fn exchange_code(id: &str, code: &str, verifier: &str, redirect: &str) -> Result<Token, AuthIssue> {
    let mut form = exchange_form(id, code, verifier, redirect);
    if let Some(s) = secret() {
        form.push(("client_secret", s));
    }
    token_request(&form, "обмен кода")
}

fn refresh_token(id: &str, refresh: &str) -> Option<Token> {
    let mut form = vec![("grant_type", "refresh_token".to_string()), ("refresh_token", refresh.to_string()), ("client_id", id.to_string())];
    if let Some(s) = secret() {
        form.push(("client_secret", s));
    }
    token_request(&form, "обновление токена").ok()
}

fn token_request(form: &[(&str, String)], what: &str) -> Result<Token, AuthIssue> {
    let body = form.iter().map(|(k, v)| format!("{k}={}", form_enc(v))).collect::<Vec<_>>().join("&");
    let (status, text) = http::post_form("discord.com", "/api/oauth2/token", &body)
        .ok_or_else(|| {
            crate::log(&format!("Discord RPC: {what}: discord.com недоступен"));
            AuthIssue::Network
        })?;
    let v = json::parse(&text).unwrap_or(json::Val::Null);
    if status != 200 {
        let reason = format!("{} {}", v.get("error").str().unwrap_or(""), v.get("error_description").str().unwrap_or(""));
        let issue = classify_oauth_error(&reason);
        let issue = if issue == AuthIssue::Other { AuthIssue::TokenExchange } else { issue };
        // Log only a fixed classification, never server-supplied strings or secrets.
        crate::log(&format!("Discord RPC: {what}: HTTP {status}, {}", issue.label()));
        return Err(issue);
    }
    Token::from_response(&v).ok_or(AuthIssue::TokenExchange)
}

fn form_enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

// ---------------- HTTP (WinHTTP) ----------------

mod http {
    use std::ffi::c_void;

    #[link(name = "winhttp.dll", kind = "raw-dylib", modifiers = "+verbatim")]
    unsafe extern "system" {
        fn WinHttpOpen(agent: *const u16, access: u32, proxy: *const u16, bypass: *const u16, flags: u32) -> *mut c_void;
        fn WinHttpConnect(session: *mut c_void, server: *const u16, port: u16, reserved: u32) -> *mut c_void;
        fn WinHttpOpenRequest(connect: *mut c_void, verb: *const u16, object: *const u16, version: *const u16, referrer: *const u16, accept: *const *const u16, flags: u32) -> *mut c_void;
        fn WinHttpSendRequest(req: *mut c_void, headers: *const u16, headers_len: u32, optional: *const c_void, optional_len: u32, total: u32, ctx: usize) -> i32;
        fn WinHttpReceiveResponse(req: *mut c_void, reserved: *mut c_void) -> i32;
        fn WinHttpQueryHeaders(req: *mut c_void, level: u32, name: *const u16, buf: *mut c_void, len: *mut u32, index: *mut u32) -> i32;
        fn WinHttpQueryDataAvailable(req: *mut c_void, n: *mut u32) -> i32;
        fn WinHttpReadData(req: *mut c_void, buf: *mut c_void, len: u32, read: *mut u32) -> i32;
        fn WinHttpSetTimeouts(h: *mut c_void, resolve: i32, connect: i32, send: i32, recv: i32) -> i32;
        fn WinHttpCloseHandle(h: *mut c_void) -> i32;
    }

    const ACCESS_NO_PROXY: u32 = 1;
    const ACCESS_NAMED_PROXY: u32 = 3;
    const ACCESS_AUTOMATIC_PROXY: u32 = 4;
    const FLAG_SECURE: u32 = 0x0080_0000;
    const QUERY_STATUS_CODE: u32 = 19;
    const QUERY_FLAG_NUMBER: u32 = 0x2000_0000;

    fn wz(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    struct H(*mut c_void);
    impl Drop for H {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { WinHttpCloseHandle(self.0) };
            }
        }
    }

    /// POST application/x-www-form-urlencoded по HTTPS. (код ответа, тело) или None, если сервер недоступен.
    /// Порядок: прокси из discord_http_proxy, системный прокси, напрямую.
    pub fn post_form(host: &str, path: &str, body: &str) -> Option<(u32, String)> {
        let mut ways: Vec<(u32, Option<String>)> = Vec::new();
        if let Some(p) = crate::setting(super::PROXY_KEY).map(|v| v.trim().trim_start_matches("http://").trim_end_matches('/').to_string()).filter(|v| !v.is_empty()) {
            ways.push((ACCESS_NAMED_PROXY, Some(p)));
        }
        ways.push((ACCESS_AUTOMATIC_PROXY, None));
        ways.push((ACCESS_NO_PROXY, None));
        ways.into_iter().find_map(|(access, proxy)| try_post(access, proxy.as_deref(), host, path, body))
    }

    fn try_post(access: u32, proxy: Option<&str>, host: &str, path: &str, body: &str) -> Option<(u32, String)> {
        unsafe {
            let agent = wz("AquaShell");
            let proxy_w = proxy.map(wz);
            let session = H(WinHttpOpen(agent.as_ptr(), access, proxy_w.as_ref().map(|p| p.as_ptr()).unwrap_or(std::ptr::null()), std::ptr::null(), 0));
            if session.0.is_null() {
                return None;
            }
            WinHttpSetTimeouts(session.0, 5000, 8000, 8000, 10000);
            let host_w = wz(host);
            let conn = H(WinHttpConnect(session.0, host_w.as_ptr(), 443, 0));
            if conn.0.is_null() {
                return None;
            }
            let verb = wz("POST");
            let obj = wz(path);
            let req = H(WinHttpOpenRequest(conn.0, verb.as_ptr(), obj.as_ptr(), std::ptr::null(), std::ptr::null(), std::ptr::null(), FLAG_SECURE));
            if req.0.is_null() {
                return None;
            }
            let headers = wz("Content-Type: application/x-www-form-urlencoded\r\nAccept: application/json\r\n");
            let b = body.as_bytes();
            if WinHttpSendRequest(req.0, headers.as_ptr(), u32::MAX, b.as_ptr() as *const c_void, b.len() as u32, b.len() as u32, 0) == 0 {
                return None;
            }
            if WinHttpReceiveResponse(req.0, std::ptr::null_mut()) == 0 {
                return None;
            }
            let mut status = 0u32;
            let mut len = 4u32;
            WinHttpQueryHeaders(req.0, QUERY_STATUS_CODE | QUERY_FLAG_NUMBER, std::ptr::null(), &mut status as *mut u32 as *mut c_void, &mut len, std::ptr::null_mut());
            let mut out = Vec::new();
            loop {
                let mut n = 0u32;
                if WinHttpQueryDataAvailable(req.0, &mut n) == 0 || n == 0 || out.len() > 1024 * 1024 {
                    break;
                }
                let mut chunk = vec![0u8; n as usize];
                let mut read = 0u32;
                if WinHttpReadData(req.0, chunk.as_mut_ptr() as *mut c_void, n, &mut read) == 0 || read == 0 {
                    break;
                }
                out.extend_from_slice(&chunk[..read as usize]);
            }
            Some((status, String::from_utf8_lossy(&out).into_owned()))
        }
    }
}

// ---------------- буфер обмена (строка «ID приложения» в настройках) ----------------

#[link(name = "user32.dll", kind = "raw-dylib", modifiers = "+verbatim")]
unsafe extern "system" {
    fn OpenClipboard(hwnd: *mut c_void) -> i32;
    fn CloseClipboard() -> i32;
    fn GetClipboardData(format: u32) -> *mut c_void;
    fn EmptyClipboard() -> i32;
    fn SetClipboardData(format:u32, handle:*mut c_void) -> *mut c_void;
    fn GetActiveWindow() -> *mut c_void;
}

#[link(name = "kernel32.dll", kind = "raw-dylib", modifiers = "+verbatim")]
unsafe extern "system" {
    fn GlobalLock(h: *mut c_void) -> *mut c_void;
    fn GlobalUnlock(h: *mut c_void) -> i32;
    fn GlobalSize(h:*mut c_void)->usize;
    fn GlobalAlloc(flags:u32,bytes:usize)->*mut c_void;
    fn GlobalFree(h:*mut c_void)->*mut c_void;
}

/// Текст из буфера обмена (CF_UNICODETEXT).
pub fn clipboard_text() -> Option<String> {
    const CF_UNICODETEXT: u32 = 13;
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {return None;}
        let h=GetClipboardData(CF_UNICODETEXT);
        let mut out=None;
        if !h.is_null() {
            // Validate actual allocated size, then bound scan; reject truncation
            // and unterminated UTF16 instead of reading outside clipboard memory.
            let bytes=GlobalSize(h);
            let n=(bytes/2).min(4097);
            if n>0 {
                let p=GlobalLock(h) as *const u16;
                if !p.is_null() {
                    let span=std::slice::from_raw_parts(p,n);
                    if let Some(end)=span.iter().position(|u|*u==0) {
                        out=String::from_utf16(&span[..end]).ok();
                    }
                    GlobalUnlock(h);
                }
            }
        }
        CloseClipboard();
        out
    }
}

fn write_clipboard_text(text:&str)->bool {
    const CF_UNICODETEXT:u32=13;
    const GMEM_MOVEABLE:u32=2;
    let utf16:Vec<u16>=text.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let owner=GetActiveWindow();
        if owner.is_null(){return false}
        let block=GlobalAlloc(GMEM_MOVEABLE,utf16.len()*2);
        if block.is_null(){return false}
        let p=GlobalLock(block) as *mut u16;
        if p.is_null(){GlobalFree(block);return false}
        std::ptr::copy_nonoverlapping(utf16.as_ptr(),p,utf16.len());
        GlobalUnlock(block);
        if OpenClipboard(owner)==0{GlobalFree(block);return false}
        let ok=EmptyClipboard()!=0 && !SetClipboardData(CF_UNICODETEXT,block).is_null();
        CloseClipboard();
        // Windows owns the movable allocation only after a successful transfer.
        if !ok{GlobalFree(block);}
        ok
    }
}
/// Вытащить ID приложения (17-20 цифр) из текста, например из ссылки Developer Portal.
pub fn parse_client_id(text: &str) -> Option<String> {
    text.split(|c: char| !c.is_ascii_digit()).find(|s| (17..=20).contains(&s.len())).map(str::to_string)
}

// ---------------- PKCE: SHA-256, base64url, случайные байты ----------------

#[link(name = "bcrypt.dll", kind = "raw-dylib", modifiers = "+verbatim")]
unsafe extern "system" {
    fn BCryptGenRandom(alg: *mut c_void, buf: *mut u8, len: u32, flags: u32) -> i32;
}

fn random_bytes(n: usize) -> Vec<u8> {
    let mut v = vec![0u8; n];
    // BCRYPT_USE_SYSTEM_PREFERRED_RNG = 2
    let ok = unsafe { BCryptGenRandom(std::ptr::null_mut(), v.as_mut_ptr(), n as u32, 2) } == 0;
    if !ok {
        // запасной вариант: время, адреса и счётчик через SHA-256
        let seed = format!("{:?}{:p}{}", SystemTime::now(), &v, NONCE.fetch_add(1, Ordering::Relaxed));
        let h = sha256(seed.as_bytes());
        for (i, b) in v.iter_mut().enumerate() {
            *b = h[i % 32];
        }
    }
    v
}

pub(crate) fn b64url(data: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        let chars = chunk.len() + 1;
        for i in 0..chars {
            out.push(A[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

pub(crate) fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = data.to_vec();
    let bits = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_be_bytes());
    for block in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([block[4 * i], block[4 * i + 1], block[4 * i + 2], block[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 32];
    for (i, v) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

// ---------------- маленький JSON (serde_json в зависимостях нет) ----------------

pub mod json {
    #[derive(Clone, Debug, PartialEq)]
    pub enum Val {
        Null,
        Bool(bool),
        Num(f64),
        Str(String),
        Arr(Vec<Val>),
        Obj(Vec<(String, Val)>),
    }

    static NULL: Val = Val::Null;

    impl Val {
        pub fn get(&self, k: &str) -> &Val {
            match self {
                Val::Obj(v) => v.iter().find(|(kk, _)| kk == k).map(|(_, v)| v).unwrap_or(&NULL),
                _ => &NULL,
            }
        }
        pub fn str(&self) -> Option<&str> {
            match self {
                Val::Str(s) => Some(s),
                _ => None,
            }
        }
        pub fn bool(&self) -> Option<bool> {
            match self {
                Val::Bool(b) => Some(*b),
                _ => None,
            }
        }
        pub fn num(&self) -> Option<f64> {
            match self {
                Val::Num(n) => Some(*n),
                _ => None,
            }
        }
    }

    pub fn parse(s: &str) -> Option<Val> {
        let mut p = P { b: s.as_bytes(), i: 0 };
        let v = p.val(0)?;
        p.ws();
        (p.i == p.b.len()).then_some(v)
    }

    /// Строка в кавычках с экранированием.
    pub fn esc(s: &str) -> String {
        let mut o = String::with_capacity(s.len() + 2);
        o.push('"');
        for c in s.chars() {
            match c {
                '"' => o.push_str("\\\""),
                '\\' => o.push_str("\\\\"),
                '\n' => o.push_str("\\n"),
                '\r' => o.push_str("\\r"),
                '\t' => o.push_str("\\t"),
                c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
                c => o.push(c),
            }
        }
        o.push('"');
        o
    }

    struct P<'a> {
        b: &'a [u8],
        i: usize,
    }

    impl P<'_> {
        fn ws(&mut self) {
            while self.i < self.b.len() && matches!(self.b[self.i], b' ' | b'\t' | b'\n' | b'\r') {
                self.i += 1;
            }
        }
        fn eat(&mut self, lit: &[u8]) -> bool {
            if self.b[self.i..].starts_with(lit) {
                self.i += lit.len();
                true
            } else {
                false
            }
        }
        fn val(&mut self, depth: u32) -> Option<Val> {
            if depth > 64 {
                return None;
            }
            self.ws();
            match *self.b.get(self.i)? {
                b'n' => self.eat(b"null").then_some(Val::Null),
                b't' => self.eat(b"true").then_some(Val::Bool(true)),
                b'f' => self.eat(b"false").then_some(Val::Bool(false)),
                b'"' => self.string().map(Val::Str),
                b'[' => {
                    self.i += 1;
                    let mut v = Vec::new();
                    self.ws();
                    if self.eat(b"]") {
                        return Some(Val::Arr(v));
                    }
                    loop {
                        v.push(self.val(depth + 1)?);
                        self.ws();
                        if self.eat(b",") {
                            continue;
                        }
                        return self.eat(b"]").then_some(Val::Arr(v));
                    }
                }
                b'{' => {
                    self.i += 1;
                    let mut v = Vec::new();
                    self.ws();
                    if self.eat(b"}") {
                        return Some(Val::Obj(v));
                    }
                    loop {
                        self.ws();
                        let k = self.string()?;
                        self.ws();
                        if !self.eat(b":") {
                            return None;
                        }
                        v.push((k, self.val(depth + 1)?));
                        self.ws();
                        if self.eat(b",") {
                            continue;
                        }
                        return self.eat(b"}").then_some(Val::Obj(v));
                    }
                }
                _ => self.number(),
            }
        }
        fn number(&mut self) -> Option<Val> {
            let st = self.i;
            while self.i < self.b.len() && matches!(self.b[self.i], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
                self.i += 1;
            }
            std::str::from_utf8(&self.b[st..self.i]).ok()?.parse::<f64>().ok().map(Val::Num)
        }
        fn hex4(&mut self) -> Option<u32> {
            let s = std::str::from_utf8(self.b.get(self.i..self.i + 4)?).ok()?;
            self.i += 4;
            u32::from_str_radix(s, 16).ok()
        }
        fn string(&mut self) -> Option<String> {
            if !self.eat(b"\"") {
                return None;
            }
            let mut out: Vec<u8> = Vec::new();
            loop {
                let c = *self.b.get(self.i)?;
                self.i += 1;
                match c {
                    b'"' => return String::from_utf8(out).ok(),
                    b'\\' => {
                        let e = *self.b.get(self.i)?;
                        self.i += 1;
                        let ch = match e {
                            b'"' => '"',
                            b'\\' => '\\',
                            b'/' => '/',
                            b'b' => '\u{8}',
                            b'f' => '\u{c}',
                            b'n' => '\n',
                            b'r' => '\r',
                            b't' => '\t',
                            b'u' => {
                                let mut u = self.hex4()?;
                                if (0xD800..0xDC00).contains(&u) && self.eat(b"\\u") {
                                    let lo = self.hex4()?;
                                    u = 0x10000 + ((u - 0xD800) << 10) + (lo.wrapping_sub(0xDC00) & 0x3FF);
                                }
                                char::from_u32(u).unwrap_or('\u{FFFD}')
                            }
                            _ => return None,
                        };
                        let mut buf = [0u8; 4];
                        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    }
                    c => out.push(c),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_known() {
        let h = sha256(b"abc");
        assert_eq!(h[0], 0xba);
        assert_eq!(h[31], 0xad);
        // RFC 7636, приложение B
        assert_eq!(b64url(&sha256(b"dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk")), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn json_roundtrip() {
        let v = json::parse(r#"{"cmd":"DISPATCH","data":{"channel_id":null,"mute":true,"n":1.5,"s":"a\"b\u0434"},"arr":[1,2]}"#).unwrap();
        assert_eq!(v.get("cmd").str(), Some("DISPATCH"));
        assert!(v.get("data").get("channel_id").str().is_none());
        assert_eq!(v.get("data").get("mute").bool(), Some(true));
        assert_eq!(v.get("data").get("s").str(), Some("a\"bд"));
        assert_eq!(json::esc("a\"\\\n"), "\"a\\\"\\\\\\n\"");
    }

    #[test]
    fn qa27_discord_redirect_and_pkce_are_shared() {
        let redirect = validated_redirect(Some(" http://localhost:4567/callback ")).unwrap();
        assert_eq!(redirect, "http://localhost:4567/callback");
        assert_eq!(validated_redirect(None).unwrap(), "http://localhost");
        assert_eq!(validated_redirect(Some("https://example.test/return")).unwrap(), "https://example.test/return");
        for bad in ["http://example.test", "https://", "https://user@localhost", "http://localhost:0", "http://localhost:99999", "http://localhost.evil.test", "https://example.test/#bad", "https://example.test/hi there"] {
            assert_eq!(validated_redirect(Some(bad)), Err(AuthIssue::InvalidRedirectSetting), "{bad}");
        }
        let args = json::parse(&authorization_args("123", &["rpc", "rpc.voice.read"], "test-challenge")).unwrap();
        let form = exchange_form("123", "test-code", "test-verifier", &redirect);
        assert!(args.get("redirect_uri").str().is_none());
        assert_eq!(args.get("response_type").str(),Some("code"));
        assert_eq!(form.iter().find(|(k, _)| *k == "redirect_uri").map(|(_, v)| v.as_str()), Some(redirect.as_str()));
        assert_eq!(args.get("code_challenge_method").str(), Some("S256"));
        assert_eq!(form.iter().find(|(k, _)| *k == "code_verifier").map(|(_, v)| v.as_str()), Some("test-verifier"));
    }

    #[test]
    fn qa28_discord_redirect_exact_and_safe_for_clipboard() {
        for uri in ["http://localhost","http://localhost/","http://127.0.0.1:8765/callback","https://example.test/Return%20Path"]{
            assert_eq!(redirect_for_ui(Some(uri)).unwrap(),uri);
            let form=exchange_form("123","synthetic-code","synthetic-verifier",uri);
            assert_eq!(form.iter().find(|(k,_)|*k=="redirect_uri").map(|(_,v)|v.as_str()),Some(uri));
        }
        assert_eq!(redirect_for_ui(None).unwrap(),DEFAULT_REDIRECT);
        assert!(redirect_for_ui(Some("http://localhost/?code=synthetic")).is_err());
        assert!(redirect_for_ui(Some("http://localhost/#access_token=synthetic")).is_err());
        assert!(redirect_for_ui(Some("http://example.test/")).is_err());
    }

    #[test]
    fn qa28_discord_ipc_authorize_has_no_redirect_and_precise_categories() {
        let payload=json::parse(&authorization_args("123",&["rpc","rpc.voice.read","rpc.voice.write"],"challenge")).unwrap();
        assert_eq!(payload.get("response_type").str(),Some("code"));
        assert_eq!(payload.get("code_challenge_method").str(),Some("S256"));
        assert!(payload.get("redirect_uri").str().is_none());
        for (msg,issue) in [
            ("Redirect URI cannot be used in the RPC OAuth2 Authorization flow",AuthIssue::RedirectNotAllowedInRpc),
            ("Missing redirect_uri",AuthIssue::MissingRedirect),
            ("redirect_uri_mismatch",AuthIssue::UnregisteredRedirect),
            ("malformed redirect URI",AuthIssue::InvalidRedirectUrl),
            ("invalid application type",AuthIssue::InvalidApplicationType),
            ("access_denied",AuthIssue::AccessDenied),
            ("User denied requested scopes",AuthIssue::Cancelled),
            ("invalid_scope: rpc requires approved partner access",AuthIssue::ScopeNotApproved),
        ]{assert_eq!(classify_oauth_error(msg),issue);}
        assert_eq!(classify_rpc_authorize_error(4006,""),AuthIssue::ScopeNotApproved);
        assert_eq!(classify_rpc_authorize_error(4007,""),AuthIssue::InvalidClient);
        assert_eq!(classify_rpc_authorize_error(4008,""),AuthIssue::InvalidOrigin);
        assert_eq!(classify_rpc_authorize_error(5000,""),AuthIssue::Other);
    }

    #[test]
    fn qa27_discord_auth_failures_are_distinct() {
        assert_eq!(classify_oauth_error("OAuth2 invalid_request Missing redirect_uri"), AuthIssue::MissingRedirect);
        assert_eq!(classify_oauth_error("Invalid OAuth2 redirect_uri"), AuthIssue::RedirectRejected);
        assert_eq!(classify_oauth_error("invalid_scope rpc.voice.read"), AuthIssue::ScopeNotApproved);
        assert_eq!(classify_oauth_error("User denied requested scopes"), AuthIssue::Cancelled);
        assert_eq!(classify_oauth_error("invalid_client"), AuthIssue::InvalidClient);
        assert_eq!(classify_oauth_error("unexpected"), AuthIssue::Other);
    }

    #[test]
    fn qa27_discord_dpapi_synthetic_migration() {
        // A temporary synthetic fixture, never the application's real token path.
        let path = std::env::temp_dir().join(format!("aquashell-qa27-oauth-{}-{}.txt", std::process::id(), NONCE.fetch_add(1, Ordering::Relaxed)));
        let fixture = "client=123\naccess=synthetic-fixture-only\n";
        let mut file = std::fs::OpenOptions::new().create_new(true).write(true).open(&path).unwrap();
        use std::io::Write;
        file.write_all(fixture.as_bytes()).unwrap();
        drop(file);
        let migrated = read_token_file_at(&path);
        let sealed = std::fs::read_to_string(&path).unwrap();
        let reloaded = read_token_file_at(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(migrated.as_deref(), Some(fixture));
        assert!(dpapi::is_protected(&sealed));
        assert!(!sealed.contains("synthetic-fixture-only"));
        assert_eq!(reloaded.as_deref(), Some(fixture));
        assert!(dpapi::unprotect("dpapi1:zz").is_none());
    }

    #[test]
    fn client_id_from_text() {
        assert_eq!(parse_client_id("https://discord.com/developers/applications/1234567890123456789/information").as_deref(), Some("1234567890123456789"));
        assert_eq!(parse_client_id("abc"), None);
    }
}
