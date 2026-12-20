//! Действия программ без родного меню (браузеры, Electron, Qt): в строке меню и в меню дока.
//! Таблица по имени exe. Действие = вывести окно программы вперёд и послать её сочетание клавиш
//! (SendInput), либо открыть ссылку (tg://settings). Перед каждым сочетанием проверяем, что впереди
//! именно это окно: чужой программе клавиши не уйдут. Никаких хуков и инъекций.
//!
//! Откуда сочетания: браузеры и Проводник по справке Chrome/Edge/Firefox/Яндекса и Windows;
//! Claude: меню в app.asar установленной версии (CmdOrCtrl+N/K/B/,); Telegram/AyuGram:
//! tdata/shortcuts-default.json; Discord и VS Code по их спискам горячих клавиш.
//! Сомнительные помечены doubt: true (список в отчёте menubar.md).

use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::calls::{self, DiscordAction};

/// Первый и последний id пунктов действий в меню дока (jumplist занимает 2000..2099).
pub const DOCK_FIRST: u32 = 2100;
pub const DOCK_LAST: u32 = 2199;

/// Одно нажатие: модификаторы + клавиша (виртуальный код).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chord {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub vk: u16,
}

#[derive(Clone, Copy, Debug)]
pub enum How {
    /// сочетания по очереди (аккорд Ctrl+K Ctrl+O это два элемента)
    Keys(&'static [Chord]),
    /// открыть ссылку программы (ShellExecute)
    Uri(&'static str),
    Discord(DiscordAction),
    OpenDiscord,
    DiscordVoiceSettings,
}

#[derive(Clone, Copy, Debug)]
pub struct AppAction {
    /// заголовок меню в строке меню («Файл», «История»...); «Окно» вливается в общее меню «Окно»
    pub menu: &'static str,
    pub label: &'static str,
    pub glyph: char,
    pub how: How,
    /// после нажатия вернуть фокус окну, которое было впереди (микрофон Discord и т.п.)
    pub background: bool,
    /// сочетание не проверено по документации этой версии программы
    pub doubt: bool,
    /// Действие только для строки меню. Контекстное меню дока остаётся компактным.
    pub menubar_only: bool,
}

const fn ctrl(vk: u8) -> Chord {
    Chord { ctrl: true, shift: false, alt: false, vk: vk as u16 }
}
const fn ctrl_shift(vk: u8) -> Chord {
    Chord { ctrl: true, shift: true, alt: false, vk: vk as u16 }
}
const fn ctrl_alt(vk: u8) -> Chord {
    Chord { ctrl: true, shift: false, alt: true, vk: vk as u16 }
}
const fn plain(vk: VIRTUAL_KEY) -> Chord {
    Chord { ctrl: false, shift: false, alt: false, vk: vk.0 }
}

const VK_COMMA: u8 = 0xBC;
const VK_EQUALS: u8 = 0xBB;
const VK_MINUS: u8 = 0xBD;
const VK_SLASH: u8 = 0xBF;
const VK_LBRACKET: u8 = 0xDB;
const VK_RBRACKET: u8 = 0xDD;

const fn keys(menu: &'static str, label: &'static str, glyph: char, k: &'static [Chord]) -> AppAction {
    AppAction { menu, label, glyph, how: How::Keys(k), background: false, doubt: false, menubar_only: false }
}
const fn doubtful(a: AppAction) -> AppAction {
    AppAction { doubt: true, ..a }
}
const fn menubar_only(a: AppAction) -> AppAction {
    AppAction { menubar_only: true, ..a }
}

// значки Segoe Fluent Icons / MDL2
const G_ADD: char = '\u{E710}';
const G_NEWWIN: char = '\u{E8A7}';
const G_PRIVATE: char = '\u{E727}';
const G_UNDO: char = '\u{E7A7}';
const G_HISTORY: char = '\u{E81C}';
const G_DOWNLOAD: char = '\u{E896}';
const G_SEARCH: char = '\u{E721}';
const G_SETTINGS: char = '\u{E713}';
const G_CHAT: char = '\u{E8BD}';
const G_CMD: char = '\u{E756}';
const G_FILE: char = '\u{E8A5}';
const G_FOLDER: char = '\u{E838}';
const G_SIDEBAR: char = '\u{E700}';
const G_MAIL: char = '\u{E715}';
const G_MIC: char = '\u{E720}';
const G_VOLUME: char = '\u{E767}';
const G_PEOPLE: char = '\u{E716}';
const G_SAVED: char = '\u{E734}';
const G_ARCHIVE: char = '\u{E7B8}';

const fn browser_actions(private: &'static str, private_keys: &'static [Chord], downloads: &'static [Chord]) -> [AppAction; 10] {
    [
        keys("Файл", "Новое окно", G_NEWWIN, const { &[ctrl(b'N')] }),
        keys("Файл", private, G_PRIVATE, private_keys),
        menubar_only(keys("Вид", "Обновить страницу", '\u{E72C}', const { &[ctrl(b'R')] })),
        keys("История", "История", G_HISTORY, const { &[ctrl(b'H')] }),
        keys("Вкладки", "Новая вкладка", G_ADD, const { &[ctrl(b'T')] }),
        keys("Вкладки", "Вернуть закрытую вкладку", G_UNDO, const { &[ctrl_shift(b'T')] }),
        menubar_only(keys("Вкладки", "Следующая вкладка", '\u{E72A}', const { &[ctrl(VK_TAB.0 as u8)] })),
        menubar_only(keys("Вкладки", "Предыдущая вкладка", '\u{E72B}', const { &[ctrl_shift(VK_TAB.0 as u8)] })),
        menubar_only(keys("Вкладки", "Закрыть вкладку", '\u{E711}', const { &[ctrl(b'W')] })),
        keys("Окно", "Загрузки", G_DOWNLOAD, downloads),
    ]
}

static CHROMIUM: [AppAction; 10] = browser_actions("Новое окно инкогнито", &[ctrl_shift(b'N')], &[ctrl(b'J')]);
static EDGE: [AppAction; 10] = browser_actions("Новое окно InPrivate", &[ctrl_shift(b'N')], &[ctrl(b'J')]);
static FIREFOX: [AppAction; 10] = browser_actions("Новое приватное окно", &[ctrl_shift(b'P')], &[ctrl_shift(b'Y')]);

/// Claude (настольный): сочетания из меню app.asar (CmdOrCtrl+N «New Chat/Task/Session», +K, +B, +,).
static CLAUDE: [AppAction; 4] = [
    keys("Файл", "Новый чат", G_CHAT, &[ctrl(b'N')]),
    keys("Файл", "Палитра чатов", G_CMD, &[ctrl(b'K')]),
    keys("Вид", "Боковая панель", G_SIDEBAR, &[ctrl(b'B')]),
    keys("Вид", "Настройки", G_SETTINGS, &[ctrl(VK_COMMA)]),
];

/// Штатные Windows-привязки Electron из реестра команд установленного OpenAI.Codex.
/// Все новые действия остаются только в верхней строке; нижний док не меняется.
static CODEX_DESKTOP: [AppAction; 19] = [
    menubar_only(keys("Чат", "Новый чат", G_CHAT, &[ctrl(b'N')])),
    menubar_only(keys("Чат", "Временный чат", G_CHAT, &[ctrl_shift(b'N')])),
    menubar_only(keys("Чат", "Чат без проекта", G_CHAT, &[ctrl_alt(b'O')])),
    menubar_only(keys("Чат", "Переименовать чат…", G_CHAT, &[ctrl_alt(b'R')])),
    menubar_only(keys("Чат", "Закрепить или открепить чат", G_SAVED, &[ctrl_alt(b'P')])),
    menubar_only(keys("Чат", "Скопировать ссылку на чат", G_CHAT, &[ctrl_alt(b'L')])),
    menubar_only(keys("Проект", "Открыть папку…", G_FOLDER, &[ctrl(b'O')])),
    menubar_only(keys("Проект", "Найти файл…", G_FILE, &[ctrl(b'P')])),
    menubar_only(keys("Проект", "Открыть терминал", G_CMD, &[ctrl(b'J')])),
    menubar_only(keys("Проект", "Панель изменений", G_FILE, &[ctrl_alt(b'B')])),
    menubar_only(keys("Вкладки", "Новая вкладка", G_ADD, &[ctrl(b'T')])),
    menubar_only(keys("Вкладки", "Предыдущая вкладка", G_UNDO, &[ctrl_shift(VK_LBRACKET)])),
    menubar_only(keys("Вкладки", "Следующая вкладка", G_HISTORY, &[ctrl_shift(VK_RBRACKET)])),
    menubar_only(keys("Вид", "Палитра команд…", G_CMD, &[ctrl(b'K')])),
    menubar_only(keys("Вид", "Поиск в текущем виде", G_SEARCH, &[ctrl(b'F')])),
    menubar_only(keys("Вид", "Боковая панель", G_SIDEBAR, &[ctrl(b'B')])),
    menubar_only(keys("Вид", "Панель навигации", G_SIDEBAR, &[ctrl_shift(b'E')])),
    menubar_only(keys("Вид", "Настройки…", G_SETTINGS, &[ctrl(VK_COMMA)])),
    menubar_only(keys("Вид", "Сочетания клавиш…", G_CMD, &[ctrl(VK_SLASH)])),
];

/// VS Code: новый чат Copilot = открыть чат (Ctrl+Alt+I) и новый чат в нём (Ctrl+N в фокусе чата).
static VSCODE: [AppAction; 4] = [
    doubtful(keys("Агент", "Новый чат агента", G_CHAT, &[ctrl_alt(b'I'), ctrl(b'N')])),
    keys("Файл", "Новый файл", G_FILE, &[ctrl(b'N')]),
    keys("Файл", "Открыть папку…", G_FOLDER, &[ctrl(b'K'), ctrl(b'O')]),
    keys("Вид", "Палитра команд", G_CMD, &[ctrl_shift(b'P')]),
];

/// Antigravity IDE (на основе VS Code): Ctrl+L открывает панель агента, новый разговор Ctrl+Shift+L (не проверено).
static ANTIGRAVITY_IDE: [AppAction; 5] = [
    doubtful(keys("Агент", "Новый чат агента", G_CHAT, &[ctrl_shift(b'L')])),
    keys("Агент", "Панель агента", G_SIDEBAR, &[ctrl(b'L')]),
    keys("Файл", "Новый файл", G_FILE, &[ctrl(b'N')]),
    keys("Файл", "Открыть папку…", G_FOLDER, &[ctrl(b'K'), ctrl(b'O')]),
    keys("Вид", "Палитра команд", G_CMD, &[ctrl_shift(b'P')]),
];

/// Antigravity 2.0 (отдельное приложение): по его справке New Conversation Ctrl+N, Focus Input Ctrl+L.
// Windows: https://antigravity.google/docs/cheatsheet/; окно/масштаб: dist/menu.js, Antigravity 2.34.
static ANTIGRAVITY_APP: [AppAction; 18] = [
    keys("Агент", "Новый чат агента", G_CHAT, &[ctrl(b'N')]),
    keys("Агент", "К полю ввода", G_CMD, &[ctrl(b'L')]),
    menubar_only(keys("Агент", "Поиск чатов…", G_CHAT, &[ctrl(b'K')])),
    menubar_only(keys("Агент", "Выбор модели…", G_CMD, &[ctrl(VK_SLASH)])),
    menubar_only(keys("Поиск", "Найти файл…", G_FILE, &[ctrl(b'P')])),
    menubar_only(keys("Поиск", "Палитра команд…", G_CMD, &[ctrl_shift(b'P')])),
    menubar_only(keys("Поиск", "Найти проект…", G_FOLDER, &[ctrl_shift(b'K')])),
    menubar_only(keys("Поиск", "Поиск по коду проекта", G_SEARCH, &[ctrl_shift(b'F')])),
    menubar_only(keys("Поиск", "Найти в чате или файле", G_SEARCH, &[ctrl(b'F')])),
    menubar_only(keys("Вид", "Назад", G_UNDO, &[ctrl(VK_LBRACKET)])),
    menubar_only(keys("Вид", "Вперёд", G_HISTORY, &[ctrl(VK_RBRACKET)])),
    menubar_only(keys("Вид", "Увеличить масштаб", G_ADD, &[ctrl(VK_EQUALS)])),
    menubar_only(keys("Вид", "Уменьшить масштаб", G_SEARCH, &[ctrl(VK_MINUS)])),
    menubar_only(keys("Вид", "Масштаб 100%", G_NEWWIN, &[ctrl(b'0')])),
    menubar_only(keys("Вид", "Настройки…", G_SETTINGS, &[ctrl(VK_COMMA)])),
    menubar_only(keys("Вид", "Поиск по настройкам…", G_SETTINGS, &[ctrl_alt(VK_COMMA)])),
    menubar_only(keys("Вид", "Сочетания клавиш…", G_CMD, &[ctrl_shift(VK_SLASH)])),
    menubar_only(keys("Окно", "Новое окно", G_NEWWIN, &[ctrl_shift(b'N')])),
];

const DISCORD_SETTINGS_KEYS: &[Chord] = &[ctrl(VK_COMMA)];

const fn discord(label: &'static str, glyph: char, how: How) -> AppAction {
    AppAction { how, ..keys("Звонок", label, glyph, &[]) }
}

static DISCORD: [AppAction; 8] = [
    keys("Вид", "Поиск", G_SEARCH, &[ctrl(b'K')]),
    keys("Вид", "Поиск в канале", G_SEARCH, &[ctrl(b'F')]),
    keys("Вид", "Входящие", G_MAIL, &[ctrl(b'I')]),
    discord("Микрофон вкл/выкл", G_MIC, How::Discord(DiscordAction::Mic)),
    discord("Не слышать", G_VOLUME, How::Discord(DiscordAction::Out)),
    menubar_only(discord("Отключиться от голосового канала", '\u{E778}', How::Discord(DiscordAction::Leave))),
    menubar_only(discord("Открыть Discord", G_NEWWIN, How::OpenDiscord)),
    menubar_only(discord("Настройки голоса и видео", G_SETTINGS, How::DiscordVoiceSettings)),
];

/// Telegram и форки (AyuGram): shortcuts-default.json; у настроек сочетания нет, открываем ссылку tg://settings.
static TELEGRAM: [AppAction; 5] = [
    keys("Чаты", "Поиск", G_SEARCH, &[ctrl(b'F')]),
    keys("Чаты", "Избранное", G_SAVED, &[ctrl(b'0')]),
    keys("Чаты", "Контакты", G_PEOPLE, &[ctrl(b'J')]),
    keys("Чаты", "Архив", G_ARCHIVE, &[ctrl(b'9')]),
    doubtful(AppAction { how: How::Uri("tg://settings"), ..keys("Чаты", "Настройки", G_SETTINGS, &[]) }),
];

static EXPLORER: [AppAction; 2] = [keys("Файл", "Новое окно", G_NEWWIN, &[ctrl(b'N')]), keys("Файл", "Новая вкладка", G_ADD, &[ctrl(b'T')])];

// Настройки и выход доступны в меню Roblox, которое открывается клавишей Esc.
static ROBLOX: [AppAction; 2] = [
    menubar_only(keys("Игра", "Меню игры и настройки", G_SETTINGS, &[plain(VK_ESCAPE)])),
    menubar_only(keys("Окно", "Полноэкранный режим", G_NEWWIN, &[plain(VK_F11)])),
];

/// В поставке OpenAI.Codex основное окно называется ChatGPT.exe (ранее Codex.exe).
/// Не регистрируем имя глобально: консольный app/resources/codex.exe и другое ПО не подходят.
pub fn is_codex_desktop(path: &str) -> bool {
    let mut parts = path.rsplit(['\\', '/']);
    let (Some(file), Some(app), Some(package)) = (parts.next(), parts.next(), parts.next()) else { return false };
    let package = package.to_ascii_lowercase();
    app.eq_ignore_ascii_case("app") && (file.eq_ignore_ascii_case("ChatGPT.exe") || file.eq_ignore_ascii_case("Codex.exe"))
        && package.starts_with("openai.codex_") && package.ends_with("__2p2nqsd0c76g0")
}

// У некоторых установок обе папки называются по-разному, но содержат один и тот же Hub.
// Известная раскладка пакета важнее названия каталога; для старых сборок оставляем fallback.
fn antigravity_ide_layout(legacy_hint: bool, has_editor_product: bool, has_hub_asar: bool) -> bool {
    has_editor_product || (!has_hub_asar && legacy_hint)
}

fn antigravity_is_ide(path: &str, low: &str) -> bool {
    let hint = low.contains("antigravity ide") || low.contains("\\resources\\app\\") || low.contains("/resources/app/");
    // Не опрашиваем сетевые пути или текущую папку по одному имени процесса.
    if low.starts_with("\\\\") || low.starts_with("//") { return hint; }
    let exe = std::path::Path::new(path);
    let Some(parent) = exe.parent().filter(|_| exe.is_absolute()) else { return hint };
    let resources = parent.join("resources");
    antigravity_ide_layout(hint, resources.join("app/product.json").is_file(), resources.join("app.asar").is_file())
}

/// Действия для программы по полному пути exe (или просто имени файла).
pub fn for_exe(exe_path: &str) -> &'static [AppAction] {
    let low = exe_path.to_lowercase();
    let file = low.rsplit(['\\', '/']).next().unwrap_or(&low);
    match file {
        "chrome.exe" | "browser.exe" | "brave.exe" | "vivaldi.exe" | "opera.exe" | "chromium.exe" | "thorium.exe" => &CHROMIUM,
        "msedge.exe" => &EDGE,
        "firefox.exe" | "librewolf.exe" | "waterfox.exe" | "floorp.exe" | "zen.exe" => &FIREFOX,
        "chatgpt.exe" | "codex.exe" if is_codex_desktop(exe_path) => &CODEX_DESKTOP,
        "claude.exe" => &CLAUDE,
        "code.exe" | "code - insiders.exe" | "vscodium.exe" | "cursor.exe" | "windsurf.exe" => &VSCODE,
        "antigravity.exe" => {
            // у IDE и у Antigravity 2.0 один и тот же exe, различаем по папке установки
            if antigravity_is_ide(exe_path, &low) {
                &ANTIGRAVITY_IDE
            } else {
                &ANTIGRAVITY_APP
            }
        }
        "discord.exe" | "discordcanary.exe" | "discordptb.exe" => &DISCORD,
        "telegram.exe" | "ayugram.exe" | "kotatogram.exe" | "64gram.exe" | "materialgram.exe" => &TELEGRAM,
        "explorer.exe" => &EXPLORER,
        "robloxplayerbeta.exe" => &ROBLOX,
        _ => &[],
    }
}

fn key_name(vk: u16) -> String {
    match vk {
        vk if vk == VK_ESCAPE.0 => "Esc".into(),
        vk if vk == VK_F11.0 => "F11".into(),
        0x09 => "Tab".into(),
        0xBC => ",".into(),
        0xBB => "=".into(),
        0xBD => "-".into(),
        0xBF => "/".into(),
        0xDB => "[".into(),
        0xDD => "]".into(),
        0x30..=0x39 | 0x41..=0x5A => char::from(vk as u8).to_string(),
        _ => format!("#{vk:02X}"),
    }
}

impl Chord {
    pub fn text(&self) -> String {
        let mut s = String::new();
        if self.ctrl {
            s.push_str("Ctrl+");
        }
        if self.alt {
            s.push_str("Alt+");
        }
        if self.shift {
            s.push_str("Shift+");
        }
        s + &key_name(self.vk)
    }
}

impl AppAction {
    /// Подпись справа в меню: «Ctrl+Shift+T», аккорд через пробел.
    pub fn hint(&self) -> String {
        match self.how {
            How::Keys(k) => k.iter().map(|c| c.text()).collect::<Vec<_>>().join(" "),
            How::DiscordVoiceSettings => DISCORD_SETTINGS_KEYS[0].text(),
            _ => String::new(),
        }
    }

