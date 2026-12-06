//! Звонки для чёлки: Discord (и Telegram) держит микрофон открытым, значит идёт звонок.
//! Признак: у процесса есть активная сессия захвата (IAudioSessionManager2 на устройствах eCapture,
//! состояние AudioSessionStateActive). Сессии смотрим на всех включённых микрофонах: Discord может
//! писать не с устройства по умолчанию.
//!
//! Отдельный поток «calls»: проверка раз в 2 с (только пока включено), команды без задержки.
//! Микрофон Discord и выход из его звонка управляются сочетаниями из настроек Discord.
//! Звук звонка и микрофон Telegram переключаются через ISimpleAudioVolume с восстановлением после звонка.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::{Interface, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

pub const WM_APP_CALL: u32 = 0x8000 + 45;
pub const DISCORD_MIC_KEY: &str = "notch_call_mic";
pub const DISCORD_LEAVE_KEY: &str = "notch_call_leave";

/// Программы звонков: имя exe и как показать.
pub const CALL_APPS: [(&str, &str); 5] = [
    ("discord.exe", "Discord"),
    ("discordptb.exe", "Discord PTB"),
    ("discordcanary.exe", "Discord Canary"),
    ("telegram.exe", "Telegram"),
    ("ayugram.exe", "AyuGram"),
];

/// Сколько держать звонок после того, как микрофон закрылся (Discord на паузе ввода, переподключение).
const GRACE: Duration = Duration::from_secs(8);
const POLL: Duration = Duration::from_secs(2);
/// Сколько пытаться вернуть выключенный нами звук, если сессий программы сейчас нет
/// (Discord закрыли или он переподключает устройство): Windows помнит выключенный звук.
const OURS_KEEP: Duration = Duration::from_secs(600);

#[derive(Clone, Debug, PartialEq)]
pub struct CallInfo {
    /// «Discord», «Telegram»
    pub app: String,
    /// имя exe в нижнем регистре
    pub exe: String,
    /// полный путь к exe (запасной способ вывести программу вперёд)
    pub path: String,
    pub since: Instant,
    pub mic_muted: bool,
    pub out_muted: bool,
    /// У процесса есть сессии вывода, которые можно заглушить из чёлки.
    pub has_out: bool,
}

impl CallInfo {
    pub fn is_discord(&self) -> bool {
        matches!(self.exe.as_str(), "discord.exe" | "discordptb.exe" | "discordcanary.exe")
    }

    /// «12:34» или «1:02:03»
    pub fn duration_text(&self) -> String {
        fmt_duration(self.since.elapsed().as_secs())
    }
}

pub fn fmt_duration(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

pub enum Cmd {
    Rescan,
    ToggleMic,
    DiscordMicSent(Instant),
    ToggleOut,
    Enable(bool),
    Quit,
}

static STATE: Mutex<Option<CallInfo>> = Mutex::new(None);
static TX: Mutex<Option<Sender<Cmd>>> = Mutex::new(None);
static NOTIFY: AtomicIsize = AtomicIsize::new(0);
static STARTED: AtomicBool = AtomicBool::new(false);
/// поток вышел (звук возвращён): shutdown ждёт именно этого, а не пустого STATE
static DONE: AtomicBool = AtomicBool::new(false);

/// Текущий звонок (None: звонка нет или слежение выключено).
pub fn snapshot() -> Option<CallInfo> {
    STATE.lock().ok()?.clone()
}

pub fn command(c: Cmd) {
    if let Ok(g) = TX.lock() {
        if let Some(tx) = g.as_ref() {
            let _ = tx.send(c);
        }
    }
}

/// Запустить поток слежения. notify получает WM_APP_CALL при каждом изменении.
pub fn start(notify: HWND, enabled: bool) {
    NOTIFY.store(notify.0 as isize, Ordering::Release);
    if STARTED.swap(true, Ordering::AcqRel) {
        command(Cmd::Enable(enabled));
        return;
    }
    let (tx, rx) = channel::<Cmd>();
    if let Ok(mut g) = TX.lock() {
        *g = Some(tx);
    }
    let r = std::thread::Builder::new().name("calls".into()).spawn(move || {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let mut w = Watch::new(enabled);
        loop {
            if w.enabled {
                w.rescan();
            }
            let wait = if w.enabled { POLL } else { Duration::from_secs(3600) };
            match rx.recv_timeout(wait) {
                Ok(Cmd::Rescan) | Err(RecvTimeoutError::Timeout) => {}
                Ok(Cmd::ToggleMic) => w.toggle(true),
                Ok(Cmd::DiscordMicSent(since)) => w.discord_mic_sent(since),
                Ok(Cmd::ToggleOut) => w.toggle(false),
                Ok(Cmd::Enable(on)) => {
                    w.enabled = on;
                    if !on {
                        w.end_call();
                    }
                }
                Ok(Cmd::Quit) | Err(RecvTimeoutError::Disconnected) => {
                    w.end_call();
                    break;
                }
            }
        }
        drop(w);
        unsafe { CoUninitialize() };
        DONE.store(true, Ordering::Release);
    });
    if r.is_err() {
        DONE.store(true, Ordering::Release);
        crate::log("звонки: поток не запустился");
    }
}

/// Включить или выключить слежение (настройка notch_calls).
pub fn set_enabled(on: bool) {
    command(Cmd::Enable(on));
}

/// Выход: вернуть выключенный нами звук и остановить поток (ждём его не дольше 300 мс).
pub fn shutdown() {
    if !STARTED.load(Ordering::Acquire) {
        return;
    }
    command(Cmd::Quit);
    let t = Instant::now();
    // ждём выхода потока: звонка может уже не быть, а выключенный нами звук ещё не возвращён
    while t.elapsed() < Duration::from_millis(300) && !DONE.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(10));
    }
    NOTIFY.store(0, Ordering::Release);
}

