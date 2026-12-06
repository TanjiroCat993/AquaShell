//! Микшер приложений: стеклянная панель под строкой меню со списком звуковых сессий устройства
//! вывода по умолчанию (IAudioSessionManager2). Строка на приложение (сессии одного exe вместе):
//! значок, имя, ползунок, кнопка выключения звука; колесо над строкой меняет громкость приложения.
//! Сверху общая громкость. Открывается из центра управления и правым кликом по значку звука.
//! Пока окно открыто, список перечитывается раз в секунду (таймер только у открытого окна);
//! кадры рисуются только при изменениях, вводе и пружинах.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::{w, Interface, Result, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::anim::Spring;
use crate::ccenter::{
    self as cc, circle_rect, draw_mute_raw, draw_round_raw, draw_slider_raw, inflate, inside, pct, place, render_panel, retune, slider_zone, white, window_rect, Bg,
    PanelView, Res, WheelAcc, AQUA_CTX, G_SETTINGS, G_SPEAKER, HOVER_RESPONSE, IDLE_FPS, MARGIN, TOGGLE_GUARD,
};
use crate::dockglass::{Backdrop, WM_APP_BACKDROP};
use crate::gfx::rect;

const CLASS: PCWSTR = w!("AquaShellMixer");
/// Внутреннее: закрыть сразу (после паники). Шлётся только своему окну.
const WM_MX_KILL: u32 = 0x8000 + 0x3F4;
/// Общая громкость поменялась (уведомление ccenter или наш шаг).
const WM_MX_AUDIO: u32 = 0x8000 + 0x42;
/// Фоновый поток дочитал имена и значки приложений.
const WM_MX_META: u32 = 0x8000 + 0x43;
const WM_MOUSELEAVE: u32 = 0x02A3;
/// таймер перечитывания сессий (только пока окно открыто)
const T_POLL: usize = 1;
const POLL_MS: u32 = 1000;

// раскладка (логические пиксели)
const MW: f32 = 320.0;
const MASTER_TOP: f32 = 38.0;
const ROW_H: f32 = 50.0;
const APP_LABEL: f32 = MASTER_TOP + ROW_H + 8.0;
const APP_TOP: f32 = APP_LABEL + 22.0;
const MAX_ROWS: usize = 10;
/// значки приложений грузим такого размера (физические пиксели), рисуем в 28 логических
const ICON_PX: u32 = 64;
/// пока человек крутит или тянет, перечитанное значение не перебивает ползунок
const HOLD: Duration = Duration::from_millis(700);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hit {
    MasterSlider,
    MasterMute,
    Settings,
    Slider(usize),
    Mute(usize),
}

const N_HIT: usize = 3 + 2 * MAX_ROWS;

impl Hit {
    fn idx(self) -> usize {
        match self {
            Hit::MasterSlider => 0,
            Hit::MasterMute => 1,
            Hit::Settings => 2,
            Hit::Slider(i) => 3 + i.min(MAX_ROWS - 1),
            Hit::Mute(i) => 3 + MAX_ROWS + i.min(MAX_ROWS - 1),
        }
    }
}

fn rows_shown(n: usize) -> usize {
    n.clamp(1, MAX_ROWS)
}

fn panel_size(n: usize) -> (f32, f32) {
    (MW, footer_rect(n).bottom + 6.0)
}

fn master_rect() -> D2D_RECT_F {
    rect(6.0, MASTER_TOP, MW - 6.0, MASTER_TOP + ROW_H)
}

fn row_rect(i: usize) -> D2D_RECT_F {
    let y = APP_TOP + i as f32 * ROW_H;
    rect(6.0, y, MW - 6.0, y + ROW_H)
}

fn sep_y(n: usize) -> f32 {
    APP_TOP + rows_shown(n) as f32 * ROW_H + 5.0
}

fn footer_rect(n: usize) -> D2D_RECT_F {
    let y = sep_y(n) + 5.0;
    rect(6.0, y, MW - 6.0, y + 32.0)
}

/// Дорожка ползунка строки: (x0, x1, cy).
fn row_slider(rc: D2D_RECT_F) -> (f32, f32, f32) {
    (rc.left + 52.0, rc.right - 58.0, rc.top + 35.0)
}

fn row_mute(rc: D2D_RECT_F) -> (f32, f32) {
    (rc.right - 24.0, (rc.top + rc.bottom) / 2.0)
}

fn row_icon(rc: D2D_RECT_F) -> D2D_RECT_F {
    let cy = (rc.top + rc.bottom) / 2.0;
    rect(rc.left + 12.0, cy - 14.0, rc.left + 40.0, cy + 14.0)
}

fn zones(n: usize) -> Vec<(Hit, D2D_RECT_F)> {
    let mut z = Vec::new();
    let m = master_rect();
    z.push((Hit::MasterMute, circle_rect(row_mute(m), 15.0)));
    let (x0, x1, cy) = row_slider(m);
    z.push((Hit::MasterSlider, slider_zone(x0, x1, cy)));
    for i in 0..n.min(MAX_ROWS) {
        let rc = row_rect(i);
        z.push((Hit::Mute(i), circle_rect(row_mute(rc), 15.0)));
        let (x0, x1, cy) = row_slider(rc);
        z.push((Hit::Slider(i), slider_zone(x0, x1, cy)));
    }
    z.push((Hit::Settings, footer_rect(n)));
    z
}

fn hit_test(n: usize, x: f32, y: f32) -> Option<Hit> {
    zones(n).into_iter().find(|(_, rc)| inside(*rc, x, y)).map(|(h, _)| h)
}

/// Над какой строкой колесо: None = общая громкость (шапка и её строка), Some(i) = приложение.
fn wheel_target(n: usize, x: f32, y: f32) -> Option<Option<usize>> {
    if x < 0.0 || x >= MW {
        return None;
    }
    if y < APP_LABEL {
        return Some(None);
    }
    (0..n.min(MAX_ROWS)).find(|&i| inside(row_rect(i), x, y)).map(Some)
}

// ---------------- сессии звука ----------------

/// Приложение со звуком: все его сессии на устройстве вывода по умолчанию.
#[derive(Clone)]
struct Group {
    /// путь exe в нижнем регистре, "#system" для системных звуков, "#pid N" если путь не прочитался
    key: String,
    path: String,
    system: bool,
    /// имя из самой сессии (если приложение его задало)
    session_name: String,
    vols: Vec<ISimpleAudioVolume>,
    vol: f32,
    mute: bool,
}