    pub fn enabled(&self, hwnd: isize, exe_path: &str) -> bool {
        let has_window = || hwnd != 0 && unsafe { IsWindow(Some(HWND(hwnd as *mut _))).as_bool() };
        match self.how {
            How::Discord(action) => has_window() && discord_call(exe_path).is_some_and(|call| call.can_use_discord(action, calls::discord_hotkey(action))),
            How::OpenDiscord | How::DiscordVoiceSettings => has_window(),
            _ => true,
        }
    }
}

fn discord_call(exe_path: &str) -> Option<calls::CallInfo> {
    let exe = exe_path.rsplit(['\\', '/']).next()?;
    calls::snapshot().filter(|call| call.is_discord() && call.exe.eq_ignore_ascii_case(exe))
}

/// Заголовки меню действий по порядку (без «Окно»: те пункты идут в общее меню «Окно»).
pub fn menus(acts: &[AppAction]) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    for a in acts {
        if a.menu != "Окно" && !out.contains(&a.menu) {
            out.push(a.menu);
        }
    }
    out
}

fn norm(s: &str) -> String {
    s.to_lowercase().replace('ё', "е").chars().filter(|c| c.is_alphanumeric()).collect()
}

/// Пункты для меню дока: (id, действие). Пропускаем то, что уже есть в меню (задачи списка переходов,
/// «Новое окно» дока): сравнение без регистра и знаков, «в режиме инкогнито» тоже считается дублем.
pub fn dock_items(exe_path: &str, taken: &[String]) -> Vec<(u32, &'static AppAction)> {
    let taken: Vec<String> = taken.iter().map(|t| norm(t)).filter(|t| !t.is_empty()).collect();
    let dup = |label: &str| {
        let l = norm(label);
        // «Новое окно инкогнито» и «Новое окно в режиме инкогнито» из списка переходов Chrome
        let key = |s: &str| s.replace("врежиме", "").replace("вкладку", "вкладка");
        taken.iter().any(|t| key(t) == key(&l))
    };
    for_exe(exe_path)
        .iter()
        .enumerate()
        .filter(|(_, a)| !a.menubar_only && !dup(a.label))
        .take((DOCK_LAST - DOCK_FIRST + 1) as usize)
        .map(|(i, a)| (DOCK_FIRST + i as u32, a))
        .collect()
}

