//! Звонок Discord: подтверждённый голосовой канал RPC, панель звонка в окне Discord
//! или активная сессия захвата, принадлежащая только процессу Discord.
//! Запись голосового сообщения в другом клиенте не является признаком звонка.
//!
//! Поток «calls» читает Core Audio и кнопки Discord через UI Automation во время звонка.
//! При недоступной автоматизации остаются настроенные сочетания и управление сессией звука.

#[path = "call_handoff.rs"]
mod handoff;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::{Interface, BSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::*;
use windows::Win32::System::Variant::*;
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetClassNameW, GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, PostMessageW};

pub const WM_APP_CALL: u32 = 0x8000 + 45;
pub const DISCORD_MIC_KEY: &str = "notch_call_mic";
pub const DISCORD_OUT_KEY: &str = "notch_call_out";
pub const DISCORD_LEAVE_KEY: &str = "notch_call_leave";

/// Допустимые владельцы аудиосессий, окон и RPC; не классифицируем по общему микрофону.
const DISCORD_CLIENTS: [(&str, &str); 3] = [
    ("discord.exe", "Discord"),
    ("discordptb.exe", "Discord PTB"),
    ("discordcanary.exe", "Discord Canary"),
];

const POLL: Duration = Duration::from_secs(2);
const DISCORD_POLL: Duration = Duration::from_millis(500);
const DISCORD_IDLE_POLL: Duration = Duration::from_secs(1);
const DISCORD_PANEL_RECHECK: Duration = Duration::from_secs(2);
const DISCORD_END_GRACE: Duration = Duration::from_secs(1);
const DISCORD_ACTION_WAIT: Duration = Duration::from_millis(450);
const DISCORD_LINKED_MIC_WAIT: Duration = Duration::from_millis(150);
/// Сколько пытаться вернуть выключенный нами звук, если сессий программы сейчас нет
/// (Discord закрыли или он переподключает устройство): Windows помнит выключенный звук.
const OURS_KEEP: Duration = Duration::from_secs(600);

#[derive(Clone, Debug, PartialEq)]
pub struct CallInfo {
    /// Название канала выпуска Discord.
    pub app: String,
    /// имя exe в нижнем регистре
    pub exe: String,
    /// полный путь к exe (запасной способ вывести программу вперёд)
    pub path: String,
    pub since: Instant,
    pub mic_muted: Option<bool>,
    pub out_muted: bool,
    /// У процесса есть сессии вывода, которые можно заглушить из чёлки.
    pub has_out: bool,
    pub discord: DiscordStatus,
}

impl CallInfo {
    pub fn is_discord(&self) -> bool {
        is_discord_exe(&self.exe)
    }

    pub fn effective_mic_muted(&self) -> Option<bool> {
        if self.discord.deafened { Some(true) } else { self.mic_muted }
    }

    pub fn can_toggle_out(&self) -> bool {
        self.discord.can_toggle_out
            || (!self.discord.deafened && self.has_out && (!self.is_discord() || self.out_muted))
    }