fn exe_path(pid: u32) -> String {
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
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

fn take_pwstr(p: PWSTR) -> String {
    unsafe {
        if p.0.is_null() {
            return String::new();
        }
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

/// Все живые сессии (активные и тихие, без истёкших и без нас), сгруппированные по exe.
fn read_groups(en: &IMMDeviceEnumerator) -> Result<Vec<Group>> {
    unsafe {
        let dev = en.GetDefaultAudioEndpoint(eRender, eConsole)?;
        let mgr: IAudioSessionManager2 = dev.Activate(CLSCTX_ALL, None)?;
        let list = mgr.GetSessionEnumerator()?;
        let n = list.GetCount()?;
        let me = GetCurrentProcessId();
        let mut out: Vec<Group> = Vec::new();
        for i in 0..n {
            let Ok(ctl) = list.GetSession(i) else { continue };
            if ctl.GetState().map(|s| s == AudioSessionStateExpired).unwrap_or(true) {
                continue;
            }
            let Ok(c2) = ctl.cast::<IAudioSessionControl2>() else { continue };
            let pid = c2.GetProcessId().unwrap_or(0);
            if pid == me {
                continue;
            }
            let system = c2.IsSystemSoundsSession() == S_OK;
            let Ok(sv) = ctl.cast::<ISimpleAudioVolume>() else { continue };
            let vol = sv.GetMasterVolume().unwrap_or(1.0).clamp(0.0, 1.0);
            let mute = sv.GetMute().map(|b| b.as_bool()).unwrap_or(false);
            let path = if system { String::new() } else { exe_path(pid) };
            let key = if system {
                "#system".to_string()
            } else if path.is_empty() {
                format!("#pid {pid}")
            } else {
                path.to_lowercase()
            };
            let session_name = ctl.GetDisplayName().map(take_pwstr).unwrap_or_default();
            let session_name = if session_name.starts_with('@') { String::new() } else { session_name };
            match out.iter_mut().find(|g| g.key == key) {
                Some(g) => {
                    // громкость группы: у первой сессии; без звука, только если молчат все
                    g.vols.push(sv);
                    g.mute &= mute;
                    if g.session_name.is_empty() {
                        g.session_name = session_name;
                    }
                }
                None => out.push(Group { key, path, system, session_name, vols: vec![sv], vol, mute }),
            }
        }
        Ok(out)
    }
}

fn set_group_volume(g: &Group, v: f32) {
    for sv in &g.vols {
        unsafe {
            let _ = sv.SetMasterVolume(v.clamp(0.0, 1.0), &AQUA_CTX);
        }
    }
}

fn set_group_mute(g: &Group, m: bool) {
    for sv in &g.vols {
        unsafe {
            let _ = sv.SetMute(m, &AQUA_CTX);
        }
    }
}

// ---------------- имена и значки (фоновый поток, кэш на всё время работы) ----------------

struct Meta {
    name: String,
    icon: Option<crate::icons::Icon>,
}

static META: Mutex<Option<HashMap<String, Meta>>> = Mutex::new(None);
static META_BUSY: AtomicBool = AtomicBool::new(false);

fn meta_name(key: &str) -> Option<String> {
    META.lock().ok()?.as_ref()?.get(key).map(|m| m.name.clone()).filter(|n| !n.is_empty())
}

fn file_stem(p: &str) -> String {
    std::path::Path::new(p).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Загрузить имена и значки для путей, которых ещё нет в кэше. Диск и оболочка: не на UI-потоке.
fn request_meta(groups: &[Group]) {
    let need: Vec<(String, String)> = {
        let Ok(g) = META.lock() else { return };
        groups.iter().filter(|x| !x.path.is_empty() && g.as_ref().map(|m| !m.contains_key(&x.key)).unwrap_or(true)).map(|x| (x.key.clone(), x.path.clone())).collect()
    };
    if need.is_empty() || META_BUSY.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new().name("mixer-meta".into()).spawn(move || {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        for (key, path) in need {
            let name = crate::icons::display_name(&path);
            let icon = crate::icons::for_path_original(&path, ICON_PX);
            if let Ok(mut g) = META.lock() {
                g.get_or_insert_with(HashMap::new).insert(key, Meta { name, icon });
            }
        }
        META_BUSY.store(false, Ordering::Release);
        post_self(WM_MX_META);
        unsafe { CoUninitialize() };
    });
    if spawned.is_err() {
        META_BUSY.store(false, Ordering::Release);
    }
}

// ---------------- состояние окна ----------------

struct Row {
    g: Group,
    name: String,
    t: Spring,
    mk: Spring,
    /// последнее наше изменение: до HOLD перечитанное значение не перебивает ползунок
    hold: Option<Instant>,
    wheel: WheelAcc,
}

impl Row {
    fn new(g: Group) -> Row {
        let name = display_name(&g);
        Row { t: Spring::unit(g.vol, 0.16, 0.95), mk: Spring::unit(if g.mute { 1.0 } else { 0.0 }, 0.22, 0.9), name, g, hold: None, wheel: WheelAcc::new() }
    }

    fn held(&self) -> bool {
        self.hold.map(|t| t.elapsed() < HOLD).unwrap_or(false)
    }

    fn set_volume(&mut self, v: f32) {
        let v = v.clamp(0.0, 1.0);
        set_group_volume(&self.g, v);
        if self.g.mute && v > self.g.vol && v > 0.0 {
            set_group_mute(&self.g, false);
            self.g.mute = false;
            self.mk.set(0.0);
        }
        self.g.vol = v;
        self.t.set(v);
        self.hold = Some(Instant::now());
    }
}

fn display_name(g: &Group) -> String {
    if g.system {
        return "Системные звуки".to_string();
    }
    if let Some(n) = meta_name(&g.key) {
        return n;
    }
    if !g.session_name.is_empty() {
        return g.session_name.clone();
    }
    let s = file_stem(&g.path);
    if s.is_empty() {
        "Приложение".to_string()
    } else {
        s
    }
}

/// Порядок строк: по имени, системные звуки в конце (строки не прыгают при каждом опросе).
fn sort_rows(rows: &mut [Row]) {
    rows.sort_by(|a, b| a.g.system.cmp(&b.g.system).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())).then_with(|| a.g.key.cmp(&b.g.key)));
}

fn refresh_rows(rows: &mut Vec<Row>, groups: Vec<Group>) -> bool {
    request_meta(&groups);
    let mut changed = groups.len() != rows.len();
    let mut next = Vec::with_capacity(groups.len());
    for g in groups {
        let Some(i) = rows.iter().position(|r| r.g.key == g.key) else {
            changed = true;
            next.push(Row::new(g));
            continue;
        };
        let mut r = rows.swap_remove(i);
        if r.held() {
            r.g = Group { vol: r.g.vol, mute: r.g.mute, ..g };
        } else {
            changed |= (r.g.vol - g.vol).abs() > 0.004 || r.g.mute != g.mute;
            r.t.set(g.vol);
            r.mk.set(if g.mute { 1.0 } else { 0.0 });
            r.g = g;
        }
        next.push(r);
    }
    sort_rows(&mut next);
    *rows = next;
    changed
}

fn sync_row_bitmaps(
    rows: &mut [Row],
    bitmaps: &mut HashMap<String, ID2D1Bitmap1>,
    res: Option<&Res>,
) -> bool {
    let mut changed = false;
    for row in rows.iter_mut() {
        let name = display_name(&row.g);
        if name != row.name {
            row.name = name;
            changed = true;
        }
    }
    if changed {
        sort_rows(rows);
    }
    let Some(res) = res else { return changed };
    let Ok(cache) = META.lock() else { return changed };
    let Some(meta) = cache.as_ref() else { return changed };
    for row in rows {
        if !bitmaps.contains_key(&row.g.key) {
            if let Some(bitmap) = meta.get(&row.g.key).and_then(|m| m.icon.as_ref()).and_then(|ic| make_bitmap(res, ic)) {
                bitmaps.insert(row.g.key.clone(), bitmap);
                changed = true;
            }
        }
    }
    changed
}

/// Сессии и значки встроенного микшера используют тот же кэш, что отдельное окно.
#[derive(Default)]
pub(crate) struct InlineMixer {
    rows: Vec<Row>,
    bitmaps: HashMap<String, ID2D1Bitmap1>,
}

impl InlineMixer {
    pub(crate) fn poll(&mut self, en: Option<&IMMDeviceEnumerator>, res: Option<&Res>) {
        let groups = en.and_then(|en| read_groups(en).ok()).unwrap_or_default();
        refresh_rows(&mut self.rows, groups);
        self.bitmaps.retain(|k, _| self.rows.iter().any(|r| &r.g.key == k));
        self.sync_icons(res);
    }

    pub(crate) fn sync_icons(&mut self, res: Option<&Res>) -> bool {
        sync_row_bitmaps(&mut self.rows, &mut self.bitmaps, res)
    }

    pub(crate) fn reset_bitmaps(&mut self) {
        self.bitmaps.clear();
    }

    pub(crate) fn len(&self) -> usize {
        self.rows.len()
    }

    pub(crate) fn wants_frames(&self) -> bool {
        self.rows.iter().any(|r| !r.t.settled() || !r.mk.settled())
    }

    pub(crate) fn step(&mut self, dt: f32) {
        for r in &mut self.rows {
            r.t.step(dt);
            r.mk.step(dt);
        }
    }

    pub(crate) fn set_volume(&mut self, i: usize, value: f32) {
        if let Some(r) = self.rows.get_mut(i) {
            r.set_volume(value);
        }
    }

    /// Колесо над строкой приложения: 2% за щелчок, с Shift 1%. true, если громкость изменилась.
    pub(crate) fn wheel_volume(&mut self, i: usize, delta: i32, fine: bool, now: Instant) -> bool {
        let Some(r) = self.rows.get_mut(i) else { return false };
        let steps = r.wheel.feed(delta, if fine { 1 } else { 2 }, now);
        if steps == 0 {
            return false;
        }
        let v = ((r.g.vol * 100.0).round() + steps as f32) / 100.0;
        r.set_volume(v);
        true
    }

    pub(crate) fn draw_icon_and_name(&self, res: &Res, i: usize, rc: D2D_RECT_F) {
        let row = &self.rows[i];
        let ir = rect(rc.left + 10.0, rc.top + 8.0, rc.left + 38.0, rc.top + 36.0);
        if let Some(bmp) = self.bitmaps.get(&row.g.key) {
            unsafe {
                res.g.d2d.DrawBitmap(bmp, Some(&ir), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
            }
        } else {
            res.fill_rr(ir, 8.0, white(0.10));
            res.glyph(G_SPEAKER, &res.f.icon_s, ir, white(0.82));
        }
        let note = if row.g.mute { "Без звука".to_string() } else { pct(row.t.value) };
        let name_rect = rect(rc.left + 48.0, rc.top, rc.right - 96.0, rc.top + 21.0);
        let name: Vec<u16> = row.name.encode_utf16().collect();
        unsafe {
            res.g.d2d.DrawText(&name, &res.f.text, &name_rect, res.color(white(0.93)), D2D1_DRAW_TEXT_OPTIONS_CLIP, windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL);
        }
        res.text(&note, &res.f.small_r, rect(rc.right - 96.0, rc.top, rc.right - 14.0, rc.top + 21.0), white(0.55));
    }

    pub(crate) fn level(&self, i: usize) -> f32 {
        let row = &self.rows[i];
        row.t.value * (1.0 - row.mk.value.clamp(0.0, 1.0))
    }
}

#[derive(Default)]
struct Post {
    capture: Option<bool>,
    destroy: bool,
    rebuild: bool,
    uri: Option<&'static str>,
    restore_fg: Option<HWND>,
}

struct St {
    hwnd: HWND,
    prev_fg: HWND,
    s: f32,
    hmon: HMONITOR,
    mon: RECT,
    win_w: i32,
    win_h: i32,
    anchor: (f32, f32),
    pw: f32,
    ph: f32,
    res: Option<Res>,
    visible_mode: bool,
    want_live: bool,
    op: Spring,
    sc: Spring,
    glass_hover: Spring,
    hov: [Spring; N_HIT],
    press: [Spring; N_HIT],
    master: (f32, bool),
    master_t: Spring,
    master_mk: Spring,
    has_output: bool,
    rows: Vec<Row>,
    /// значки строк для текущего устройства D2D (по ключу группы)
    bitmaps: HashMap<String, ID2D1Bitmap1>,
    en: Option<IMMDeviceEnumerator>,
    hover: Option<Hit>,
    pressed: Option<Hit>,
    drag: Option<Hit>,
    tracking: bool,
    closing: bool,
    need_frame: bool,
    backdrop_fresh: bool,
    last_frame: Instant,
}

thread_local! {
    static STATE: RefCell<Option<St>> = const { RefCell::new(None) };
    static CLASS_OK: Cell<bool> = const { Cell::new(false) };
    /// сообщения, пришедшие, пока состояние было занято: 1 фон, 2 звук, 4 имена, 8 опрос
    static LOST: Cell<u8> = const { Cell::new(0) };
    static LAST_DEACT: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// окно микшера для сообщений из других потоков и модулей, 0 = нет
static MIXER_HWND: AtomicIsize = AtomicIsize::new(0);

fn post_self(msg: u32) {
    let h = MIXER_HWND.load(Ordering::Acquire);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(h as *mut _)), msg, WPARAM(0), LPARAM(0));
        }
    }
}