/// Подменить звонок (превью и тесты чёлки).
#[cfg(test)]
pub fn set_for_test(c: Option<CallInfo>) {
    if let Ok(mut g) = STATE.lock() {
        *g = c;
    }
}

fn notify() {
    let h = NOTIFY.load(Ordering::Acquire);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(h as *mut _)), WM_APP_CALL, WPARAM(0), LPARAM(0));
        }
    }
}

fn app_label(exe: &str) -> Option<&'static str> {
    CALL_APPS.iter().find(|(e, _)| *e == exe).map(|(_, l)| *l)
}

/// Сессия звука программы звонков.
struct Sess {
    exe: String,
    path: String,
    capture: bool,
    active: bool,
    vol: Option<ISimpleAudioVolume>,
}

/// Состояние одной программы между проверками.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Track {
    pub on: bool,
    pub since: Option<Instant>,
    pub last_capture: Option<Instant>,
}

/// Решение «идёт ли звонок» по сессиям программы. Чистая функция (тесты).
pub fn decide(prev: Track, capture_active: bool, capture_exists: bool, render_active: bool, now: Instant) -> Track {
    if capture_active {
        return Track { on: true, since: if prev.on { prev.since.or(Some(now)) } else { Some(now) }, last_capture: Some(now) };
    }
    if prev.on && capture_exists {
        let recent = prev.last_capture.map(|t| now.duration_since(t) < GRACE).unwrap_or(false);
        if render_active || recent {
            return prev;
        }
    }
    Track { on: false, since: None, last_capture: prev.last_capture }
}

struct Watch {
    enabled: bool,
    names: HashMap<u32, (String, String)>,
    tracks: HashMap<String, Track>,
    cur: Option<CallInfo>,
    /// что выключили мы (вернуть после звонка): (exe, микрофон, звук)
    ours: Option<(String, bool, bool)>,
    /// когда мы последний раз выключали звук (сколько ещё пытаться его вернуть)
    ours_at: Option<Instant>,
}

impl Watch {
    fn new(enabled: bool) -> Watch {
        Watch { enabled, names: HashMap::new(), tracks: HashMap::new(), cur: None, ours: None, ours_at: None }
    }

    fn exe_of(&mut self, pid: u32) -> (String, String) {
        if let Some(v) = self.names.get(&pid) {
            return v.clone();
        }
        let path = exe_path(pid);
        let name = path.rsplit('\\').next().unwrap_or("").to_lowercase();
        let v = (name, path);
        if self.names.len() > 512 {
            self.names.clear();
        }
        self.names.insert(pid, v.clone());
        v
    }