/// Пункт меню дока выбран: id из dock_items, окно программы hwnd.
pub fn dock_command(id: u32, exe_path: &str, hwnd: isize) {
    if !(DOCK_FIRST..=DOCK_LAST).contains(&id) {
        return;
    }
    if let Some(a) = for_exe(exe_path).get((id - DOCK_FIRST) as usize) {
        run(hwnd, a);
    }
}

fn root_of(h: HWND) -> isize {
    unsafe { GetAncestor(h, GA_ROOT).0 as isize }
}

fn pid_of(h: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(h, Some(&mut pid));
    }
    pid
}

/// Впереди целевое окно или принадлежащее ему диалоговое окно.
fn front_is(target: isize, pid: u32) -> bool {
    let fg = unsafe { GetForegroundWindow() };
    if fg.0.is_null() || pid_of(fg) != pid {
        return false;
    }
    root_of(fg) == target || unsafe { GetAncestor(fg, GA_ROOTOWNER).0 as isize == target }
}

fn modifiers_held() -> bool {
    let down = |vk: VIRTUAL_KEY| unsafe { GetAsyncKeyState(vk.0 as i32) } as u16 & 0x8000 != 0;
    down(VK_SHIFT) || down(VK_CONTROL) || down(VK_MENU) || down(VK_LWIN) || down(VK_RWIN)
}