/// Общая громкость поменялась (зовёт ccenter): открытый микшер перечитает её.
pub(crate) fn post_audio() {
    post_self(WM_MX_AUDIO);
}

fn make_bitmap(res: &Res, ic: &crate::icons::Icon) -> Option<ID2D1Bitmap1> {
    if ic.w == 0 || ic.h == 0 || ic.pixels.len() < (ic.w * ic.h * 4) as usize {
        return None;
    }
    let props = D2D1_BITMAP_PROPERTIES1 {
        pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
        dpiX: 96.0,
        dpiY: 96.0,
        bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
        colorContext: std::mem::ManuallyDrop::new(None),
    };
    unsafe { res.g.d2d.CreateBitmap(D2D_SIZE_U { width: ic.w, height: ic.h }, Some(ic.pixels.as_ptr() as *const _), ic.w * 4, &props).ok() }
}

impl St {
    #[allow(clippy::too_many_arguments)]
    fn new(hwnd: HWND, s: f32, hmon: HMONITOR, mon: RECT, win: (i32, i32), anchor_x: f32, visible: bool, bg: Bg, rows: Vec<Row>) -> Result<St> {
        let (pw, ph) = panel_size(rows.len());
        let res = Res::new(hwnd, win.0, win.1, hmon, mon, bg)?;
        let master = cc::local_volume();
        let mut st = St {
            hwnd,
            prev_fg: HWND::default(),
            s,
            hmon,
            mon,
            win_w: win.0,
            win_h: win.1,
            anchor: (anchor_x, MARGIN * s),
            pw,
            ph,
            res: Some(res),
            visible_mode: visible,
            want_live: bg == Bg::Screen,
            op: Spring::unit(0.0, 0.30, 0.86),
            sc: Spring::unit(0.96, 0.32, 0.80),
            glass_hover: Spring::unit(0.0, HOVER_RESPONSE, 1.0),
            hov: [Spring::unit(0.0, HOVER_RESPONSE, 1.0); N_HIT],
            press: [Spring::unit(0.0, 0.14, 0.72); N_HIT],
            master,
            master_t: Spring::unit(master.0, 0.16, 0.95),
            master_mk: Spring::unit(if master.1 { 1.0 } else { 0.0 }, 0.22, 0.9),
            has_output: true,
            rows,
            bitmaps: HashMap::new(),
            en: None,
            hover: None,
            pressed: None,
            drag: None,
            tracking: false,
            closing: false,
            need_frame: true,
            backdrop_fresh: false,
            last_frame: Instant::now(),
        };
        st.op.set(1.0);
        st.sc.set(1.0);
        st.sync_bitmaps();
        Ok(st)
    }

    fn view(&self) -> PanelView {
        PanelView { s: self.s, k: self.sc.value, op: self.op.value, anchor: self.anchor, pw: self.pw, ph: self.ph, hover: self.glass_hover.value }
    }

    fn springs(&self) -> impl Iterator<Item = &Spring> {
        [&self.op, &self.sc, &self.glass_hover, &self.master_t, &self.master_mk]
            .into_iter()
            .chain(self.hov.iter())
            .chain(self.press.iter())
            .chain(self.rows.iter().flat_map(|r| [&r.t, &r.mk]))
    }

    fn step_springs(&mut self, dt: f32) {
        for sp in [&mut self.op, &mut self.sc, &mut self.glass_hover, &mut self.master_t, &mut self.master_mk].into_iter().chain(self.hov.iter_mut()).chain(self.press.iter_mut()) {
            sp.step(dt);
        }
        for r in self.rows.iter_mut() {
            r.t.step(dt);
            r.mk.step(dt);
        }
    }

    fn wants_frames(&self) -> bool {
        self.need_frame || self.backdrop_fresh || self.closing || (self.want_live && self.op.settled()) || self.springs().any(|s| !s.settled())
    }

    /// Имена и значки из кэша: подписи строк и картинки для текущих ресурсов.
    fn sync_bitmaps(&mut self) {
        self.need_frame |= sync_row_bitmaps(&mut self.rows, &mut self.bitmaps, self.res.as_ref());
    }