    pub fn can_use_discord(&self, action: DiscordAction, hotkey: Option<Hotkey>) -> bool {
        self.is_discord() && match action {
            DiscordAction::Mic => !self.discord.deafened && (self.discord.can_toggle_mic || hotkey.is_some()),
            DiscordAction::Out => hotkey.is_some() || self.can_toggle_out(),
            DiscordAction::Leave => self.discord.can_leave || hotkey.is_some(),
        }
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

pub(crate) fn is_discord_exe(exe: &str) -> bool {
    DISCORD_CLIENTS.iter().any(|(name, _)| *name == exe)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiscordStatus {
    pub deafened: bool,
    pub can_toggle_mic: bool,
    pub can_toggle_out: bool,
    pub can_leave: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiscordAction {
    Mic,
    Out,
    Leave,
}

pub enum Cmd {
    ToggleMic(Instant),
    ToggleOut(Instant),
    Discord(String, Instant, DiscordAction, Option<Hotkey>),
    Enable(bool),
    /// Discord RPC сообщил об изменении: пересчитать сразу
    Refresh,
    Quit,
}

static STATE: Mutex<Option<CallInfo>> = Mutex::new(None);
// Only a small metadata witness; never serialize a guild/channel name, message or credential.
static LAST_WITNESS: Mutex<Option<(handoff::Key, Instant, Instant)>> = Mutex::new(None);
fn handoff_path() -> Option<std::path::PathBuf> {
    Some(std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("AquaShell").join("call-handoff-v1.txt"))
}
fn tick_ms() -> u64 { unsafe { windows::Win32::System::SystemInformation::GetTickCount64() } }
fn consume_handoff() -> Option<handoff::Seed> {
    if cfg!(test) { return None }
    let path=handoff_path()?;
    // Even a normal cold start invalidates a seed left by an aborted restart.
    let bytes=std::fs::metadata(&path).ok().filter(|m| m.is_file() && m.len() <= 200)
        .and_then(|_| std::fs::read_to_string(&path).ok());
    std::fs::remove_file(&path).ok()?;
    if !std::env::args().any(|a| a == "--restart") { return None }
    handoff::Seed::parse(bytes?.as_str()).filter(|s| s.fresh(tick_ms()))
}
pub(crate) fn prepare_restart_handoff() {
    let Some(path)=handoff_path() else { return };
    let witness=LAST_WITNESS.lock().ok().and_then(|g| g.clone());
    if let Some((key,since,probe))=witness.filter(|(_,_,p)| p.elapsed() <= Duration::from_secs(3)) {
        // Count only up to the last actual observation, never across downtime.
        let s=handoff::Seed { tick: tick_ms(), elapsed: probe.saturating_duration_since(since).as_secs(), key };
        if crate::atomic_file::replace(&path,s.text().as_bytes()).is_ok() { return }
    }
    let _=std::fs::remove_file(path);
}
fn handoff_key(exe: &str, pid: u32, endpoint: String) -> Option<handoff::Key> {
    if pid==0 { return None }
    unsafe {
        let h=OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION,false,pid).ok()?;
        let (mut birth,mut exit,mut kernel,mut user)=(FILETIME::default(),FILETIME::default(),FILETIME::default(),FILETIME::default());
        let mut name=[0u16;520]; let mut n=name.len() as u32;
        let ok=GetProcessTimes(h,&mut birth,&mut exit,&mut kernel,&mut user).is_ok()
            && QueryFullProcessImageNameW(h,PROCESS_NAME_WIN32,PWSTR(name.as_mut_ptr()),&mut n).is_ok();
        let _=CloseHandle(h);
        if !ok || !String::from_utf16_lossy(&name[..n as usize]).rsplit('\\').next()?.eq_ignore_ascii_case(exe) {return None}
        let created=((birth.dwHighDateTime as u64)<<32) | birth.dwLowDateTime as u64;
        let key=handoff::Key { exe:exe.into(),pid,created,endpoint };
        key.valid().then_some(key)
    }
}

static DISCORD_HOTKEYS: Mutex<[Option<Hotkey>; 3]> = Mutex::new([None; 3]);
static TX: Mutex<Option<Sender<Cmd>>> = Mutex::new(None);
static NOTIFY: AtomicIsize = AtomicIsize::new(0);
static STARTED: AtomicBool = AtomicBool::new(false);
/// поток вышел (звук возвращён): shutdown ждёт именно этого, а не пустого STATE
static DONE: AtomicBool = AtomicBool::new(false);

/// Текущий звонок (None: звонка нет или слежение выключено).
pub fn snapshot() -> Option<CallInfo> {
    STATE.lock().ok()?.clone()
}

pub fn set_discord_hotkeys(mic: Option<Hotkey>, out: Option<Hotkey>, leave: Option<Hotkey>) {
    if let Ok(mut keys) = DISCORD_HOTKEYS.lock() {
        *keys = [mic, out, leave];
    }
}

pub fn discord_hotkey(action: DiscordAction) -> Option<Hotkey> {
    let keys = DISCORD_HOTKEYS.lock().ok()?;
    match action {
        DiscordAction::Mic => keys[0],
        DiscordAction::Out => keys[1],
        DiscordAction::Leave => keys[2],
    }
}

/// Вызвать «Не слышать» для текущего звонка из чёлки или строки меню.
pub fn toggle_discord_out(call: &CallInfo) -> bool {
    let hotkey = discord_hotkey(DiscordAction::Out);
    if !call.can_use_discord(DiscordAction::Out, hotkey) {
        return false;
    }
    command(Cmd::Discord(call.exe.clone(), call.since, DiscordAction::Out, hotkey));
    true
}

/// Пересчитать звонки сейчас (зовёт discordrpc.rs при изменениях).
pub fn refresh() {
    command(Cmd::Refresh);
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
    // Discord RPC: главный источник звонков Discord, если задан ID приложения
    crate::discordrpc::start();
    let r = std::thread::Builder::new().name("calls".into()).spawn(move || {
        let com_initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        let mut w = Watch::new(enabled);
        loop {
            let now = Instant::now();
            if w.enabled {
                w.rescan();
            }
            let interval = if !w.enabled {
                Duration::from_secs(3600)
            } else if w.discord.values().any(|call| call.track.on) {
                DISCORD_POLL
            } else if !w.discord.is_empty() {
                DISCORD_IDLE_POLL
            } else {
                POLL
            };
            let wait = interval.saturating_sub(now.elapsed());
            match rx.recv_timeout(wait) {
                Err(RecvTimeoutError::Timeout) => {}
                Ok(Cmd::ToggleMic(since)) => w.toggle_session(since, true),
                Ok(Cmd::ToggleOut(since)) => w.toggle_session(since, false),
                Ok(Cmd::Discord(exe, since, action, hotkey)) => w.discord_action(&exe, since, action, hotkey),
                Ok(Cmd::Refresh) => {}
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
        if com_initialized {
            unsafe { CoUninitialize() };
        }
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
    crate::discordrpc::shutdown();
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

/// A positive HRESULT may be AUDCLNT_S_NO_SINGLE_PROCESS; its PID names only
/// the creator of a shared session, not the current microphone owner.
fn single_owner_pid(status: i32, pid: u32) -> Option<u32> {
    (status == 0 && pid != 0).then_some(pid)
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

/// Never attribute another application's render or capture session to this client.
fn active_capture_for(exe: &str, sessions: &[Sess]) -> bool {
    is_discord_exe(exe) && sessions.iter().any(|s| s.exe == exe && s.capture && s.active)
}

const MIC_OFF: &[&str] = &["Mute", "Mute Microphone", "Turn Off Microphone", "Выключить микрофон", "Отключить микрофон"];
const MIC_ON: &[&str] = &["Unmute", "Unmute Microphone", "Turn On Microphone", "Включить микрофон"];
const MIC_STATE: &[&str] = &["Microphone", "Микрофон"];
const OUT_OFF: &[&str] = &["Deafen", "Выключить звук", "Отключить звук", "Не слышать"];
const OUT_ON: &[&str] = &["Undeafen", "Включить звук", "Слышать"];
const LEAVE: &[&str] = &[
    "Disconnect", "Disconnect from Voice", "Disconnect from Voice Channel", "Disconnect from Call",
    "Отключиться", "Отключиться от голосового канала", "Отключиться от звонка", "Выйти из звонка",
];
const VOICE_SETTINGS: &[&str] = &["Voice & Video", "Голос и видео"];

fn named(name: &str, names: &[&str]) -> bool {
    let name = name.to_lowercase();
    names.iter().any(|candidate| name == candidate.to_lowercase())
}

fn mic_button_name(name: &str) -> bool {
    named(name, MIC_OFF) || named(name, MIC_ON) || named(name, MIC_STATE)
}

struct DiscordUia {
    client: IUIAutomation2,
    buttons: IUIAutomationCondition,
}

impl DiscordUia {
    fn new() -> windows::core::Result<Self> {
        unsafe {
            let client = CoCreateInstance::<_, IUIAutomation2>(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
            client.SetConnectionTimeout(250)?;
            client.SetTransactionTimeout(350)?;
            let names = Self::name_condition(&client, &[MIC_OFF, MIC_ON, MIC_STATE, OUT_OFF, OUT_ON, LEAVE])?;
            let control_type = |id: UIA_CONTROLTYPE_ID| {
                let v = uia_variant(VT_I4, VARIANT_0_0_0 { lVal: id.0 });
                client.CreatePropertyCondition(UIA_ControlTypePropertyId, &v)
            };
            let button = control_type(UIA_ButtonControlTypeId)?;
            let checkbox = control_type(UIA_CheckBoxControlTypeId)?;
            let interactive = client.CreateOrCondition(&button, &checkbox)?;
            let buttons = client.CreateAndCondition(&interactive, &names)?;
            Ok(Self { client, buttons })
        }
    }

    fn name_condition(client: &IUIAutomation2, groups: &[&[&str]]) -> windows::core::Result<IUIAutomationCondition> {
        let mut conditions = Vec::new();
        for &name in groups.iter().flat_map(|group| group.iter()) {
            unsafe {
                let mut v = uia_variant(VT_BSTR, VARIANT_0_0_0 { bstrVal: std::mem::ManuallyDrop::new(BSTR::from(name)) });
                let condition = client.CreatePropertyConditionEx(UIA_NamePropertyId, &v, PropertyConditionFlags_IgnoreCase);
                let _ = VariantClear(&mut v);
                conditions.push(Some(condition?));
            }
        }
        unsafe { client.CreateOrConditionFromNativeArray(&conditions) }
    }

    fn find(&self, hwnd: HWND, condition: &IUIAutomationCondition) -> windows::core::Result<Vec<IUIAutomationElement>> {
        unsafe {
            let elements = self.client.ElementFromHandle(hwnd)?.FindAll(TreeScope_Descendants, condition)?;
            (0..elements.Length()?).map(|i| elements.GetElement(i)).collect()
        }
    }
}

fn uia_variant(vt: VARENUM, data: VARIANT_0_0_0) -> VARIANT {
    VARIANT { Anonymous: VARIANT_0 { Anonymous: std::mem::ManuallyDrop::new(VARIANT_0_0 { vt, Anonymous: data, ..Default::default() }) } }
}

struct UiaButton {
    hwnd: HWND,
    element: IUIAutomationElement,
    invoke: Option<IUIAutomationInvokePattern>,
    toggle: Option<IUIAutomationTogglePattern>,
}

impl UiaButton {
    fn new(hwnd: HWND, element: IUIAutomationElement) -> Self {
        let invoke = unsafe { element.GetCurrentPatternAs(UIA_InvokePatternId) }.ok();
        let toggle = unsafe { element.GetCurrentPatternAs(UIA_TogglePatternId) }.ok();
        Self { hwnd, element, invoke, toggle }
    }

    fn name(&self) -> Option<String> {
        if !unsafe { discord_window_available(self.hwnd) } {
            return None;
        }
        unsafe { self.element.CurrentName() }.ok().map(|name| String::from_utf16_lossy(&name))
    }

    fn enabled(&self) -> bool {
        (self.invoke.is_some() || self.toggle.is_some()) && unsafe { self.element.CurrentIsEnabled() }.is_ok_and(|b| b.as_bool())
    }

    fn muted(&self, off: &[&str], on: &[&str], state: &[&str]) -> Option<bool> {
        let name = self.name()?;
        if named(&name, on) {
            return Some(true);
        }
        let has_action_name = named(&name, off);
        if !has_action_name && !named(&name, state) {
            return None;
        }
        // Electron может сохранять имя кнопки при смене aria-pressed или aria-checked.
        let properties = unsafe { self.element.CurrentAriaProperties() }.ok();
        if let Some(muted) = properties.as_ref().and_then(|p| aria_muted(&String::from_utf16_lossy(p))) {
            return Some(muted);
        }
        if let Some(toggle) = &self.toggle {
            return match unsafe { toggle.CurrentToggleState() } {
                Ok(ToggleState_On) => Some(true),
                Ok(ToggleState_Off) => Some(false),
                _ => None,
            };
        }
        (has_action_name && properties.is_some()).then_some(false)
    }

    fn press(&self) -> windows::core::Result<()> {
        if let Some(invoke) = &self.invoke {
            unsafe { invoke.Invoke() }
        } else if let Some(toggle) = &self.toggle {
            unsafe { toggle.Toggle() }
        } else {
            unreachable!("кнопка проверена перед вызовом")
        }
    }
}

fn aria_muted(properties: &str) -> Option<bool> {
    let mut checked = None;
    for (key, value) in properties.split(';').filter_map(|p| p.split_once('=')) {
        let value = match value.trim() {
            "true" => Some(true),
            "false" => Some(false),
            _ => continue,
        };
        match key.trim() {
            "pressed" | "aria-pressed" => return value,
            "checked" | "aria-checked" => checked = value,
            _ => {}
        }
    }
    checked
}

#[derive(Default)]
struct DiscordControls {
    mic: Option<UiaButton>,
    out: Option<UiaButton>,
    leave: Option<UiaButton>,
    voice_window: Option<HWND>,
    voice: Option<bool>,
    next_scan: Option<Instant>,
}

#[derive(Default)]
struct DiscordReading {
    mic: Option<bool>,
    out: Option<bool>,
    voice: Option<bool>,
    status: DiscordStatus,
}

impl DiscordControls {
    fn button(&self, action: DiscordAction) -> Option<&UiaButton> {
        match action {
            DiscordAction::Mic => self.mic.as_ref(),
            DiscordAction::Out => self.out.as_ref(),
            DiscordAction::Leave => self.leave.as_ref(),
        }
    }

    fn mute_state(&self, action: DiscordAction) -> Option<bool> {
        let button = self.button(action)?;
        match action {
            DiscordAction::Mic => button.muted(MIC_OFF, MIC_ON, MIC_STATE),
            DiscordAction::Out => button.muted(OUT_OFF, OUT_ON, &[]),
            DiscordAction::Leave => None,
        }
    }

    fn current_mute_state(&mut self, uia: &DiscordUia, hwnd: HWND, action: DiscordAction) -> Option<bool> {
        self.mute_state(action).or_else(|| {
            self.refresh(uia, &[hwnd], Instant::now());
            self.mute_state(action)
        })
    }

    fn wait_for_mute(&mut self, uia: &DiscordUia, hwnd: HWND, action: DiscordAction, want: bool, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        loop {
            if self.current_mute_state(uia, hwnd, action) == Some(want) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
    }

    fn set_muted(&mut self, uia: &DiscordUia, hwnd: HWND, action: DiscordAction, want: bool, hotkey: Option<Hotkey>) -> bool {
        let Some(muted) = self.current_mute_state(uia, hwnd, action) else { return false };
        if muted == want {
            return true;
        }
        if !hotkey.is_some_and(|key| key.send()) {
            let Some(button) = self.button(action).filter(|button| button.enabled()) else { return false };
            if let Err(err) = button.press() {
                self.next_scan = None;
                crate::log(&format!("Discord: не удалось выполнить действие UI Automation: {err}"));
                return false;
            }
        }
        self.wait_for_mute(uia, hwnd, action, want, DISCORD_ACTION_WAIT)
    }

    fn refresh(&mut self, uia: &DiscordUia, windows: &[HWND], now: Instant) -> DiscordReading {
        // HWNDs can disappear or be recycled. Never reuse controls from an
        // HWND absent in this scan's process-owned windows.
        let stale_window = [&self.mic, &self.out, &self.leave].iter()
            .any(|b| b.as_ref().is_some_and(|b| !windows.contains(&b.hwnd)))
            || self.voice_window.is_some_and(|w| !windows.contains(&w));
        if stale_window {
            *self = Self::default();
        }
        let mut mic = self.mute_state(DiscordAction::Mic);
        let mut out = self.mute_state(DiscordAction::Out);
        let had_voice_button = self.leave.is_some();
        let mut has_voice = self.leave.as_ref().is_some_and(|button| {
            button.name().is_some_and(|name| named(&name, LEAVE))
                && (unsafe { IsIconic(button.hwnd).as_bool() } || !uia_offscreen(&button.element))
        });
        let mut voice = if has_voice { Some(true) } else { self.voice.filter(|v| !*v) };
        let stale = (mic.is_none() && self.mic.is_some()) || (out.is_none() && self.out.is_some()) || (had_voice_button && !has_voice);
        if stale || self.next_scan.is_none_or(|next| now >= next) {
            self.mic = None;
            self.out = None;
            self.leave = None;
            let mut panel_visible = false;
            let mut best_panel = None;
            let mut voice_window_checked = self.voice_window.is_some_and(|hwnd| !unsafe { IsWindow(Some(hwnd)).as_bool() });
            for &hwnd in windows {
                let Ok(elements) = uia.find(hwnd, &uia.buttons) else { continue };
                let visible = !unsafe { IsIconic(hwnd).as_bool() };
                let mut complete = true;
                let mut mic_button: Option<(bool, IUIAutomationElement)> = None;
                let mut out_button: Option<(bool, IUIAutomationElement)> = None;
                let mut leave = None;
                for element in elements {
                    let Ok(name) = (unsafe { element.CurrentName() }) else {
                        complete = false;
                        continue;
                    };
                    let onscreen = visible && !uia_offscreen(&element);
                    let name = String::from_utf16_lossy(&name);
                    if mic_button_name(&name) {
                        if mic_button.as_ref().is_none_or(|(shown, _)| onscreen && !*shown) {
                            mic_button = Some((onscreen, element));
                        }
                    } else if named(&name, OUT_OFF) || named(&name, OUT_ON) {
                        if out_button.as_ref().is_none_or(|(shown, _)| onscreen && !*shown) {
                            out_button = Some((onscreen, element));
                        }
                    } else if (onscreen || !visible) && named(&name, LEAVE) {
                        leave.get_or_insert(element);
                    }
                }
                // A generic “Disconnect” elsewhere in Discord (e.g. settings)
                // is not a voice panel. Require voice controls in the same window.
                if mic_button.is_none() || out_button.is_none() {
                    leave = None;
                }
                voice_window_checked |= complete && visible && self.voice_window == Some(hwnd);
                let mic_visible = mic_button.as_ref().is_some_and(|(shown, _)| *shown);
                let out_visible = out_button.as_ref().is_some_and(|(shown, _)| *shown);
                panel_visible |= mic_visible && out_visible;
                // При наличии нескольких окон сначала берём панель с действующим звонком.
                let rank = (mic_button.is_some(), leave.is_some(), mic_visible, out_visible, out_button.is_some());
                if (mic_button.is_some() || out_button.is_some()) && best_panel.is_none_or(|best| rank > best) {
                    best_panel = Some(rank);
                    self.mic = mic_button.map(|(_, e)| UiaButton::new(hwnd, e));
                    self.out = out_button.map(|(_, e)| UiaButton::new(hwnd, e));
                }
                if let Some(element) = leave {
                    self.leave.get_or_insert_with(|| UiaButton::new(hwnd, element));
                }
            }
            mic = self.mute_state(DiscordAction::Mic);
            out = self.mute_state(DiscordAction::Out);
            has_voice = self.leave.is_some();
            if let Some(button) = &self.leave {
                self.voice_window = Some(button.hwnd);
            }
            voice = if has_voice {
                Some(true)
            } else if panel_visible && voice_window_checked {
                Some(false)
            } else {
                None
            };
            self.voice = voice;
            self.next_scan = Some(now + if has_voice && mic.is_some() && out.is_some() {
                DISCORD_PANEL_RECHECK
            } else if self.voice_window.is_some() {
                DISCORD_POLL
            } else {
                DISCORD_IDLE_POLL
            });
        }
        DiscordReading {
            mic,
            out,
            voice,
            status: DiscordStatus {
                deafened: out == Some(true),
                can_toggle_mic: mic.is_some() && self.mic.as_ref().is_some_and(UiaButton::enabled),
                can_toggle_out: out.is_some() && self.out.as_ref().is_some_and(UiaButton::enabled),
                can_leave: has_voice && self.leave.as_ref().is_some_and(UiaButton::enabled),
            },
        }
    }
}

fn uia_offscreen(element: &IUIAutomationElement) -> bool {
    unsafe { element.CurrentIsOffscreen() }.is_ok_and(|value| value.as_bool())
}

#[derive(Default)]
struct DiscordCall {
    track: Track,
    controls: DiscordControls,
    mic_muted: Option<bool>,
    deafened: bool,
    capture_missing: Option<Instant>,
    voice_missing: Option<Instant>,
    ended_in_uia: bool,
}

impl DiscordCall {
    fn update(&mut self, capture_active: bool, reading: &DiscordReading, now: Instant) -> Track {
        self.mic_muted = reading.mic.or(self.mic_muted);
        self.deafened = reading.out.unwrap_or(self.deafened);
        if self.ended_in_uia {
            if capture_active && reading.voice != Some(true) {
                return self.track;
            }
            self.ended_in_uia = false;
        }
        if !self.track.on {
            if reading.voice == Some(true) || (capture_active && reading.voice.is_none()) {
                self.track = Track { on: true, since: Some(now), last_capture: Some(now) };
            }
            return self.track;
        }
        // An inactive render/capture session and a sticky mute flag can survive
        // a disconnect indefinitely. Neither proves a call is still in progress.
        let capture_lost = reading.voice != Some(true) && !capture_active;
        let voice_ended = confirmed_loss(&mut self.voice_missing, reading.voice == Some(false), now);
        if confirmed_loss(&mut self.capture_missing, capture_lost, now) || voice_ended {
            self.ended_in_uia = voice_ended && capture_active;
            self.track = Track::default();
            self.mic_muted = None;
            self.deafened = false;
            self.capture_missing = None;
            self.voice_missing = None;
        }
        self.track
    }
}

fn confirmed_loss(since: &mut Option<Instant>, missing: bool, now: Instant) -> bool {
    if !missing {
        *since = None;
        return false;
    }
    now.duration_since(*since.get_or_insert(now)) >= DISCORD_END_GRACE
}

unsafe fn discord_window_available(hwnd: HWND) -> bool {
    unsafe { IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() }
}

unsafe extern "system" fn chromium_window(hwnd: HWND, param: LPARAM) -> windows::core::BOOL {
    if unsafe { discord_window_available(hwnd) } {
        let mut class = [0; 64];
        let len = unsafe { GetClassNameW(hwnd, &mut class) };
        if len > 0 && String::from_utf16_lossy(&class[..len as usize]).starts_with("Chrome_WidgetWin_") {
            let mut pid = 0;
            unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
            if pid != 0 {
                unsafe { &mut *(param.0 as *mut Vec<(HWND, u32)>) }.push((hwnd, pid));
            }
        }
    }
    true.into()
}

struct Watch {
    clock: handoff::Clock,
    enabled: bool,
    discord: HashMap<&'static str, DiscordCall>,
    uia: Option<DiscordUia>,
    uia_retry: Option<Instant>,
    cur: Option<CallInfo>,
    /// что выключили мы (вернуть после звонка): (exe, микрофон, звук)
    ours: Option<(String, bool, bool)>,
    /// когда мы последний раз выключали звук (сколько ещё пытаться его вернуть)
    ours_at: Option<Instant>,
}

impl Watch {
    fn new(enabled: bool) -> Watch {
        let mut clock=handoff::Clock::default();
        clock.pending=consume_handoff();
        Watch { clock, enabled, discord: HashMap::new(), uia: None, uia_retry: None, cur: None, ours: None, ours_at: None }
    }

    fn discord_reading(&mut self, windows: Vec<HWND>, call: &mut DiscordCall, now: Instant) -> DiscordReading {
        if self.uia.is_none() && self.uia_retry.is_none_or(|next| now >= next) {
            self.uia = DiscordUia::new().ok();
            self.uia_retry = Some(now + Duration::from_secs(10));
        }
        let Some(uia) = &self.uia else { return DiscordReading::default() };
        call.controls.refresh(uia, &windows, now)
    }

    fn exe_of(names: &mut HashMap<u32, (String, String)>, pid: u32) -> (String, String) {
        if let Some(v) = names.get(&pid) {
            return v.clone();
        }
        let path = exe_path(pid);
        let name = path.rsplit('\\').next().unwrap_or("").to_lowercase();
        let v = (name, path);
        if v.0.is_empty() {
            return v;
        }
        names.insert(pid, v.clone());
        v
    }

    /// Сессии программ звонков на всех включённых устройствах (захват и вывод).
    fn sessions(&mut self) -> Vec<Sess> {
        let mut out = Vec::new();
        // PIDs can be reused; do not carry identity evidence between polls.
        let mut names = HashMap::new();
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
                        let mut pid = 0;
                        let hr = (c2.vtable().GetProcessId)(c2.as_raw(), &mut pid);
                        let Some(pid) = single_owner_pid(hr.0, pid) else { continue };
                        let (exe, path) = Self::exe_of(&mut names, pid);
                        if !is_discord_exe(&exe) {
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
        let mut windows: Vec<(HWND, u32)> = Vec::new();
        let _ = unsafe { EnumWindows(Some(chromium_window), LPARAM(&mut windows as *mut _ as isize)) };
        let mut discord_windows: HashMap<String, (String, Vec<HWND>)> = HashMap::new();
        let mut names = HashMap::new();
        for (hwnd, pid) in windows {
            let (exe, path) = Self::exe_of(&mut names, pid);
            if is_discord_exe(&exe) {
                discord_windows.entry(exe).or_insert_with(|| (path, Vec::new())).1.push(hwnd);
            }
        }
        // Discord RPC подключён и авторизован: звонки Discord только из него (без догадок по микрофону и UIA)
        let rpc = crate::discordrpc::snapshot();
        let rpc_ready = rpc.link == crate::discordrpc::Link::Ready && is_discord_exe(&rpc.exe);
        let rpc_exe = rpc.exe.as_str();
        let mut best: Option<CallInfo> = None;
        let mut witness = None;
        for (exe, label) in DISCORD_CLIENTS {
            let mine: Vec<&Sess> = ss.iter().filter(|s| s.exe == exe).collect();
            let cap_active = active_capture_for(exe, &ss);
            let (window_path, windows) = discord_windows.remove(exe).unwrap_or_default();
            let mut channel_proof = None;
            let (t, discord, discord_mic) = if rpc_ready && exe == rpc_exe {
                self.discord.remove(exe);
                if let Some(c) = &rpc.call {
                    channel_proof = handoff_key(exe, rpc.pid, format!("c:{}", c.channel_id));
                } else { self.clock.negative(exe); }
                match rpc.call.as_ref() {
                    Some(c) => (
                        Track { on: true, since: Some(c.since), last_capture: None },
                        DiscordStatus { deafened: c.self_deaf, can_toggle_mic: true, can_toggle_out: true, can_leave: true },
                        Some(c.self_mute),
                    ),
                    None => (Track::default(), DiscordStatus::default(), None),
                }
            } else {
                let mut call = self.discord.remove(exe).unwrap_or_default();
                let has_window = !windows.is_empty();
                let reading = if has_window || call.track.on || cap_active {
                    self.discord_reading(windows, &mut call, now)
                } else {
                    DiscordReading::default()
                };
                if reading.voice==Some(false) { self.clock.negative(exe); }
                let track = call.update(cap_active, &reading, now);
                let mic = call.mic_muted;
                let status = DiscordStatus { deafened: call.deafened, ..reading.status };
                if has_window || track.on || (cap_active && call.ended_in_uia) {
                    self.discord.insert(exe, call);
                }
                (track, status, mic)
            };
            if !t.on || best.is_some() {
                continue;
            }
            let caps: Vec<&&Sess> = mine.iter().filter(|s| s.capture).collect();
            let outs: Vec<&&Sess> = mine.iter().filter(|s| !s.capture).collect();
            let all_muted = |v: &[&&Sess]| !v.is_empty() && v.iter().all(|s| s.vol.as_ref().and_then(|x| unsafe { x.GetMute() }.ok()).map(|b| b.as_bool()).unwrap_or(false));
            let observed=Instant::now();
            let shown=self.clock.display(t.since.unwrap_or(now),observed,tick_ms(),channel_proof.as_ref());
            if let Some(k)=channel_proof {witness=Some((k,shown,observed));}
            let call = CallInfo {
                app: label.to_string(),
                exe: exe.to_string(),
                path: mine.first().map(|s| s.path.clone())
                    .or_else(|| (!window_path.is_empty()).then_some(window_path))
                    .or_else(|| (rpc_ready && exe == rpc_exe && !rpc.path.is_empty()).then(|| rpc.path.clone()))
                    .or_else(|| self.cur.as_ref().filter(|c| c.exe == exe).map(|c| c.path.clone()))
                    .unwrap_or_default(),
                since: shown,
                // Discord: 1) чтение кнопки микрофона через UIA (липкое), 2) мы сами заглушили захват,
                // 3) окно Discord скрыто (UIA не видит кнопок), но захват микрофона идёт: значит, не выключен.
                // Обратное (захвата нет = выключен) не выводим: так выглядит и режим «рация», и пауза.
                mic_muted: if is_discord_exe(exe) { discord_mic.or_else(|| all_muted(&caps).then_some(true)).or_else(|| cap_active.then_some(false)) } else { Some(all_muted(&caps)) },
                out_muted: discord.deafened || all_muted(&outs),
                has_out: !outs.is_empty(),
                discord,
            };
            best = Some(call);
        }
        if best.is_none() { self.clock.no_call(); }
        if let Ok(mut g)=LAST_WITNESS.lock() { *g=witness; }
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
        self.clock=handoff::Clock::default();
        if let Ok(mut g)=LAST_WITNESS.lock() { *g=None; }
        if self.ours.is_some() {
            let ss = self.sessions();
            self.restore(&ss);
        }
        self.discord.clear();
        if self.cur.take().is_some() {
            if let Ok(mut g) = STATE.lock() {
                *g = None;
            }
            notify();
        }
    }

    fn discord_action(&mut self, exe: &str, since: Instant, action: DiscordAction, hotkey: Option<Hotkey>) {
        let current = self.cur.as_ref().filter(|c| c.exe == exe && c.since == since && c.can_use_discord(action, hotkey));
        let Some(cur) = current else { return };
        let rpc = crate::discordrpc::snapshot();
        if rpc.link == crate::discordrpc::Link::Ready && rpc.exe == exe && rpc.call.is_some() {
            // команды идут в Discord напрямую; звук, отдельно заглушённый в Windows, возвращаем как раньше
            match action {
                DiscordAction::Mic => crate::discordrpc::toggle_mute(),
                DiscordAction::Out if cur.out_muted && !cur.discord.deafened => {
                    let since = cur.since;
                    self.toggle_session(since, false);
                }
                DiscordAction::Out => crate::discordrpc::toggle_deaf(),
                DiscordAction::Leave => crate::discordrpc::leave(),
            }
            return;
        }
        if action == DiscordAction::Out {
            self.discord_output(cur.clone(), hotkey);
            return;
        }
        let Some(call) = self.discord.get_mut(cur.exe.as_str()) else { return };
        if action == DiscordAction::Mic && hotkey.is_some_and(|key| key.send()) {
            // После отправки сочетания ждём состояния от Discord, чтобы не переключить микрофон дважды.
            call.mic_muted = None;
            return;
        }
        let button = call.controls.button(action).filter(|button| button.name().is_some_and(|name| match action {
            DiscordAction::Mic => mic_button_name(&name),
            DiscordAction::Leave => named(&name, LEAVE),
            DiscordAction::Out => false,
        }) && button.enabled());
        if let Some(button) = button {
            match button.press() {
                Ok(()) => return,
                Err(err) if err.code().0 as u32 == UIA_E_ELEMENTNOTAVAILABLE => call.controls.next_scan = None,
                Err(err) => {
                    crate::log(&format!("Discord: не удалось выполнить действие UI Automation: {err}"));
                    return;
                }
            }
        }
        if action == DiscordAction::Leave {
            let _ = hotkey.is_some_and(|key| key.send());
        }
    }

    fn discord_output(&mut self, cur: CallInfo, hotkey: Option<Hotkey>) {
        let Some(call) = self.discord.get_mut(cur.exe.as_str()) else { return };
        let panel = self.uia.as_ref().zip(call.controls.out.as_ref().map(|button| button.hwnd));
        let deafened = panel.and_then(|(uia, hwnd)| call.controls.current_mute_state(uia, hwnd, DiscordAction::Out));
        // Вывод, заглушённый отдельно в Windows, можно вернуть независимо от голосовой панели.
        if cur.out_muted && !cur.discord.deafened && deafened != Some(true) {
            self.toggle_session(cur.since, false);
            return;
        }
        let (Some((uia, hwnd)), Some(deafened)) = (panel, deafened) else {
            crate::log("Discord: не удалось прочитать состояние звука голосовой панели");
            return;
        };
        let mic_hotkey = discord_hotkey(DiscordAction::Mic);
        let (out_key, mic_key) = if hotkey == mic_hotkey { (None, None) } else { (hotkey, mic_hotkey) };
        let want = !deafened;
        if !call.controls.set_muted(uia, hwnd, DiscordAction::Out, want, out_key) {
            crate::log("Discord: голосовая панель не подтвердила изменение звука");
            return;
        }
        // Даём голосовой панели показать изменение микрофона, которое Discord сделал сам.
        if !call.controls.wait_for_mute(uia, hwnd, DiscordAction::Mic, want, DISCORD_LINKED_MIC_WAIT)
            && !call.controls.set_muted(uia, hwnd, DiscordAction::Mic, want, mic_key)
        {
            crate::log("Discord: голосовая панель не подтвердила состояние микрофона");
        }
    }

    /// Переключить микрофон (mic=true) или звук программы звонка.
    fn toggle_session(&mut self, since: Instant, mic: bool) {
        let Some(cur) = self.cur.clone().filter(|c| c.since == since) else { return };
        // Discord без сочетания и без доступа к своей кнопке: глушим его захват звука в Windows.
        let want = !(if mic { cur.mic_muted == Some(true) } else { cur.out_muted });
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
    }
}

/// Открыть раздел после появления настроек Discord. Вызывается из потока действия меню.
pub fn select_discord_voice_settings(hwnd: isize) {
    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if com.is_err() {
        return;
    }
    let select = || -> Option<()> {
        let uia = DiscordUia::new().ok()?;
        let names = DiscordUia::name_condition(&uia.client, &[VOICE_SETTINGS]).ok()?;
        let hwnd = HWND(hwnd as *mut _);
        for delay in [60, 120, 240] {
            std::thread::sleep(Duration::from_millis(delay));
            if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
                break;
            }
            let Ok(elements) = uia.find(hwnd, &names) else { continue };
            for element in elements {
                let button = UiaButton::new(hwnd, element);
                if button.enabled() && button.press().is_ok() {
                    return Some(());
                }
                if let Ok(selection) = unsafe { button.element.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId) } {
                    if unsafe { selection.Select() }.is_ok() {
                        return Some(());
                    }
                }
            }
        }
        None
    };
    let _ = select();
    unsafe { CoUninitialize() };
}

pub(crate) fn exe_path(pid: u32) -> String {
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
pub fn open_app(info: &CallInfo, origin: RECT) {
    let win = crate::winlist::list().into_iter().find(|w| w.exe.rsplit('\\').next().map(|n| n.eq_ignore_ascii_case(&info.exe)).unwrap_or(false));
    match win {
        Some(w) if info.is_discord() && crate::genie::restore_from_top(w.hwnd, origin) => {}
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

    /// Отправить сочетание через SendInput. Возвращает true, если дошло нажатие основной клавиши.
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
        // После принятия основной клавиши Discord уже мог выполнить действие.
        sent >= keys.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_source_rejects_foreign_and_unattributable_sessions() {
        for name in ["telegram.exe", "ayugram.exe", "chrome.exe", "audiodg.exe", "", "discord_helper.exe"] {
            assert!(!is_discord_exe(name), "{name}");
        }
        for (exe, _) in DISCORD_CLIENTS { assert!(is_discord_exe(exe)); }
        assert_eq!(single_owner_pid(0, 42), Some(42));
        assert_eq!(single_owner_pid(0x0889000d, 42), None); // shared session
        assert_eq!(single_owner_pid(0, 0), None);
        assert_eq!(single_owner_pid(-1, 42), None);
    }

    #[test]
    fn unrelated_capture_cannot_start_or_sustain_a_discord_call() {
        let start = Instant::now();
        let mut call = DiscordCall::default();
        let muted = DiscordReading { mic: Some(true), ..Default::default() };
        let sess = |exe: &str, capture, active| Sess { exe: exe.into(), path: String::new(), capture, active, vol: None };
        let ex = "discord.exe";
        let other = [sess("telegram.exe", true, true), sess(ex, true, false), sess(ex, false, true)];
        let mixed = [sess("telegram.exe", true, true), sess(ex, true, true)];
        assert!(!call.update(active_capture_for(ex, &other), &muted, start).on);
        assert!(call.update(active_capture_for(ex, &mixed), &muted, start).on);
        assert!(call.update(active_capture_for(ex, &other), &muted, start + DISCORD_POLL).on);
        assert!(!call.update(active_capture_for(ex, &other), &muted, start + DISCORD_POLL + DISCORD_END_GRACE).on);
    }

    #[test]
    fn discord_end_ignores_lingering_capture_after_voice_disconnect() {
        let now = Instant::now();
        let mut call = DiscordCall::default();
        let connected = DiscordReading { voice: Some(true), ..Default::default() };
        let disconnected = DiscordReading { voice: Some(false), ..Default::default() };
        assert!(call.update(true, &connected, now).on);
        let first_loss = now + DISCORD_POLL;
        assert!(call.update(true, &disconnected, first_loss).on);
        assert!(call.update(true, &connected, first_loss + DISCORD_POLL).on);
        let second_loss = first_loss + DISCORD_END_GRACE;
        assert!(call.update(true, &disconnected, second_loss).on);
        let end = second_loss + DISCORD_END_GRACE;
        assert!(!call.update(true, &disconnected, end).on);
        assert!(!call.update(true, &disconnected, end + DISCORD_POLL).on);
        assert_eq!(call.update(true, &connected, end + DISCORD_END_GRACE).since, Some(end + DISCORD_END_GRACE));
    }

    #[test]
    fn discord_deafened_without_capture_stays_until_voice_disconnects() {
        let now = Instant::now();
        let mut call = DiscordCall::default();
        let reading = DiscordReading {
            voice: Some(true),
            out: Some(true),
            ..Default::default()
        };
        assert!(call.update(true, &reading, now).on);
        assert!(call.update(false, &reading, now + DISCORD_POLL).on);
        let absent = DiscordReading::default();
        assert!(call.update(false, &absent, now + DISCORD_END_GRACE).on);
        assert!(!call.update(false, &absent, now + DISCORD_END_GRACE * 2).on);
    }

    #[test]
    fn discord_voice_panel_starts_call_without_audio_sessions() {
        let now = Instant::now();
        let mut call = DiscordCall::default();
        let connected = DiscordReading { voice: Some(true), out: Some(true), ..Default::default() };
        assert_eq!(call.update(false, &connected, now).since, Some(now));
        assert!(call.deafened);
        assert!(call.update(false, &connected, now + DISCORD_END_GRACE).on);
    }

    #[test]
    fn discord_aria_mute_state() {
        assert_eq!(aria_muted("label=Mute;checked=true"), Some(true));
        assert_eq!(aria_muted("aria-pressed=false"), Some(false));
        assert_eq!(aria_muted("checked=mixed; disabled=false"), None);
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