fn key_input(vk: u16, up: bool) -> INPUT {
    let scan = unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) } as u16;
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VIRTUAL_KEY(vk), wScan: scan, dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) }, time: 0, dwExtraInfo: 0 } },
    }
}

/// Нажатия одного сочетания: модификаторы вниз, клавиша, модификаторы вверх (в обратном порядке).
pub fn chord_inputs(c: &Chord) -> Vec<INPUT> {
    let mods: Vec<u16> = [(c.ctrl, VK_LCONTROL.0), (c.shift, VK_LSHIFT.0), (c.alt, VK_LMENU.0)].iter().filter(|m| m.0).map(|m| m.1).collect();
    let mut v = Vec::with_capacity(mods.len() * 2 + 2);
    for &m in &mods {
        v.push(key_input(m, false));
    }
    v.push(key_input(c.vk, false));
    v.push(key_input(c.vk, true));
    for &m in mods.iter().rev() {
        v.push(key_input(m, true));
    }
    v
}

/// Выполнить действие для окна hwnd: вывести окно вперёд (на UI-потоке) и в коротком потоке
/// дождаться, что оно впереди, потом послать клавиши. Ссылки открываются без активации.
pub fn run(hwnd: isize, a: &'static AppAction) {
    if a.doubt {
        // сочетание не сверено с документацией этой версии программы: в логе видно, если не сработало
        crate::log(&format!("действие программы «{}»: сочетание {} не проверено", a.label, a.hint()));
    }
    let k = match a.how {
        How::Uri(u) => {
            crate::log(&format!("действие программы: {} ({u})", a.label));
            crate::winlist::launch(u, "");
            return;
        }
        How::Discord(action) => {
            let h = HWND(hwnd as *mut _);
            if hwnd != 0 && unsafe { IsWindow(Some(h)).as_bool() } {
                let exe_path = calls::exe_path(pid_of(h));
                let hotkey = calls::discord_hotkey(action);
                if let Some(call) = discord_call(&exe_path).filter(|c| c.can_use_discord(action, hotkey)) {
                    calls::command(calls::Cmd::Discord(call.exe, call.since, action, hotkey));
                }
            }
            return;
        }
        How::OpenDiscord => {
            if a.enabled(hwnd, "") {
                crate::menu::finish_closing();
                crate::winlist::activate(hwnd);
            }
            return;
        }
        How::Keys(k) => k,
        How::DiscordVoiceSettings => DISCORD_SETTINGS_KEYS,
    };
    let h = HWND(hwnd as *mut _);
    if hwnd == 0 || !unsafe { IsWindow(Some(h)).as_bool() } {
        return;
    }
    let target = root_of(h);
    let pid = pid_of(h);
    if target == 0 || pid == 0 || !crate::winlist::is_on_current_desktop(HWND(target as *mut _)) {
        return;
    }
    crate::menu::finish_closing();
    let prev = unsafe { GetForegroundWindow() }.0 as isize;
    if !front_is(target, pid) {
        crate::winlist::activate(target);
    }
    let label = a.label;
    let back = a.background && prev != 0 && root_of(HWND(prev as *mut _)) != target;
    let voice_settings = matches!(a.how, How::DiscordVoiceSettings);
    let spawned = std::thread::Builder::new().name("appaction".into()).spawn(move || {
        if send_keys(target, pid, k, label, if back { prev } else { 0 }) && voice_settings && front_is(target, pid) {
            calls::select_discord_voice_settings(target);
        }
    });
    if spawned.is_err() {
        crate::log("действие программы: поток не создан");
    }
}