    /// Перечитать сессии. true: число строк поменялось, окно надо пересобрать.
    fn poll(&mut self) -> bool {
        let en = match self.en.clone() {
            Some(e) => e,
            None => match unsafe { CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) } {
                Ok(e) => {
                    self.en = Some(e.clone());
                    e
                }
                Err(_) => return false,
            },
        };
        let groups = match read_groups(&en) {
            Ok(g) => {
                self.has_output = true;
                g
            }
            Err(_) => {
                self.has_output = false;
                Vec::new()
            }
        };
        let old_n = rows_shown(self.rows.len());
        let mut changed = refresh_rows(&mut self.rows, groups);
        self.bitmaps.retain(|k, _| self.rows.iter().any(|r| &r.g.key == k));
        let m = cc::local_volume();
        if self.drag != Some(Hit::MasterSlider) && m != self.master {
            self.master = m;
            self.master_t.set(m.0);
            self.master_mk.set(if m.1 { 1.0 } else { 0.0 });
            changed = true;
        }
        self.sync_bitmaps();
        if changed {
            self.need_frame = true;
        }
        rows_shown(self.rows.len()) != old_n
    }

    fn refresh_master(&mut self) {
        let m = cc::local_volume();
        self.master = m;
        if self.drag != Some(Hit::MasterSlider) {
            self.master_t.set(m.0);
        }
        self.master_mk.set(if m.1 { 1.0 } else { 0.0 });
        self.need_frame = true;
    }

    fn close(&mut self, post: &mut Post) {
        if !self.closing && !self.prev_fg.0.is_null() && self.prev_fg != self.hwnd {
            post.restore_fg = Some(self.prev_fg);
        }
        self.close_quiet(post);
    }

    fn close_quiet(&mut self, post: &mut Post) {
        if self.closing {
            return;
        }
        self.closing = true;
        self.op = retune(&self.op, 0.18, 1.0, 0.0);
        self.sc = retune(&self.sc, 0.18, 1.0, 0.97);
        self.glass_hover.set(0.0);
        self.set_hover(None);
        self.drag = None;
        crate::sound::volume_tick_hold(false);
        if let Some(h) = self.pressed.take() {
            self.press[h.idx()].set(0.0);
        }
        post.capture = Some(false);
        unsafe {
            let _ = KillTimer(Some(self.hwnd), T_POLL);
        }
        self.need_frame = true;
    }

    fn reopen(&mut self) {
        if self.closing {
            self.closing = false;
            self.op = retune(&self.op, 0.30, 0.86, 1.0);
            self.sc = retune(&self.sc, 0.32, 0.80, 1.0);
            unsafe {
                SetTimer(Some(self.hwnd), T_POLL, POLL_MS, None);
            }
            self.need_frame = true;
        }
    }

    fn to_logical(&self, x: i32, y: i32) -> (f32, f32) {
        self.view().to_logical(x, y)
    }

    fn inside_panel(&self, x: f32, y: f32) -> bool {
        x >= 0.0 && y >= 0.0 && x < self.pw && y < self.ph
    }

    fn hit(&self, x: f32, y: f32) -> Option<Hit> {
        let h = hit_test(self.rows.len(), x, y)?;
        match h {
            Hit::MasterSlider | Hit::MasterMute if !self.has_output => None,
            Hit::Slider(i) | Hit::Mute(i) if i >= self.rows.len() => None,
            _ => Some(h),
        }
    }

    fn set_hover(&mut self, h: Option<Hit>) {
        if h == self.hover {
            return;
        }
        self.hover = h;
        for (i, sp) in self.hov.iter_mut().enumerate() {
            sp.set(if h.map(|x| x.idx()) == Some(i) { 1.0 } else { 0.0 });
        }
        self.need_frame = true;
    }

    fn hv(&self, h: Hit) -> f32 {
        self.hov[h.idx()].value.clamp(0.0, 1.0)
    }

    fn pr(&self, h: Hit) -> f32 {
        self.press[h.idx()].value.clamp(0.0, 1.2)
    }

    /// Громкость приложения i (с наших слов, сразу на ползунке), громче: снимает mute.
    fn set_row(&mut self, i: usize, v: f32) {
        let Some(r) = self.rows.get_mut(i) else { return };
        r.set_volume(v);
        self.need_frame = true;
    }

    fn drag_to(&mut self, h: Hit, x: f32) {
        match h {
            Hit::MasterSlider => {
                let (x0, x1, _) = row_slider(master_rect());
                let t = ((x - x0) / (x1 - x0)).clamp(0.0, 1.0);
                cc::set_volume(t, true);
                // «тук» играет после отпускания ползунка
                if self.drag == Some(h) {
                    crate::sound::volume_tick_hold(true);
                }
                crate::sound::volume_tick_request();
                self.master = cc::local_volume();
                self.master_t.set(t);
                self.master_mk.set(if self.master.1 { 1.0 } else { 0.0 });
            }
            Hit::Slider(i) => {
                let (x0, x1, _) = row_slider(row_rect(i));
                let t = ((x - x0) / (x1 - x0)).clamp(0.0, 1.0);
                self.set_row(i, t);
            }
            _ => {}
        }
        self.need_frame = true;
    }

    fn activate(&mut self, h: Hit, post: &mut Post) {
        match h {
            Hit::MasterMute => {
                cc::set_mute(!self.master.1);
                self.refresh_master();
            }
            Hit::Mute(i) => {
                if let Some(r) = self.rows.get_mut(i) {
                    let m = !r.g.mute;
                    set_group_mute(&r.g, m);
                    r.g.mute = m;
                    r.mk.set(if m { 1.0 } else { 0.0 });
                    r.hold = Some(Instant::now());
                }
            }
            Hit::Settings => {
                post.uri = Some(cc::SOUND_SETTINGS_URI);
                self.close_quiet(post);
            }
            Hit::MasterSlider | Hit::Slider(_) => {}
        }
        self.need_frame = true;
    }

    /// Колесо: громкость 2% за щелчок, с Shift 1%.
    fn wheel(&mut self, delta: i32, fine: bool, lx: f32, ly: f32) {
        match wheel_target(self.rows.len(), lx, ly) {
            Some(None) if self.has_output => {
                cc::volume_wheel_ex(delta, fine);
                self.refresh_master();
            }
            Some(Some(i)) => {
                let steps = self.rows[i].wheel.feed(delta, if fine { 1 } else { 2 }, Instant::now());
                if steps != 0 {
                    let v = ((self.rows[i].g.vol * 100.0).round() + steps as f32) / 100.0;
                    self.set_row(i, v);
                }
            }
            _ => {}
        }
    }

    fn end_drag(&mut self) {
        if let Some(h) = self.drag.take() {
            self.press[h.idx()].set(0.0);
            if h == Hit::MasterSlider {
                crate::sound::volume_tick_hold(false);
            }
            self.need_frame = true;
        }
    }

    fn frame(&mut self, post: &mut Post) {
        let now = Instant::now();
        let mut dt = now.duration_since(self.last_frame).as_secs_f32();
        if dt > 0.1 {
            dt = 1.0 / 60.0;
        }
        let dt = dt.clamp(0.001, 0.05);
        self.last_frame = now;
        self.step_springs(dt);
        if self.closing && (self.op.value <= 0.01 || self.op.settled()) {
            post.destroy = true;
            return;
        }
        if self.want_live && self.op.settled() && !self.closing {
            self.want_live = false;
            if let Some(res) = self.res.as_mut() {
                if res.glass.is_some() {
                    match Backdrop::start(&res.g, self.hmon, self.mon, self.hwnd) {
                        Ok(b) => {
                            b.set_fps(IDLE_FPS);
                            res.backdrop = Some(b);
                        }
                        Err(e) => crate::log(&format!("микшер: захват фона не работает, остаётся снимок: {e}")),
                    }
                }
            }
        }
        if self.backdrop_fresh {
            let wr = window_rect(self.hwnd);
            if let Some(res) = self.res.as_mut() {
                if let (Some(b), Some(gl)) = (res.backdrop.as_mut(), res.glass.as_ref()) {
                    b.pull(&res.g, gl, wr.left, wr.top);
                }
            }
        }
        self.need_frame = false;
        self.backdrop_fresh = false;
        if !self.render(true) {
            post.destroy = true;
        }
    }

    // ---------------- отрисовка ----------------

    fn render(&self, present: bool) -> bool {
        let Some(res) = self.res.as_ref() else { return true };
        render_panel(res, &self.view(), present, |res, lw| self.draw(res, lw))
    }

    fn separator(&self, res: &Res, y: f32, lw: f32) {
        res.line(14.0, y, self.pw - 14.0, y, white(0.12), lw);
    }

    /// Строка: значок, имя и проценты, ползунок, кнопка звука.
    #[allow(clippy::too_many_arguments)]
    fn draw_row(&self, res: &Res, rc: D2D_RECT_F, name: &str, icon: RowIcon, t: f32, mk: f32, muted: bool, slider: Hit, mute: Hit, enabled: bool, lw: f32) {
        let f = &res.f;
        let rh = (self.hv(slider) + self.hv(mute)).min(1.0);
        res.highlight_rr(inflate(rc, 0.0, -2.0), 10.0, rh, 0.0, lw);
        let ir = row_icon(rc);
        match icon {
            RowIcon::Bitmap(b) => unsafe {
                res.g.d2d.DrawBitmap(b, Some(&ir), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None);
            },
            RowIcon::Glyph(g) => {
                draw_round_raw(res, ((ir.left + ir.right) / 2.0, (ir.top + ir.bottom) / 2.0), 14.0, 0.0, 0.0, 0.0, g, &f.icon_s, lw, true);
            }
            RowIcon::Letter(c) => {
                res.glass_tile(ir, 8.0, 0.0, lw);
                res.text(&c.to_string(), &f.cal_b, ir, white(0.85));
            }
        }
        let x0 = rc.left + 50.0;
        res.text(name, &f.text, rect(x0, rc.top + 4.0, rc.right - 104.0, rc.top + 24.0), white(if enabled { 0.94 } else { 0.5 }));
        let note = if muted { "Без звука".to_string() } else { pct(t) };
        res.text(&note, &f.small_r, rect(rc.right - 112.0, rc.top + 4.0, rc.right - 48.0, rc.top + 24.0), white(0.5));
        let (sx0, sx1, cy) = row_slider(rc);
        draw_slider_raw(res, sx0, sx1, cy, t * (1.0 - mk), self.hv(slider), self.pr(slider), enabled, lw);
        draw_mute_raw(res, row_mute(rc), mk, self.hv(mute), self.pr(mute), cc::volume_glyph(t, muted), &f.icon_s, lw, enabled);
    }

    fn draw(&self, res: &Res, lw: f32) {
        let f = &res.f;
        res.text("Громкость приложений", &f.title, rect(16.0, 10.0, MW - 16.0, 32.0), white(0.95));
        // общая громкость
        let (mv, mm) = self.master;
        let mk = self.master_mk.value.clamp(0.0, 1.0);
        self.draw_row(res, master_rect(), "Общая громкость", RowIcon::Glyph(G_SPEAKER), self.master_t.value, mk, mm, Hit::MasterSlider, Hit::MasterMute, self.has_output, lw);
        let _ = mv;
        self.separator(res, APP_LABEL - 4.0, lw);
        res.text("Приложения", &f.label, rect(16.0, APP_LABEL, MW - 16.0, APP_LABEL + 20.0), white(0.55));
        if self.rows.is_empty() {
            let rc = row_rect(0);
            res.text("Сейчас ни одно приложение не выводит звук", &f.text, inflate(rc, -12.0, 0.0), white(0.5));
        }
        for (i, r) in self.rows.iter().enumerate().take(MAX_ROWS) {
            let icon = if r.g.system {
                RowIcon::Glyph(G_SPEAKER)
            } else if let Some(b) = self.bitmaps.get(&r.g.key) {
                RowIcon::Bitmap(b)
            } else {
                RowIcon::Letter(r.name.chars().next().map(|c| c.to_uppercase().next().unwrap_or(c)).unwrap_or('?'))
            };
            self.draw_row(res, row_rect(i), &r.name, icon, r.t.value, r.mk.value.clamp(0.0, 1.0), r.g.mute, Hit::Slider(i), Hit::Mute(i), true, lw);
        }
        let n = self.rows.len();
        self.separator(res, sep_y(n), lw);
        let fr = footer_rect(n);
        let h = Hit::Settings;
        let hv = self.hv(h);
        res.highlight_rr(inflate(fr, 0.0, -1.0), 8.0, hv, self.pr(h).min(1.0), lw);
        res.text("Настройки звука", &f.text, rect(fr.left + 10.0, fr.top, fr.right - 36.0, fr.bottom), white(0.88));
        res.glyph(G_SETTINGS, &f.icon_s, rect(fr.right - 34.0, fr.top, fr.right - 8.0, fr.bottom), white(0.55 + 0.35 * hv));
    }

    // ---------------- сообщения ----------------

    fn on_message(&mut self, msg: u32, wp: WPARAM, lp: LPARAM, post: &mut Post) -> Option<LRESULT> {
        let client = || ((lp.0 & 0xFFFF) as u16 as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as u16 as i16 as i32);
        match msg {
            WM_MOUSEMOVE => {
                let (x, y) = client();
                let (lx, ly) = self.to_logical(x, y);
                if !self.tracking {
                    let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: self.hwnd, dwHoverTime: 0 };
                    self.tracking = unsafe { TrackMouseEvent(&mut tme) }.is_ok();
                }
                if self.closing {
                    return Some(LRESULT(0));
                }
                self.glass_hover.set(if self.inside_panel(lx, ly) { 1.0 } else { 0.0 });
                if let Some(h) = self.drag {
                    self.drag_to(h, lx);
                } else {
                    let h = self.hit(lx, ly);
                    self.set_hover(h);
                }
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE => {
                self.tracking = false;
                self.glass_hover.set(0.0);
                self.set_hover(None);
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_RBUTTONDOWN => {
                if self.closing {
                    return Some(LRESULT(0));
                }
                let (x, y) = client();
                let (lx, ly) = self.to_logical(x, y);
                if !self.inside_panel(lx, ly) {
                    self.close(post);
                    return Some(LRESULT(0));
                }
                if msg == WM_RBUTTONDOWN {
                    return Some(LRESULT(0));
                }
                let h = self.hit(lx, ly);
                self.pressed = h;
                if let Some(h) = h {
                    self.press[h.idx()].set(1.0);
                    if matches!(h, Hit::MasterSlider | Hit::Slider(_)) {
                        self.drag = Some(h);
                        self.drag_to(h, lx);
                    }
                }
                post.capture = Some(true);
                self.need_frame = true;
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let (x, y) = client();
                let (lx, ly) = self.to_logical(x, y);
                post.capture = Some(false);
                if self.drag.is_some() {
                    self.end_drag();
                } else if let Some(p) = self.pressed {
                    self.press[p.idx()].set(0.0);
                    if !self.closing && self.hit(lx, ly) == Some(p) {
                        self.activate(p, post);
                    }
                }
                self.pressed = None;
                if !self.closing {
                    self.glass_hover.set(if self.inside_panel(lx, ly) { 1.0 } else { 0.0 });
                    let h = self.hit(lx, ly);
                    self.set_hover(h);
                }
                self.need_frame = true;
                Some(LRESULT(0))
            }
            WM_CAPTURECHANGED => {
                if lp.0 != self.hwnd.0 as isize {
                    self.end_drag();
                    if let Some(p) = self.pressed.take() {
                        self.press[p.idx()].set(0.0);
                    }
                    self.need_frame = true;
                }
                Some(LRESULT(0))
            }
            WM_MOUSEWHEEL => {
                if self.closing {
                    return Some(LRESULT(0));
                }
                let delta = ((wp.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
                let mut pt = POINT { x: client().0, y: client().1 };
                unsafe {
                    let _ = ScreenToClient(self.hwnd, &mut pt);
                }
                let (lx, ly) = self.to_logical(pt.x, pt.y);
                self.wheel(delta, wp.0 & 0x0004 != 0, lx, ly);
                self.need_frame = true;
                Some(LRESULT(0))
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                let vk = wp.0 as u16;
                if vk == VK_ESCAPE.0 {
                    self.close(post);
                } else if (vk == VK_UP.0 || vk == VK_DOWN.0) && self.has_output {
                    cc::volume_nudge(if vk == VK_UP.0 { 5 } else { -5 });
                    self.refresh_master();
                }
                Some(LRESULT(0))
            }
            WM_TIMER if wp.0 == T_POLL => {
                if !self.closing && self.poll() {
                    post.rebuild = true;
                }
                Some(LRESULT(0))
            }
            WM_ACTIVATE => {
                if (wp.0 & 0xFFFF) as u32 == WA_INACTIVE && !self.closing {
                    LAST_DEACT.with(|c| c.set(Some(Instant::now())));
                    self.close_quiet(post);
                }
                None
            }
            WM_CANCELMODE => {
                self.close_quiet(post);
                None
            }
            WM_APP_BACKDROP => {
                self.backdrop_fresh = true;
                Some(LRESULT(0))
            }
            WM_MX_AUDIO => {
                self.refresh_master();
                Some(LRESULT(0))
            }
            WM_MX_META => {
                self.sync_bitmaps();
                Some(LRESULT(0))
            }
            WM_MX_KILL => {
                post.destroy = true;
                Some(LRESULT(0))
            }
            WM_DISPLAYCHANGE => {
                self.close(post);
                None
            }
            WM_SETCURSOR => {
                if (lp.0 & 0xFFFF) as u32 == HTCLIENT {
                    let link = matches!(self.hover, Some(Hit::Settings | Hit::Mute(_) | Hit::MasterMute));
                    unsafe {
                        if let Ok(c) = LoadCursorW(None, if link { IDC_HAND } else { IDC_ARROW }) {
                            let _ = SetCursor(Some(c));
                        }
                    }
                    return Some(LRESULT(1));
                }
                None
            }
            WM_NCHITTEST if self.closing => Some(LRESULT(HTTRANSPARENT as isize)),
            WM_MOUSEACTIVATE if self.closing => Some(LRESULT(MA_NOACTIVATE as isize)),
            WM_DPICHANGED => Some(LRESULT(0)),
            WM_ERASEBKGND => Some(LRESULT(1)),
            WM_PAINT => {
                unsafe {
                    let mut ps = PAINTSTRUCT::default();
                    let _ = BeginPaint(self.hwnd, &mut ps);
                    let _ = EndPaint(self.hwnd, &ps);
                }
                self.need_frame = true;
                Some(LRESULT(0))
            }
            _ => None,
        }
    }
}

enum RowIcon<'a> {
    Bitmap(&'a ID2D1Bitmap1),
    Glyph(u16),
    Letter(char),
}

// ---------------- окно ----------------

fn register_class(hinst: HINSTANCE) -> bool {
    if CLASS_OK.with(|c| c.get()) {
        return true;
    }
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            crate::log("микшер: RegisterClassExW не удался");
            return false;
        }
    }
    CLASS_OK.with(|c| c.set(true));
    true
}