    /// Сессии программ звонков на всех включённых устройствах (захват и вывод).
    fn sessions(&mut self) -> Vec<Sess> {
        let mut out = Vec::new();
        unsafe {
            let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else { return out };
            for (flow, capture) in [(eCapture, true), (eRender, false)] {
                let Ok(coll) = en.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) else { continue };
                let n = coll.GetCount().unwrap_or(0);
                for d in 0..n {
                    let Ok(dev) = coll.Item(d) else { continue };
                    let Ok(mgr) = dev.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else { continue };
                    let Ok(list) = mgr.GetSessionEnumerator() else { continue };
                    let k = list.GetCount().unwrap_or(0);
                    for i in 0..k {
                        let Ok(ctl) = list.GetSession(i) else { continue };
                        let Ok(c2) = ctl.cast::<IAudioSessionControl2>() else { continue };
                        let pid = c2.GetProcessId().unwrap_or(0);
                        if pid == 0 {
                            continue;
                        }
                        let (exe, path) = self.exe_of(pid);
                        if app_label(&exe).is_none() {
                            continue;
                        }
                        let state = ctl.GetState().unwrap_or(AudioSessionStateInactive);
                        if state == AudioSessionStateExpired {
                            continue;
                        }
                        out.push(Sess { exe, path, capture, active: state == AudioSessionStateActive, vol: ctl.cast::<ISimpleAudioVolume>().ok() });
                    }
                }
            }
        }
        out
    }

    fn rescan(&mut self) {
        let ss = self.sessions();
        let now = Instant::now();
        let mut best: Option<CallInfo> = None;
        for (exe, label) in CALL_APPS {
            let mine: Vec<&Sess> = ss.iter().filter(|s| s.exe == exe).collect();
            let cap_active = mine.iter().any(|s| s.capture && s.active);
            let cap_exists = mine.iter().any(|s| s.capture);
            let ren_active = mine.iter().any(|s| !s.capture && s.active);
            let prev = self.tracks.get(exe).copied().unwrap_or_default();
            let t = decide(prev, cap_active, cap_exists, ren_active, now);
            if t == Track::default() {
                self.tracks.remove(exe);
            } else {
                self.tracks.insert(exe.to_string(), t);
            }
            if !t.on || best.is_some() {
                continue;
            }
            let caps: Vec<&&Sess> = mine.iter().filter(|s| s.capture).collect();
            let outs: Vec<&&Sess> = mine.iter().filter(|s| !s.capture).collect();
            let all_muted = |v: &[&&Sess]| !v.is_empty() && v.iter().all(|s| s.vol.as_ref().and_then(|x| unsafe { x.GetMute() }.ok()).map(|b| b.as_bool()).unwrap_or(false));
            let mut call = CallInfo {
                app: label.to_string(),
                exe: exe.to_string(),
                path: mine.first().map(|s| s.path.clone()).unwrap_or_default(),
                since: t.since.unwrap_or(now),
                mic_muted: false,
                out_muted: all_muted(&outs),
                has_out: !outs.is_empty(),
            };
            if call.is_discord() {
                // Core Audio не видит внутреннее состояние микрофона Discord.
                call.mic_muted = self.cur.as_ref().is_some_and(|c| c.exe == call.exe && c.since == call.since && c.mic_muted);
            } else {
                call.mic_muted = all_muted(&caps);
            }
            best = Some(call);
        }
        // звонок закончился или сменилась программа: вернуть звук, который выключили мы. Если в прошлый
        // раз сессий не нашлось (программа закрылась), пробуем снова, пока они не появятся
        let free = match (&self.ours, &best) {
            (Some(o), Some(b)) => o.0 != b.exe,
            (Some(_), None) => true,
            _ => false,
        };
        if free {
            self.restore(&ss);
        }
        if best != self.cur {
            let started = self.cur.is_none() && best.is_some();
            self.cur = best.clone();
            if let Ok(mut g) = STATE.lock() {
                *g = best;
            }
            if started {
                crate::log(&format!("звонки: начался звонок ({})", self.cur.as_ref().map(|c| c.app.as_str()).unwrap_or("")));
            }
            notify();
        }
    }

    /// Вернуть звук, выключенный нами (сессии ещё живы, даже если неактивны).
    fn restore(&mut self, ss: &[Sess]) {
        let Some((exe, mut mic, mut out)) = self.ours.take() else { return };
        let (mut done_mic, mut done_out) = (false, false);
        for s in ss.iter().filter(|s| s.exe == exe && ((s.capture && mic) || (!s.capture && out))) {
            if let Some(v) = &s.vol {
                if unsafe { v.SetMute(false, std::ptr::null()) }.is_ok() {
                    if s.capture {
                        done_mic = true;
                    } else {
                        done_out = true;
                    }
                }
            }
        }
        if done_mic || done_out {
            crate::log("звонки: звук программы возвращён после звонка");
        }
        mic &= !done_mic;
        out &= !done_out;
        if mic || out {
            // сессий сейчас нет: не забываем, вернём, когда программа снова откроет звук (но не вечно)
            if self.ours_at.map(|t| t.elapsed() < OURS_KEEP).unwrap_or(false) {
                self.ours = Some((exe, mic, out));
            } else {
                crate::log("звонки: не удалось вернуть выключенный звук программы");
            }
        }
    }

    fn end_call(&mut self) {
        if self.ours.is_some() {
            let ss = self.sessions();
            self.restore(&ss);
        }
        self.tracks.clear();
        if self.cur.take().is_some() {
            if let Ok(mut g) = STATE.lock() {
                *g = None;
            }
            notify();
        }
    }

    fn discord_mic_sent(&mut self, since: Instant) {
        let Some(call) = self.cur.as_mut().filter(|c| c.is_discord() && c.since == since) else { return };
        call.mic_muted = !call.mic_muted;
        if let Ok(mut state) = STATE.lock() {
            *state = Some(call.clone());
        }
        notify();
    }

    /// Переключить микрофон (mic=true) или звук программы звонка.
    fn toggle(&mut self, mic: bool) {
        let Some(cur) = self.cur.clone() else { return };
        if mic && cur.is_discord() {
            return;
        }
        let want = !(if mic { cur.mic_muted } else { cur.out_muted });
        let ss = self.sessions();
        let mut n = 0;
        for s in ss.iter().filter(|s| s.exe == cur.exe && s.capture == mic) {
            if let Some(v) = &s.vol {
                if unsafe { v.SetMute(want, std::ptr::null()) }.is_ok() {
                    n += 1;
                }
            }
        }
        if n > 0 {
            self.ours_at = Some(Instant::now());
            let o = self.ours.get_or_insert((cur.exe.clone(), false, false));
            if o.0 != cur.exe {
                *o = (cur.exe.clone(), false, false);
            }
            if mic {
                o.1 = want;
            } else {
                o.2 = want;
            }
            if !o.1 && !o.2 {
                self.ours = None;
            }
        }
        self.rescan();
    }
}