fn send_keys(target: isize, pid: u32, k: &'static [Chord], label: &str, restore: isize) -> bool {
    // окно впереди (до 600 мс) и пользователь не держит модификаторы (до 600 мс)
    let t0 = Instant::now();
    while !front_is(target, pid) {
        if t0.elapsed() > Duration::from_millis(600) {
            crate::log(&format!("действие программы «{label}»: окно не вышло вперёд, клавиши не посланы"));
            return false;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    // программе нужно мгновение принять фокус (Electron и Qt ставят фокус ввода не сразу)
    std::thread::sleep(Duration::from_millis(60));
    let t1 = Instant::now();
    while modifiers_held() {
        if t1.elapsed() >= Duration::from_millis(600) {
            crate::log(&format!("действие программы «{label}»: модификаторы удерживаются, клавиши не посланы"));
            return false;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    for (i, c) in k.iter().enumerate() {
        if !front_is(target, pid) {
            crate::log(&format!("действие программы «{label}»: окно ушло с переднего плана, остановлено"));
            return false;
        }
        let inp = chord_inputs(c);
        let sent = unsafe { SendInput(&inp, std::mem::size_of::<INPUT>() as i32) };
        if sent as usize != inp.len() {
            crate::log(&format!("действие программы «{label}»: SendInput принял {sent} из {}", inp.len()));
            return false;
        }
        if i + 1 < k.len() {
            std::thread::sleep(Duration::from_millis(40));
        }
    }
    if restore != 0 {
        std::thread::sleep(Duration::from_millis(120));
        if unsafe { IsWindow(Some(HWND(restore as *mut _))).as_bool() } {
            crate::winlist::activate(restore);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appactions_table() {
        for exe in ["browser.exe", "chrome.exe", "msedge.exe", "firefox.exe"] {
            let actions = for_exe(exe);
            assert_eq!(menus(actions), vec!["Файл", "Вид", "История", "Вкладки"]);
            let hints: Vec<_> = actions.iter().filter(|a| a.menu == "Вкладки").map(AppAction::hint).collect();
            assert_eq!(hints, ["Ctrl+T", "Ctrl+Shift+T", "Ctrl+Tab", "Ctrl+Shift+Tab", "Ctrl+W"]);
        }
        let discord = for_exe("C:\\x\\Discord.exe");
        assert!(matches!(discord[3].how, How::Discord(DiscordAction::Mic)));
        assert!(!discord[3].menubar_only && !discord[4].menubar_only);
        assert!(discord[5..].iter().all(|a| a.menubar_only));
        assert_eq!(discord[7].hint(), "Ctrl+,");
        assert_eq!(for_exe("code.exe")[2].hint(), "Ctrl+K Ctrl+O");
        assert_eq!(for_exe("Claude.exe")[3].hint(), "Ctrl+,");
        let roblox = for_exe("RobloxPlayerBeta.exe");
        assert_eq!(menus(roblox), ["Игра"]);
        assert_eq!(roblox.iter().map(AppAction::hint).collect::<Vec<_>>(), ["Esc", "F11"]);
        assert!(dock_items("RobloxPlayerBeta.exe", &[]).is_empty());
        assert!(for_exe("notepad.exe").is_empty());
        assert!(std::ptr::eq(for_exe("C:\\Users\\a\\AppData\\Local\\Programs\\Antigravity IDE\\Antigravity.exe"), &ANTIGRAVITY_IDE[..]));
        assert!(std::ptr::eq(for_exe("C:\\Users\\a\\AppData\\Local\\Programs\\antigravity\\Antigravity.exe"), &ANTIGRAVITY_APP[..]));
        // у каждой программы нет двух пунктов с одной подписью
        for t in [&CHROMIUM[..], &EDGE[..], &FIREFOX[..], &CLAUDE[..], &CODEX_DESKTOP[..], &VSCODE[..], &ANTIGRAVITY_IDE[..], &ANTIGRAVITY_APP[..], &DISCORD[..], &TELEGRAM[..], &EXPLORER[..], &ROBLOX[..]] {
            for (i, a) in t.iter().enumerate() {
                assert!(t.iter().skip(i + 1).all(|b| b.label != a.label), "{}", a.label);
            }
        }
    }

    #[test]
    fn coding_app_menus_stay_bound_to_desktop_windows() {
        let gui = r"C:\Program Files\WindowsApps\OpenAI.Codex_26.1.0.0_x64__2p2nqsd0c76g0\app\ChatGPT.exe";
        assert!(is_codex_desktop(gui));
        assert!(is_codex_desktop(&gui.replace("ChatGPT.exe", "Codex.exe")));
        for other in [r"C:\Other\ChatGPT.exe", "codex.exe", r"C:\Other\Codex.exe",
                      &gui.replace(r"\app\ChatGPT.exe", r"\app\resources\codex.exe")] {
            assert!(for_exe(other).is_empty(), "{other}");
        }
        let c = for_exe(gui);
        assert_eq!(menus(c), ["Чат", "Проект", "Вкладки", "Вид"]);
        assert!(dock_items(gui, &[]).is_empty());
        assert_eq!(c.iter().find(|a| a.label == "Панель изменений").unwrap().hint(), "Ctrl+Alt+B");
        let a = for_exe(r"C:\Apps\Antigravity\Antigravity.exe");
        assert_eq!(dock_items("antigravity.exe", &[]).len(), 2);
        assert_eq!(a.iter().find(|a| a.label == "Выбор модели…").unwrap().hint(), "Ctrl+/");
        assert_eq!(a.iter().find(|a| a.label == "Увеличить масштаб").unwrap().hint(), "Ctrl+=");
        for actions in [c, a] {
            for (i, action) in actions.iter().enumerate() {
                assert!(!action.doubt && !action.hint().contains('#'));
                assert!(actions[i+1..].iter().all(|other| other.hint() != action.hint()));
            }
        }
        assert!(!antigravity_ide_layout(true, false, true));
        assert!(antigravity_ide_layout(false, true, true));
        assert!(antigravity_ide_layout(true, false, false));
    }

    #[test]
    fn appactions_dock_dedup() {
        // список переходов Chrome: «Новое окно», «Новое окно в режиме инкогнито»; док: «Новое окно»
        let taken = vec!["Новое окно".to_string(), "Новое окно в режиме инкогнито".to_string(), "Закрыть".to_string()];
        let items = dock_items("chrome.exe", &taken);
        let labels: Vec<&str> = items.iter().map(|x| x.1.label).collect();
        assert_eq!(labels, vec!["История", "Новая вкладка", "Вернуть закрытую вкладку", "Загрузки"]);
        assert_eq!(items[0].0, DOCK_FIRST + 3);
        assert_eq!(items[1].0, DOCK_FIRST + 4);
    }

    #[test]
    fn appactions_inputs() {
        let How::Keys(chords) = CHROMIUM[1].how else { panic!("Ожидалось сочетание клавиш") };
        let v = chord_inputs(&chords[0]);
        assert_eq!(v.len(), 6);
        unsafe {
            assert_eq!(v[0].Anonymous.ki.wVk, VK_LCONTROL);
            assert_eq!(v[1].Anonymous.ki.wVk, VK_LSHIFT);
            assert_eq!(v[2].Anonymous.ki.wVk.0, b'N' as u16);
            assert_eq!(v[3].Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);
            assert_eq!(v[4].Anonymous.ki.wVk, VK_LSHIFT);
            assert_eq!(v[5].Anonymous.ki.wVk, VK_LCONTROL);
            assert_eq!(v[4].Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);
            assert_eq!(v[5].Anonymous.ki.dwFlags, KEYEVENTF_KEYUP);
        }
    }
}