/// Открыть микшер: правый край у anchor_right_x, верх под строкой меню (top_y = её низ).
/// Повторный вызов при открытом микшере закрывает его (правый клик по значку ещё раз).
pub fn open(anchor_right_x: i32, top_y: i32) {
    let fg = unsafe { GetForegroundWindow() };
    open_from(anchor_right_x, top_y, fg);
}

/// То же, но фокус при закрытии вернётся prev_fg (из центра управления: окну, активному до панели).
pub(crate) fn open_from(anchor_right_x: i32, top_y: i32, prev_fg: HWND) {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| open_inner(anchor_right_x, top_y, prev_fg)));
    match r {
        Ok(Ok(())) => {}
        Ok(Err(e)) => crate::log(&format!("микшер не открылся: {e}")),
        Err(_) => {
            crate::log("микшер: паника при открытии");
            kill_now();
        }
    }
}

fn open_inner(anchor_right_x: i32, top_y: i32, mut prev_fg: HWND) -> Result<()> {
    let cur = STATE.with(|c| c.try_borrow().ok().map(|g| g.as_ref().map(|st| (st.closing, st.hwnd))));
    let guard = LAST_DEACT.with(|c| c.take()).map(|t| t.elapsed() < TOGGLE_GUARD).unwrap_or(false);
    match cur {
        None => {
            crate::log("микшер: open изнутри обработчика, пропускаю");
            return Ok(());
        }
        Some(Some((closing, h))) => {
            let mut post = Post::default();
            STATE.with(|c| {
                if let Ok(mut g) = c.try_borrow_mut() {
                    if let Some(st) = g.as_mut() {
                        if !closing {
                            st.close(&mut post);
                        } else if !guard {
                            st.reopen();
                        }
                    }
                }
            });
            apply(h, post);
            if closing && !guard {
                unsafe {
                    let _ = SetForegroundWindow(h);
                }
            }
            return Ok(());
        }
        Some(None) => {
            if guard {
                return Ok(());
            }
        }
    }
    // открытая панель центра управления уступает место (и не попадает в снимок фона)
    if let Some((h, old_prev)) = cc::close_now() {
        if prev_fg == h {
            prev_fg = old_prev;
        }
        unsafe {
            let _ = DwmFlush();
        }
    }
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None)?.into();
        if !register_class(hinst) {
            return Ok(());
        }
        let hmon = MonitorFromPoint(POINT { x: anchor_right_x - 1, y: top_y + 1 }, MONITOR_DEFAULTTONEAREST);
        let (mon, s) = cc::monitor_info(hmon);
        // список сессий до создания окна: размер панели сразу правильный
        let en: Option<IMMDeviceEnumerator> = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok();
        let groups = en.as_ref().and_then(|e| read_groups(e).ok()).unwrap_or_default();
        request_meta(&groups);
        let mut rows: Vec<Row> = groups.into_iter().map(Row::new).collect();
        sort_rows(&mut rows);
        let (pw, ph) = panel_size(rows.len());
        let (wx, wy, ww, wh, ax) = place(anchor_right_x, top_y, mon, s, pw, ph);
        let hwnd = CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP, CLASS, w!("Микшер AquaShell"), WS_POPUP, wx, wy, ww, wh, None, None, Some(hinst), None)?;
        let pref = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &pref as *const _ as *const _, std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32);
        let visible = cc::visible_mode();
        let bg = if visible { Bg::Wallpaper } else { Bg::Screen };
        let st = match St::new(hwnd, s, hmon, mon, (ww, wh), ax, visible, bg, rows) {
            Ok(mut st) => {
                st.prev_fg = prev_fg;
                st.en = en;
                st
            }
            Err(e) => {
                let _ = DestroyWindow(hwnd);
                return Err(e);
            }
        };
        if !st.render(true) {
            drop(st);
            let _ = DestroyWindow(hwnd);
            return Ok(());
        }
        STATE.with(|c| {
            if let Ok(mut g) = c.try_borrow_mut() {
                *g = Some(st);
            }
        });
        MIXER_HWND.store(hwnd.0 as isize, Ordering::Release);
        SetTimer(Some(hwnd), T_POLL, POLL_MS, None);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
        crate::island::raise_over_popup();
    }
    Ok(())
}