fn exe_path(pid: u32) -> String {
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return String::new() };
        let mut buf = [0u16; 520];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(h);
        if ok {
            String::from_utf16_lossy(&buf[..len as usize])
        } else {
            String::new()
        }
    }
}

/// Вывести программу звонка вперёд: её окно (если видно) или повторный запуск exe
/// (Discord и Telegram сами показывают уже запущенный экземпляр, даже из трея).
pub fn open_app(info: &CallInfo) {
    let win = crate::winlist::list().into_iter().find(|w| w.exe.rsplit('\\').next().map(|n| n.eq_ignore_ascii_case(&info.exe)).unwrap_or(false));
    match win {
        Some(w) => crate::winlist::activate(w.hwnd),
        None if !info.path.is_empty() => crate::winlist::launch(&info.path, ""),
        None => crate::log("звонки: окно программы не найдено"),
    }
}

/// Сочетание клавиш: модификаторы (бит 0 Ctrl, 1 Shift, 2 Alt, 3 Win) и клавиша.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hotkey {
    mods: u8,
    vk: u16,
}

const MODIFIERS: [(u8, &str, VIRTUAL_KEY); 4] = [
    (1, "Ctrl", VK_CONTROL), (2, "Shift", VK_SHIFT), (4, "Alt", VK_MENU), (8, "Win", VK_LWIN),
];
const NAMED_KEYS: &[(VIRTUAL_KEY, &str)] = &[
    (VK_SPACE, "Пробел"), (VK_RETURN, "Enter"), (VK_TAB, "Tab"), (VK_BACK, "Backspace"), (VK_ESCAPE, "Esc"),
    (VK_HOME, "Home"), (VK_END, "End"), (VK_PRIOR, "PageUp"), (VK_NEXT, "PageDown"),
    (VK_INSERT, "Insert"), (VK_DELETE, "Delete"), (VK_PAUSE, "Pause"),
    (VK_LEFT, "Left"), (VK_UP, "Up"), (VK_RIGHT, "Right"), (VK_DOWN, "Down"),
];

impl Hotkey {
    fn new(mods: u8, vk: u16) -> Option<Self> {
        (mods != 0 && (8..=254).contains(&vk) && !matches!(VIRTUAL_KEY(vk),
            VK_CONTROL | VK_LCONTROL | VK_RCONTROL | VK_SHIFT | VK_LSHIFT | VK_RSHIFT |
            VK_MENU | VK_LMENU | VK_RMENU | VK_LWIN | VK_RWIN))
            .then_some(Self { mods, vk })
    }