pub(crate) fn dismiss() {
    let mut post = Post::default();
    let hwnd = STATE.with(|c| {
        let mut g = c.try_borrow_mut().ok()?;
        let st = g.as_mut()?;
        if unsafe { GetForegroundWindow() } == st.hwnd {
            st.close(&mut post);
        } else {
            st.close_quiet(&mut post);
        }
        Some(st.hwnd)
    });
    if let Some(h) = hwnd {
        apply(h, post);
    }
}

/// Открыт ли микшер (закрывающийся не считается).
pub fn is_open() -> bool {
    STATE.with(|c| c.try_borrow().map(|g| g.as_ref().map(|st| !st.closing).unwrap_or(false)).unwrap_or(true))
}

pub fn wants_frames() -> bool {
    if LOST.with(|c| c.get()) != 0 {
        return true;
    }
    STATE.with(|c| c.try_borrow().ok().and_then(|g| g.as_ref().map(|st| st.wants_frames())).unwrap_or(false))
}

pub fn frame() {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut post = Post::default();
        let hwnd = STATE.with(|c| {
            let mut g = c.try_borrow_mut().ok()?;
            let st = g.as_mut()?;
            let lost = LOST.with(|l| l.replace(0));
            if lost & 1 != 0 {
                st.backdrop_fresh = true;
            }
            if lost & 2 != 0 {
                st.refresh_master();
            }
            if lost & 4 != 0 {
                st.sync_bitmaps();
            }
            if lost & 8 != 0 && !st.closing && st.poll() {
                post.rebuild = true;
            }
            if st.wants_frames() {
                st.frame(&mut post);
            }
            Some(st.hwnd)
        });
        if let Some(h) = hwnd {
            apply(h, post);
        } else {
            LOST.with(|l| l.set(0));
        }
    }));
    if r.is_err() {
        crate::log("микшер: паника в кадре, закрываю");
        kill_now();
    }
}