    pub fn capture(vk: u16) -> Option<Self> {
        let pressed = |key: VIRTUAL_KEY| unsafe { GetKeyState(key.0 as i32) } < 0;
        let mut mods = 0;
        for (bit, _, key) in MODIFIERS {
            if pressed(key) || (key == VK_LWIN && pressed(VK_RWIN)) {
                mods |= bit;
            }
        }
        Self::new(mods, vk)
    }

    /// «ctrl+shift+f9», «Ctrl+Alt+D». Пусто, «off», «0» или непонятно: None.
    pub fn parse(s: &str) -> Option<Hotkey> {
        let s = s.trim().to_lowercase();
        if s.is_empty() || s == "off" || s == "0" {
            return None;
        }
        let mut mods = 0u8;
        let mut vk = None;
        for part in s.split('+').map(|p| p.trim()).filter(|p| !p.is_empty()) {
            match part {
                "ctrl" | "control" => mods |= 1,
                "shift" => mods |= 2,
                "alt" => mods |= 4,
                "win" => mods |= 8,
                k => {
                    if vk.is_some() {
                        return None;
                    }
                    let b = k.as_bytes();
                    let v = if b.len() == 1 && (b[0].is_ascii_alphanumeric()) {
                        Some(b[0].to_ascii_uppercase() as u16)
                    } else if let Some(n) = k.strip_prefix('f').and_then(|n| n.parse::<u16>().ok()).filter(|n| (1..=24).contains(n)) {
                        Some(VK_F1.0 + n - 1)
                    } else {
                        match k {
                            "ins" => Some(VK_INSERT.0),
                            "del" => Some(VK_DELETE.0),
                            _ => NAMED_KEYS.iter().find(|(_, name)| name.to_lowercase() == k).map(|(key, _)| key.0)
                                .or_else(|| k.strip_prefix("vk").and_then(|hex| u16::from_str_radix(hex, 16).ok())),
                        }
                    };
                    vk = Some(v?);
                }
            }
        }
        // одна клавиша без модификаторов сработала бы и в обычном наборе текста
        Self::new(mods, vk?)
    }