/// Настройки поменялись: микшер с другим режимом фона закрывается (как панели ccenter).
pub fn reload_settings() {
    let now = cc::visible_mode();
    let mut post = Post::default();
    let h = STATE.with(|c| {
        let mut g = c.try_borrow_mut().ok()?;
        let st = g.as_mut()?;
        if st.visible_mode != now {
            st.close(&mut post);
        }
        Some(st.hwnd)
    });
    if let Some(h) = h {
        apply(h, post);
    }
}

pub fn shutdown() {
    kill_now();
}

/// Закрыть сразу (место занимает панель центра управления). (окно микшера, окно до микшера).
pub(crate) fn close_now() -> Option<(HWND, HWND)> {
    let info = STATE.with(|c| c.try_borrow().ok().and_then(|g| g.as_ref().map(|st| (st.hwnd, st.prev_fg))));
    if info.is_some() {
        kill_now();
    }
    info
}

fn forget(st: &St) {
    if MIXER_HWND.load(Ordering::Acquire) == st.hwnd.0 as isize {
        MIXER_HWND.store(0, Ordering::Release);
    }
    unsafe {
        let _ = KillTimer(Some(st.hwnd), T_POLL);
    }
}

fn kill_now() {
    let st = STATE.with(|c| c.try_borrow_mut().ok().and_then(|mut g| g.take()));
    if let Some(st) = st {
        forget(&st);
        let h = st.hwnd;
        drop(st);
        unsafe {
            if GetCapture() == h {
                let _ = ReleaseCapture();
            }
            let _ = DestroyWindow(h);
        }
    }
}

/// Пересобрать окно под новое число строк (правый верхний угол на месте).
fn rebuild(hwnd: HWND) {
    let Some(mut st) = STATE.with(|c| c.try_borrow_mut().ok().and_then(|mut g| if g.as_ref().map(|s| s.hwnd == hwnd).unwrap_or(false) { g.take() } else { None })) else {
        return;
    };
    st.res = None;
    st.bitmaps.clear();
    let (pw, ph) = panel_size(st.rows.len());
    let s = st.s;
    let wr = window_rect(hwnd);
    let m = (MARGIN * s).round() as i32;
    let ww = (pw * s).round() as i32 + 2 * m;
    let wh = (ph * s).round() as i32 + 2 * m;
    unsafe {
        let _ = SetWindowPos(hwnd, None, wr.right - ww, wr.top, ww, wh, SWP_NOZORDER | SWP_NOACTIVATE);
    }
    let bg = if st.visible_mode { Bg::Wallpaper } else { Bg::Live };
    match Res::new(hwnd, ww, wh, st.hmon, st.mon, bg) {
        Ok(res) => {
            st.res = Some(res);
            st.anchor.0 += (ww - st.win_w) as f32;
            st.win_w = ww;
            st.win_h = wh;
            st.pw = pw;
            st.ph = ph;
            st.want_live = false;
            st.backdrop_fresh = true;
            st.need_frame = true;
            st.sync_bitmaps();
            STATE.with(|c| {
                if let Ok(mut g) = c.try_borrow_mut() {
                    *g = Some(st);
                }
            });
        }
        Err(e) => {
            crate::log(&format!("микшер: пересборка не удалась: {e}"));
            forget(&st);
            drop(st);
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

fn apply(hwnd: HWND, post: Post) {
    unsafe {
        match post.capture {
            Some(true) => {
                let _ = SetCapture(hwnd);
            }
            Some(false) => {
                if GetCapture() == hwnd {
                    let _ = ReleaseCapture();
                }
            }
            None => {}
        }
        if let Some(uri) = post.uri {
            cc::open_uri(uri);
        }
        if let Some(fg) = post.restore_fg {
            if IsWindow(Some(fg)).as_bool() {
                let _ = SetForegroundWindow(fg);
            }
        }
        if post.rebuild && !post.destroy {
            rebuild(hwnd);
        }
        if post.destroy {
            let st = STATE.with(|c| c.try_borrow_mut().ok().and_then(|mut g| if g.as_ref().map(|s| s.hwnd == hwnd).unwrap_or(false) { g.take() } else { None }));
            if let Some(s) = &st {
                forget(s);
            }
            if GetCapture() == hwnd {
                let _ = ReleaseCapture();
            }
            let _ = DestroyWindow(hwnd);
            drop(st);
        }
    }
}

fn handle(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
    if msg == WM_DESTROY {
        let st = STATE.with(|c| c.try_borrow_mut().ok().and_then(|mut g| if g.as_ref().map(|s| s.hwnd == hwnd).unwrap_or(false) { g.take() } else { None }));
        if let Some(s) = &st {
            forget(s);
        }
        drop(st);
        return None;
    }
    let mut post = Post::default();
    let res = STATE.with(|c| {
        let Ok(mut g) = c.try_borrow_mut() else {
            // повторный вход: запоминаем то, что нельзя потерять, разберём в следующем кадре
            let bit = match msg {
                WM_APP_BACKDROP => 1,
                WM_MX_AUDIO => 2,
                WM_MX_META => 4,
                WM_TIMER if wp.0 == T_POLL => 8,
                _ => 0,
            };
            if bit != 0 {
                LOST.with(|l| l.set(l.get() | bit));
            }
            return None;
        };
        match g.as_mut() {
            Some(st) if st.hwnd == hwnd => st.on_message(msg, wp, lp, &mut post),
            _ => None,
        }
    });
    apply(hwnd, post);
    res
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle(hwnd, msg, wp, lp)));
    match r {
        Ok(Some(res)) => res,
        Ok(None) => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
        Err(_) => {
            crate::log("микшер: паника в обработчике, закрываю");
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_MX_KILL, WPARAM(0), LPARAM(0));
                DefWindowProcW(hwnd, msg, wp, lp)
            }
        }
    }
}