    fn text(&self, localized: bool) -> String {
        let mut text = String::new();
        for (bit, name, _) in MODIFIERS {
            if self.mods & bit != 0 {
                text.push_str(name);
                text.push('+');
            }
        }
        let vk = self.vk;
        if vk <= 127 && (vk as u8).is_ascii_alphanumeric() && !(vk as u8).is_ascii_lowercase() {
            text.push(char::from(vk as u8));
        } else if (VK_F1.0..=VK_F24.0).contains(&vk) {
            text.push_str(&format!("F{}", vk - VK_F1.0 + 1));
        } else if let Some((_, name)) = NAMED_KEYS.iter().find(|(key, _)| key.0 == vk) {
            text.push_str(name);
        } else {
            let mut name = [0; 64];
            if localized {
                let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC_EX) };
                let lparam = ((scan & 0xff) << 16) | (u32::from(scan >> 8 == 0xe0) << 24);
                let n = unsafe { GetKeyNameTextW(lparam as i32, &mut name) };
                if n > 0 {
                    text.push_str(&String::from_utf16_lossy(&name[..n as usize]));
                    return text;
                }
            }
            text.push_str(&format!("Vk{vk:02X}"));
        }
        text
    }

    pub fn label(&self) -> String {
        self.text(true)
    }

    pub fn store(&self) -> String {
        self.text(false)
    }

    /// Нажать сочетание (SendInput). Глобальные сочетания Discord срабатывают и без фокуса.
    pub fn send(&self) -> bool {
        // Клик обычно приходит без удерживаемых клавиш. Не меняем состояние физически нажатых.
        let pressed = |vk: VIRTUAL_KEY| unsafe { GetAsyncKeyState(vk.0 as i32) } < 0;
        if MODIFIERS.iter().any(|&(_, _, vk)| pressed(vk)) || pressed(VK_RWIN) || pressed(VIRTUAL_KEY(self.vk)) {
            crate::log("Discord: сочетание пропущено, клавиши уже нажаты");
            return false;
        }
        let mut keys = Vec::with_capacity(5);
        for (bit, _, vk) in MODIFIERS {
            if self.mods & bit != 0 {
                keys.push(vk);
            }
        }
        keys.push(VIRTUAL_KEY(self.vk));
        let key = |vk: VIRTUAL_KEY, up: bool| {
            let mut flags = if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) };
            if unsafe { MapVirtualKeyW(vk.0 as u32, MAPVK_VK_TO_VSC_EX) } >> 8 == 0xe0 {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            INPUT { r#type: INPUT_KEYBOARD, Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, dwFlags: flags, ..Default::default() } } }
        };
        let mut seq: Vec<INPUT> = keys.iter().map(|&k| key(k, false)).collect();
        seq.extend(keys.iter().rev().map(|&k| key(k, true)));
        let send = |seq: &[INPUT]| unsafe { SendInput(seq, std::mem::size_of::<INPUT>() as i32) } as usize;
        let sent = send(&seq);
        if sent != seq.len() {
            let down = sent.min(keys.len());
            let up = sent.saturating_sub(keys.len());
            let releases: Vec<_> = keys[..down].iter().rev().skip(up).map(|&k| key(k, true)).collect();
            if !releases.is_empty() {
                let released = send(&releases);
                for input in &releases[released..] {
                    let _ = send(std::slice::from_ref(input));
                }
            }
            crate::log(&format!("Discord: SendInput принял {sent} из {} событий", seq.len()));
        }
        sent == seq.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_decide_rules() {
        let t0 = Instant::now();
        let off = Track::default();
        // микрофон открыт: звонок
        let a = decide(off, true, true, false, t0);
        assert!(a.on && a.since == Some(t0));
        // микрофон закрылся, но сессия жива и звук идёт: звонок продолжается, время не сбрасывается
        let b = decide(a, false, true, true, t0 + Duration::from_secs(30));
        assert!(b.on && b.since == Some(t0));
        // нет ни захвата, ни звука дольше запаса: конец
        let c = decide(b, false, true, false, t0 + Duration::from_secs(30) + GRACE);
        assert!(!c.on);
        // сессия захвата пропала: сразу конец
        assert!(!decide(a, false, false, true, t0 + Duration::from_secs(1)).on);
        // только звук без микрофона (голосовое сообщение, звук уведомления): не звонок
        assert!(!decide(off, false, false, true, t0).on);
        // короткая пауза ввода внутри запаса: держим
        assert!(decide(a, false, true, false, t0 + Duration::from_secs(3)).on);
    }

    #[test]
    fn calls_hotkey_parse() {
        assert_eq!(Hotkey::parse("ctrl+shift+f9"), Some(Hotkey { mods: 3, vk: VK_F9.0 }));
        assert_eq!(Hotkey::parse(" Ctrl + Alt + D "), Some(Hotkey { mods: 5, vk: b'D' as u16 }));
        assert_eq!(Hotkey::parse("win+shift+end"), Some(Hotkey { mods: 10, vk: VK_END.0 }));
        assert_eq!(Hotkey::parse(""), None);
        assert_eq!(Hotkey::parse("off"), None);
        assert_eq!(Hotkey::parse("f9"), None, "без модификаторов не принимаем");
        assert_eq!(Hotkey::parse("ctrl+шш"), None);
        assert_eq!(Hotkey::parse("ctrl+f30"), None);
        assert_eq!(Hotkey::parse("ctrl+X+F9"), None);
        assert_eq!(Hotkey::parse("alt+shift+win+ctrl+m").unwrap().label(), "Ctrl+Shift+Alt+Win+M");
        for raw in ["Win+Shift+End", "Ctrl+VkBB", "Alt+Пробел", "Shift+Esc"] {
            let hotkey = Hotkey::parse(raw).unwrap();
            assert_eq!(Hotkey::parse(&hotkey.store()), Some(hotkey));
        }
    }

    #[test]
    fn calls_duration_text() {
        assert_eq!(fmt_duration(0), "0:00");
        assert_eq!(fmt_duration(75), "1:15");
        assert_eq!(fmt_duration(3723), "1:02:03");
    }

    /// Настоящие сессии сейчас (только печать; ничего не меняет).
    #[test]
    fn calls_scan_runs() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let mut w = Watch::new(true);
        let t = Instant::now();
        let ss = w.sessions();
        for s in &ss {
            println!("{} {} {}", s.exe, if s.capture { "захват" } else { "вывод" }, if s.active { "активна" } else { "неактивна" });
        }
        println!("сессий программ звонков: {}, проверка {} мс", ss.len(), t.elapsed().as_millis());
    }
}