// ---------------- тесты ----------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixer_layout() {
        // попадания: общая громкость, строки приложений, ссылка внизу
        let m = master_rect();
        let (x0, _, cy) = row_slider(m);
        assert_eq!(hit_test(3, x0 + 10.0, cy), Some(Hit::MasterSlider));
        assert_eq!(hit_test(3, row_mute(m).0, row_mute(m).1), Some(Hit::MasterMute));
        let r2 = row_rect(2);
        let (x0, x1, cy) = row_slider(r2);
        assert_eq!(hit_test(3, (x0 + x1) / 2.0, cy), Some(Hit::Slider(2)));
        assert_eq!(hit_test(3, row_mute(r2).0, row_mute(r2).1), Some(Hit::Mute(2)));
        let fr = footer_rect(3);
        assert_eq!(hit_test(3, 100.0, (fr.top + fr.bottom) / 2.0), Some(Hit::Settings));
        // колесо: над шапкой и общей строкой общая громкость, над строкой её приложение
        assert_eq!(wheel_target(3, 100.0, 10.0), Some(None));
        assert_eq!(wheel_target(3, 100.0, (m.top + m.bottom) / 2.0), Some(None));
        assert_eq!(wheel_target(3, 30.0, (r2.top + r2.bottom) / 2.0), Some(Some(2)));
        assert_eq!(wheel_target(3, 30.0, fr.top + 3.0), None);
        // высота: пустой список как одна строка, не больше MAX_ROWS
        assert_eq!(panel_size(0), panel_size(1));
        assert_eq!(panel_size(MAX_ROWS + 5), panel_size(MAX_ROWS));
        assert_eq!(panel_size(3).1 - panel_size(2).1, ROW_H);
        for n in [0usize, 1, 4, MAX_ROWS] {
            let (pw, ph) = panel_size(n);
            for (_, rc) in zones(n) {
                assert!(rc.right <= pw && rc.bottom <= ph, "зона за краем панели при {n} строках");
            }
        }
        // индексы попаданий не пересекаются
        let mut seen = std::collections::HashSet::new();
        for h in [Hit::MasterSlider, Hit::MasterMute, Hit::Settings].into_iter().chain((0..MAX_ROWS).map(Hit::Slider)).chain((0..MAX_ROWS).map(Hit::Mute)) {
            assert!(h.idx() < N_HIT && seen.insert(h.idx()));
        }
    }

    fn fake_group(key: &str, path: &str, vol: f32, mute: bool, system: bool) -> Group {
        Group { key: key.into(), path: path.into(), system, session_name: String::new(), vols: Vec::new(), vol, mute }
    }

    #[test]
    fn mixer_rows_sorted_and_named() {
        let mut rows = vec![
            Row::new(fake_group("#system", "", 1.0, false, true)),
            Row::new(fake_group("c:\\b\\zeta.exe", "C:\\b\\zeta.exe", 0.5, false, false)),
            Row::new(fake_group("c:\\a\\alpha.exe", "C:\\a\\Alpha.exe", 0.2, true, false)),
        ];
        sort_rows(&mut rows);
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["Alpha", "zeta", "Системные звуки"]);
        assert!(!rows[0].held());
    }

    /// Только чтение: какие сессии звука видны на этом ПК (в лог).
    #[test]
    fn mixer_read_sessions() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).expect("enumerator");
            match read_groups(&en) {
                Ok(g) => {
                    let list: Vec<String> = g.iter().map(|x| format!("{} ({} сессий, {:.0}%{})", if x.system { "системные" } else { &x.key }, x.vols.len(), x.vol * 100.0, if x.mute { ", без звука" } else { "" })).collect();
                    crate::log(&format!("микшер тест: {}", list.join("; ")));
                }
                Err(e) => crate::log(&format!("микшер тест: сессии не прочитались: {e}")),
            }
        }
    }

    fn read_back(g: &crate::gfx::Gfx) -> Vec<u8> {
        use windows::Win32::Graphics::Direct3D11::*;
        unsafe {
            let mut td = D3D11_TEXTURE2D_DESC::default();
            g.backbuf.GetDesc(&mut td);
            let sd = D3D11_TEXTURE2D_DESC { Usage: D3D11_USAGE_STAGING, BindFlags: 0, CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32, MiscFlags: 0, ..td };
            let mut st = None;
            g.d3d.CreateTexture2D(&sd, None, Some(&mut st)).expect("staging");
            let st = st.expect("staging");
            g.ctx.CopyResource(&st, &g.backbuf);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            g.ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m)).expect("map");
            let row = (td.Width * 4) as usize;
            let mut out = vec![0u8; row * td.Height as usize];
            for y in 0..td.Height as usize {
                let src = std::slice::from_raw_parts((m.pData as *const u8).add(y * m.RowPitch as usize), row);
                out[y * row..(y + 1) * row].copy_from_slice(src);
            }
            g.ctx.Unmap(&st, 0);
            out
        }
    }

    fn save_png(px: &[u8], w: u32, h: u32, path: &str) {
        use windows::core::{GUID, HSTRING};
        use windows::Win32::Graphics::Imaging::*;
        let mut out = px.to_vec();
        for p in out.chunks_exact_mut(4) {
            let a = p[3] as f32 / 255.0;
            if a > 0.0 {
                for c in p.iter_mut().take(3) {
                    *c = (*c as f32 / a).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
        unsafe {
            let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).expect("wic");
            let stream = wic.CreateStream().expect("stream");
            stream.InitializeFromFilename(&HSTRING::from(path), GENERIC_WRITE.0).expect("файл превью");
            let enc = wic.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null()).expect("png");
            enc.Initialize(&stream, WICBitmapEncoderNoCache).expect("enc init");
            let mut frame = None;
            let mut bag = None;
            enc.CreateNewFrame(&mut frame, &mut bag).expect("frame");
            let frame = frame.expect("frame");
            frame.Initialize(bag.as_ref()).expect("frame init");
            frame.SetSize(w, h).expect("size");
            let mut fmt: GUID = GUID_WICPixelFormat32bppBGRA;
            frame.SetPixelFormat(&mut fmt).expect("fmt");
            frame.WritePixels(h, w * 4, &out).expect("write");
            frame.Commit().expect("commit");
            enc.Commit().expect("commit");
        }
    }

    /// Микшер в скрытое окно, PNG в папку проекта. Строки придуманные (громкость ничья не меняется),
    /// значки настоящие из системных exe.
    #[test]
    fn mixer_preview_png() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let hinst: HINSTANCE = GetModuleHandleW(None).expect("module").into();
            assert!(register_class(hinst));
            let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let (mon, _) = cc::monitor_info(hmon);
            let s = 1.25;
            let dir = env!("CARGO_MANIFEST_DIR");
            let win = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
            let fake = [
                ("Яндекс Браузер", format!("{win}\\explorer.exe"), 0.72, false),
                ("Discord", format!("{win}\\System32\\mspaint.exe"), 0.45, false),
                ("Telegram", format!("{win}\\System32\\notepad.exe"), 0.30, true),
                ("Игра", "C:\\Нет\\такого\\game.exe".to_string(), 0.9, false),
            ];
            let mut rows: Vec<Row> = Vec::new();
            for (name, path, vol, mute) in &fake {
                let key = path.to_lowercase();
                let icon = crate::icons::for_path(path, ICON_PX);
                META.lock().unwrap().get_or_insert_with(HashMap::new).insert(key.clone(), Meta { name: name.to_string(), icon });
                rows.push(Row::new(fake_group(&key, path, *vol, *mute, false)));
            }
            rows.push(Row::new(fake_group("#system", "", 1.0, false, true)));
            sort_rows(&mut rows);
            let (pw, ph) = panel_size(rows.len());
            let (wx, wy, ww, wh, ax) = place(mon.left + 1100, mon.top + 32, mon, s, pw, ph);
            let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP, CLASS, w!("AquaShell Mixer Test"), WS_POPUP, wx, wy, ww, wh, None, None, Some(hinst), None).expect("окно");
            assert!(!IsWindowVisible(hwnd).as_bool());
            let mut st = St::new(hwnd, s, hmon, mon, (ww, wh), ax, true, Bg::Wallpaper, rows).expect("состояние");
            assert_eq!(st.rows.len(), 5);
            assert!(st.bitmaps.len() >= 2, "значки не загрузились: {}", st.bitmaps.len());
            assert_eq!(st.rows[4].name, "Системные звуки");
            // строка с наведением: видно стеклянную подложку и ручку
            st.hov[Hit::Slider(1).idx()].snap(1.0);
            st.op.snap(1.0);
            st.sc.snap(1.0);
            for r in st.rows.iter_mut() {
                let (t, m) = (r.t.target, r.mk.target);
                r.t.snap(t);
                r.mk.snap(m);
            }
            st.master_t.snap(st.master_t.target);
            st.master_mk.snap(st.master_mk.target);
            assert!(st.render(false), "кадр не нарисовался");
            let res = st.res.as_ref().expect("ресурсы");
            let px = read_back(&res.g);
            let (cw, ch) = (res.g.w, res.g.h);
            let at = |x: u32, y: u32| px[((y * cw + x) * 4 + 3) as usize];
            assert!(at(cw / 2, ch / 2) > 240, "центр панели alpha {}", at(cw / 2, ch / 2));
            assert!(at(0, 0) < 8, "угол окна должен быть прозрачным");
            save_png(&px, cw, ch, &format!("{dir}\\preview_mixer.png"));
            // ноль кадров в покое: всё на месте, ввода нет
            st.need_frame = false;
            st.want_live = false;
            assert!(!st.wants_frames(), "микшер в покое просит кадры");
            // колесо над строкой копит дельту (без настоящих сессий громкость меняется только у нас)
            let i = 0;
            let rc = row_rect(i);
            let before = st.rows[i].g.vol;
            st.wheel(60, false, 30.0, (rc.top + rc.bottom) / 2.0);
            st.wheel(60, false, 30.0, (rc.top + rc.bottom) / 2.0);
            assert!((st.rows[i].g.vol - (before + 0.02).min(1.0)).abs() < 0.001, "колесо: {} -> {}", before, st.rows[i].g.vol);
            assert!(st.rows[i].held());
            drop(st);
            let _ = DestroyWindow(hwnd);
        }
    }
}
