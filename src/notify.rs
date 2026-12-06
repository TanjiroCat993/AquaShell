//! Уведомления Windows в стиле macOS: стеклянные баннеры сверху справа под строкой меню.
//!
//! Откуда берутся уведомления: UserNotificationListener (WinRT). Ему нужны идентичность пакета
//! (sparse package с разрешением на этот exe) и согласие пользователя в «Параметры - Конфиденциальность -
//! Доступ к уведомлениям». Без идентичности слушатель недоступен: модуль тихо отключается, пишет причину в
//! лог, и системные баннеры Windows остаются как были (мы их не гасим). Появится идентичность, и всё
//! заработает без правок кода.
//!
//! Слушатель опрашивается раз в секунду в своём потоке (событие NotificationChanged требует фоновой
//! задачи, опрос проще и надёжнее). Первый опрос только запоминает уже лежащие в центре уведомлений.
//! Новые уходят в очередь, главный поток рисует баннеры (кадры только пока они видны).
//!
//! Баннер: окно WS_EX_NOACTIVATE | TOOLWINDOW | TOPMOST, фокус не берёт, в Alt+Tab не попадает.
//! Въезжает справа пружиной, висит 5 с (наведение держит), уходит вправо. Клик открывает программу,
//! правый клик закрывает баннер. Настройка `notify` в settings.txt: 0 выключает (по умолчанию включено).

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::UI::Notifications::Management::{UserNotificationListener, UserNotificationListenerAccessStatus};
use windows::UI::Notifications::NotificationKinds;
use windows_numerics::Matrix3x2;

use crate::anim::Spring;
use crate::dockglass::{DockGlass, DockParams};
use crate::gfx::{color, rect, Gfx};

const CLASS: PCWSTR = w!("AquaShellNotify");
const WM_MOUSELEAVE: u32 = 0x02A3;

// ---- раскладка (логические пиксели, умножаются на масштаб монитора) ----
/// ширина баннера
const BW: f32 = 360.0;
/// высота баннера
const BH: f32 = 72.0;
/// просвет между баннерами
const GAP: f32 = 8.0;
/// запас окна под тень вокруг баннера
const M: f32 = 14.0;
/// отступ баннера от правого края экрана
const EDGE: f32 = 10.0;
/// отступ от низа строки меню
const TOP_GAP: f32 = 6.0;
/// сколько баннеров одновременно (старый уходит, когда приходит лишний)
const MAXN: usize = 4;
/// сколько секунд висит баннер без наведения
const HOLD_S: f32 = 5.0;
const RADIUS: f32 = 20.0;
const ICON: f32 = 38.0;

// ---------------- слушатель уведомлений (свой поток) ----------------

struct Incoming {
    aumid: String,
    app: String,
    title: String,
    body: String,
}

static QUEUE: Mutex<VecDeque<Incoming>> = Mutex::new(VecDeque::new());
static ENABLED: AtomicBool = AtomicBool::new(true);
static STOP: AtomicBool = AtomicBool::new(false);
static MAIN_THREAD: AtomicU32 = AtomicU32::new(0);

fn setting_enabled() -> bool {
    crate::setting("notify").as_deref() != Some("0")
}

fn wake_main() {
    let t = MAIN_THREAD.load(Ordering::Acquire);
    if t != 0 {
        unsafe {
            let _ = PostThreadMessageW(t, WM_NULL, WPARAM(0), LPARAM(0));
        }
    }
}

/// Тексты уведомления: первая строка заголовок, остальные склеены в текст.
fn read_notification(n: &windows::UI::Notifications::UserNotification) -> Option<Incoming> {
    let (aumid, app) = match n.AppInfo() {
        Ok(ai) => {
            let aumid = ai.AppUserModelId().map(|s| s.to_string_lossy()).unwrap_or_default();
            let name = ai.DisplayInfo().and_then(|d| d.DisplayName()).map(|s| s.to_string_lossy()).unwrap_or_default();
            (aumid, name)
        }
        Err(_) => (String::new(), String::new()),
    };
    let visual = n.Notification().ok()?.Visual().ok()?;
    let binding = visual.GetBinding(&windows::core::HSTRING::from("ToastGeneric")).ok().or_else(|| visual.Bindings().ok().and_then(|b| b.GetAt(0).ok()))?;
    let mut texts: Vec<String> = Vec::new();
    for t in &binding.GetTextElements().ok()? {
        let s = t.Text().map(|s| s.to_string_lossy()).unwrap_or_default();
        let s = s.trim().to_string();
        if !s.is_empty() {
            texts.push(s);
        }
    }
    if texts.is_empty() {
        return None;
    }
    let title = texts.remove(0);
    let body = texts.join(" ");
    let app = if app.is_empty() { aumid.clone() } else { app };
    Some(Incoming { aumid, app, title, body })
}

/// Цикл опроса. Ok(()) при остановке или когда слушатель недоступен (причина в логе).
fn listen() -> Result<()> {
    let l = UserNotificationListener::Current()?;
    // GetAccessStatus без идентичности пакета даёт ошибку: это и есть «слушатель недоступен»
    let mut st = l.GetAccessStatus()?;
    if st == UserNotificationListenerAccessStatus::Unspecified {
        st = l.RequestAccessAsync()?.join()?;
    }
    if st != UserNotificationListenerAccessStatus::Allowed {
        crate::log("уведомления: доступ к уведомлениям не разрешён пользователем (Параметры - Конфиденциальность - Уведомления), баннеры AquaShell выключены");
        return Ok(());
    }
    crate::log("уведомления: слушатель работает");
    let mut seen: std::collections::HashSet<u32> = std::collections::HashSet::new();
    let mut baseline = false;
    let mut fails = 0;
    while !STOP.load(Ordering::Acquire) {
        if !ENABLED.load(Ordering::Acquire) {
            seen.clear();
            baseline = false;
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        match l.GetNotificationsAsync(NotificationKinds::Toast).and_then(|op| op.join()) {
            Ok(list) => {
                fails = 0;
                let mut now: std::collections::HashSet<u32> = std::collections::HashSet::new();
                let mut fresh = Vec::new();
                for n in &list {
                    let Ok(id) = n.Id() else { continue };
                    now.insert(id);
                    if baseline && !seen.contains(&id) {
                        if let Some(inc) = read_notification(&n) {
                            fresh.push(inc);
                        }
                    }
                }
                seen = now;
                baseline = true;
                if !fresh.is_empty() {
                    if let Ok(mut q) = QUEUE.lock() {
                        q.extend(fresh);
                    }
                    wake_main();
                }
            }
            Err(e) => {
                fails += 1;
                if fails >= 5 {
                    crate::log(&format!("уведомления: опрос слушателя не удаётся, останавливаюсь: {e}"));
                    return Ok(());
                }
            }
        }
        for _ in 0..10 {
            if STOP.load(Ordering::Acquire) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    Ok(())
}

fn spawn_listener() {
    let _ = std::thread::Builder::new().name("notify-listener".into()).spawn(|| unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let r = std::panic::catch_unwind(|| listen());
        match r {
            Ok(Ok(())) => {}
            Ok(Err(e)) => crate::log(&format!("уведомления: слушатель недоступен (нет идентичности пакета или доступа), баннеры выключены: {e}")),
            Err(_) => crate::log("уведомления: паника в слушателе, баннеры выключены"),
        }
        CoUninitialize();
    });
}

// ---------------- состояние баннеров (главный поток) ----------------

struct Banner {
    app: String,
    title: String,
    body: String,
    aumid: String,
    icon: Option<ID2D1Bitmap1>,
    /// сколько секунд осталось висеть
    remaining: f32,
    leaving: bool,
    /// 0 = за краем справа, 1 = на месте
    slide: Spring,
    /// верх баннера (логические пиксели окна)
    y: Spring,
    hov: Spring,
}

struct Fonts {
    app: IDWriteTextFormat,
    title: IDWriteTextFormat,
    body: IDWriteTextFormat,
    time: IDWriteTextFormat,
}

struct St {
    hwnd: HWND,
    g: Gfx,
    glass: Option<DockGlass>,
    brush: ID2D1SolidColorBrush,
    f: Fonts,
    s: f32,
    banners: Vec<Banner>,
    /// курсор в клиентских физических пикселях окна
    mouse: Option<(i32, i32)>,
    tracking: bool,
    need_frame: bool,
    last: Instant,
}

thread_local! {
    static STATE: RefCell<Option<St>> = const { RefCell::new(None) };
    static CLASS_OK: Cell<bool> = const { Cell::new(false) };
}

fn slide_spring(v: f32) -> Spring {
    Spring::unit(v, 0.46, 0.80)
}

fn slot_y(i: usize) -> f32 {
    M + i as f32 * (BH + GAP)
}

fn window_logical() -> (f32, f32) {
    (M + BW + EDGE, M + MAXN as f32 * (BH + GAP) + M)
}

/// Сдвиг баннера вправо в логических пикселях при slide (1 = на месте).
fn offset_x(slide: f32) -> f32 {
    ((1.0 - slide) * (BW + EDGE + M)).max(-8.0)
}

fn make_bitmap(g: &Gfx, ic: &crate::icons::Icon) -> Option<ID2D1Bitmap1> {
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
    unsafe { g.d2d.CreateBitmap(D2D_SIZE_U { width: ic.w, height: ic.h }, Some(ic.pixels.as_ptr() as *const _), ic.w * 4, &props).ok() }
}

fn norm(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(|c| c.to_lowercase()).collect()
}

fn exe_stem(p: &str) -> String {
    let name = p.rsplit(['\\', '/']).next().unwrap_or(p);
    name.rsplit_once('.').map(|(a, _)| a).unwrap_or(name).to_string()
}

/// Окно программы, приславшей уведомление: по AUMID, потом по имени exe и отображаемому имени.
fn find_window(aumid: &str, app: &str) -> Option<crate::winlist::AppWindow> {
    let list = crate::winlist::list();
    if !aumid.is_empty() {
        if let Some(w) = list.iter().find(|w| w.aumid.as_deref().map(|a| a.eq_ignore_ascii_case(aumid)).unwrap_or(false)) {
            return Some(w.clone());
        }
    }
    let na = norm(aumid);
    let nn = norm(app);
    list.into_iter().find(|w| {
        let stem = norm(&exe_stem(&w.exe));
        if stem.len() < 3 {
            return false;
        }
        (!na.is_empty() && (na == stem || (stem.len() >= 4 && na.contains(&stem)))) || (!nn.is_empty() && (nn == stem || norm(&crate::icons::display_name(&w.exe)) == nn))
    })
}

fn app_icon(aumid: &str, app: &str) -> Option<crate::icons::Icon> {
    if !aumid.is_empty() {
        if let Some(ic) = crate::icons::for_aumid(aumid, 96) {
            return Some(ic);
        }
        if aumid.to_lowercase().ends_with(".exe") {
            if let Some(ic) = crate::icons::for_path(aumid, 96) {
                return Some(ic);
            }
        }
    }
    let w = find_window(aumid, app)?;
    crate::icons::for_path(&w.exe, 96)
}

impl St {
    fn new(hwnd: HWND, ww: i32, wh: i32, wx: i32, wy: i32, mon: RECT, s: f32) -> Result<St> {
        let g = Gfx::new(hwnd, ww as u32, wh as u32)?;
        let glass = match DockGlass::new(&g) {
            Ok(gl) => {
                // снимок экрана под окном до показа: за баннерами видно то, что под ними
                if !gl.backdrop_from_screen(&g, wx, wy) {
                    gl.backdrop_from_wallpaper(&g, mon, RECT { left: wx, top: wy, right: wx + ww, bottom: wy + wh });
                }
                Some(gl)
            }
            Err(e) => {
                crate::log(&format!("уведомления: стекло недоступно, рисую простые баннеры: {e}"));
                None
            }
        };
        let brush = unsafe { g.d2d.CreateSolidColorBrush(&color(1.0, 1.0, 1.0, 1.0), None)? };
        let dw = &g.dwrite;
        let fam = w!("Segoe UI Variable Text");
        let lead = DWRITE_TEXT_ALIGNMENT_LEADING;
        let f = Fonts {
            app: crate::ccenter::text_format(dw, fam, DWRITE_FONT_WEIGHT_SEMI_BOLD, 11.5, lead)?,
            title: crate::ccenter::text_format(dw, fam, DWRITE_FONT_WEIGHT_SEMI_BOLD, 13.0, lead)?,
            body: crate::ccenter::text_format(dw, fam, DWRITE_FONT_WEIGHT_NORMAL, 12.5, lead)?,
            time: crate::ccenter::text_format(dw, fam, DWRITE_FONT_WEIGHT_NORMAL, 11.0, DWRITE_TEXT_ALIGNMENT_TRAILING)?,
        };
        Ok(St { hwnd, g, glass, brush, f, s, banners: Vec::new(), mouse: None, tracking: false, need_frame: true, last: Instant::now() })
    }

    fn add(&mut self, inc: Incoming) {
        // лишние (старше MAXN) начинают уходить сразу
        let live: Vec<usize> = self.banners.iter().enumerate().filter(|(_, b)| !b.leaving).map(|(i, _)| i).collect();
        if live.len() >= MAXN {
            for &i in live.iter().skip(MAXN - 1) {
                self.banners[i].leaving = true;
                self.banners[i].slide.set(0.0);
            }
        }
        let icon = app_icon(&inc.aumid, &inc.app).and_then(|ic| make_bitmap(&self.g, &ic));
        // новый сверху, остальные съезжают вниз
        let mut slide = slide_spring(0.0);
        slide.set(1.0);
        let mut y = Spring::apple(slot_y(0), 0.42, 0.86);
        y.snap(slot_y(0));
        self.banners.insert(
            0,
            Banner { app: inc.app, title: inc.title, body: inc.body, aumid: inc.aumid, icon, remaining: HOLD_S, leaving: false, slide, y, hov: Spring::unit(0.0, 0.25, 0.9) },
        );
        for (i, b) in self.banners.iter_mut().enumerate().skip(1) {
            b.y.set(slot_y(i));
        }
        self.need_frame = true;
    }

    fn banner_rect_px(&self, b: &Banner) -> (f32, f32, f32, f32) {
        let s = self.s;
        let x0 = (M + offset_x(b.slide.value)) * s;
        (x0, b.y.value * s, x0 + BW * s, (b.y.value + BH) * s)
    }

    fn hit(&self, x: i32, y: i32) -> Option<usize> {
        let (x, y) = (x as f32, y as f32);
        self.banners.iter().position(|b| {
            let (l, t, r, bt) = self.banner_rect_px(b);
            !b.leaving && b.slide.value > 0.25 && x >= l && x < r && y >= t && y < bt
        })
    }

    fn wants_frames(&self) -> bool {
        !self.banners.is_empty()
    }

    fn frame(&mut self) -> bool {
        let now = Instant::now();
        let mut dt = now.duration_since(self.last).as_secs_f32();
        if dt > 0.1 {
            dt = 1.0 / 60.0;
        }
        let dt = dt.clamp(0.001, 0.05);
        self.last = now;
        let hover = self.mouse.and_then(|(x, y)| self.hit(x, y));
        let mut moving = false;
        for (i, b) in self.banners.iter_mut().enumerate() {
            let hovered = hover == Some(i);
            b.hov.set(if hovered { 1.0 } else { 0.0 });
            if !b.leaving && !hovered && b.slide.settled() {
                b.remaining -= dt;
                if b.remaining <= 0.0 {
                    b.leaving = true;
                    b.slide.set(0.0);
                }
            }
            b.slide.step(dt);
            b.y.step(dt);
            b.hov.step(dt);
            if !b.slide.settled() || !b.y.settled() || !b.hov.settled() {
                moving = true;
            }
        }
        // ушедшие за край убираем, остальные съезжают вверх
        let before = self.banners.len();
        self.banners.retain(|b| !(b.leaving && b.slide.value <= 0.01 && b.slide.settled()));
        if self.banners.len() != before {
            for (i, b) in self.banners.iter_mut().enumerate() {
                b.y.set(slot_y(i));
            }
            moving = true;
        }
        if self.banners.is_empty() {
            return true;
        }
        if moving || self.need_frame {
            self.need_frame = false;
            return self.render();
        }
        true
    }

    fn set_brush(&self, c: D2D1_COLOR_F) -> &ID2D1SolidColorBrush {
        unsafe { self.brush.SetColor(&c) };
        &self.brush
    }

    fn text(&self, s: &str, f: &IDWriteTextFormat, rc: D2D_RECT_F, c: D2D1_COLOR_F) {
        let t: Vec<u16> = s.encode_utf16().collect();
        unsafe { self.g.d2d.DrawText(&t, f, &rc, self.set_brush(c), D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL) };
    }

    fn render(&self) -> bool {
        let s = self.s;
        self.g.clear();
        if let Some(gl) = &self.glass {
            for b in &self.banners {
                let ox = offset_x(b.slide.value);
                let p = DockParams {
                    view_size: [self.g.w as f32, self.g.h as f32],
                    panel_center: [(M + ox + BW / 2.0) * s, (b.y.value + BH / 2.0) * s],
                    panel_half: [BW / 2.0 * s, BH / 2.0 * s],
                    radius: RADIUS * s,
                    liquid: 0.72 + 0.2 * b.hov.value.clamp(0.0, 1.0),
                    time: 0.0,
                    dpi: s,
                    mouse: [-1.0, -1.0],
                    opacity: 1.0,
                    ..Default::default()
                };
                gl.draw_panel(&self.g, &p);
            }
        }
        let d = &self.g.d2d;
        let r = unsafe {
            d.BeginDraw();
            d.SetTransform(&Matrix3x2 { m11: s, m12: 0.0, m21: 0.0, m22: s, m31: 0.0, m32: 0.0 });
            for b in &self.banners {
                self.draw_banner(b);
            }
            d.EndDraw(None, None)
        };
        if let Err(e) = r {
            crate::log(&format!("уведомления: EndDraw: {e}"));
            return false;
        }
        self.g.present();
        true
    }

    fn draw_banner(&self, b: &Banner) {
        let ox = M + offset_x(b.slide.value);
        let top = b.y.value;
        let card = rect(ox, top, ox + BW, top + BH);
        let d = &self.g.d2d;
        let rr = |rc: D2D_RECT_F, r: f32| D2D1_ROUNDED_RECT { rect: rc, radiusX: r, radiusY: r };
        unsafe {
            if self.glass.is_none() {
                d.FillRoundedRectangle(&rr(card, RADIUS), self.set_brush(color(0.10, 0.10, 0.12, 0.96)));
            }
            // тонкая светлая кромка (стекло шейдера даёт блик, кромка держит форму на светлом фоне)
            let lw = 1.0 / self.s.max(0.1);
            let edge = rect(card.left + lw / 2.0, card.top + lw / 2.0, card.right - lw / 2.0, card.bottom - lw / 2.0);
            d.DrawRoundedRectangle(&rr(edge, RADIUS - lw / 2.0), self.set_brush(color(1.0, 1.0, 1.0, 0.16 + 0.08 * b.hov.value.clamp(0.0, 1.0))), lw, None);
            // значок программы
            let ir = rect(ox + 14.0, top + (BH - ICON) / 2.0, ox + 14.0 + ICON, top + (BH + ICON) / 2.0);
            match &b.icon {
                Some(bmp) => d.DrawBitmap(bmp, Some(&ir), 1.0, D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None),
                None => {
                    d.FillRoundedRectangle(&rr(ir, 9.0), self.set_brush(color(1.0, 1.0, 1.0, 0.14)));
                    let letter: String = b.app.chars().next().map(|c| c.to_uppercase().collect()).unwrap_or_else(|| "?".into());
                    self.text(&letter, &self.f.title, ir, color(1.0, 1.0, 1.0, 0.85));
                }
            }
        }
        let tx = ox + 14.0 + ICON + 11.0;
        let tr = ox + BW - 14.0;
        self.text(&b.app, &self.f.app, rect(tx, top + 9.0, tr - 52.0, top + 25.0), color(1.0, 1.0, 1.0, 0.6));
        self.text("сейчас", &self.f.time, rect(tr - 52.0, top + 9.0, tr, top + 25.0), color(1.0, 1.0, 1.0, 0.5));
        let (title_top, body_top) = (top + 25.0, top + 44.0);
        self.text(&b.title, &self.f.title, rect(tx, title_top, tr, title_top + 19.0), color(1.0, 1.0, 1.0, 0.96));
        if !b.body.is_empty() {
            self.text(&b.body, &self.f.body, rect(tx, body_top, tr, body_top + 19.0), color(1.0, 1.0, 1.0, 0.78));
        }
    }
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
            crate::log("уведомления: RegisterClassExW не удался");
            return false;
        }
    }
    CLASS_OK.with(|c| c.set(true));
    true
}

fn create_window() -> Result<St> {
    unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None)?.into();
        if !register_class(hinst) {
            return Err(windows::core::Error::from(E_FAIL));
        }
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let (mon, s) = crate::ccenter::monitor_info(hmon);
        let (lw, lh) = window_logical();
        let (ww, wh) = ((lw * s).round() as i32, (lh * s).round() as i32);
        let wx = mon.right - ww;
        let wy = mon.top + ((crate::menubar::BAR_H + TOP_GAP) * s).round() as i32 - (M * s).round() as i32;
        let ex = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_NOREDIRECTIONBITMAP;
        let hwnd = CreateWindowExW(ex, CLASS, w!("Уведомления AquaShell"), WS_POPUP, wx, wy, ww, wh, None, None, Some(hinst), None)?;
        let pref = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &pref as *const _ as *const _, std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32);
        match St::new(hwnd, ww, wh, wx, wy, mon, s) {
            Ok(st) => {
                // пустой прозрачный кадр до показа, чтобы не мелькнул мусор
                st.render();
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                Ok(st)
            }
            Err(e) => {
                let _ = DestroyWindow(hwnd);
                Err(e)
            }
        }
    }
}

/// Окно создаётся лениво при первом уведомлении и уничтожается, когда баннеров не осталось
/// (следующее снова снимет свежий фон).
fn kill_window() {
    let st = STATE.with(|c| c.try_borrow_mut().ok().and_then(|mut g| g.take()));
    if let Some(st) = st {
        let h = st.hwnd;
        drop(st);
        unsafe {
            let _ = DestroyWindow(h);
        }
    }
}

// ---------------- общий интерфейс модуля ----------------

pub fn start(_hinst: HINSTANCE) {
    MAIN_THREAD.store(unsafe { GetCurrentThreadId() }, Ordering::Release);
    ENABLED.store(setting_enabled(), Ordering::Release);
    spawn_listener();
}

pub fn reload_settings() {
    let on = setting_enabled();
    ENABLED.store(on, Ordering::Release);
    if !on {
        if let Ok(mut q) = QUEUE.lock() {
            q.clear();
        }
        // показанные баннеры доигрывают уход
        STATE.with(|c| {
            if let Ok(mut g) = c.try_borrow_mut() {
                if let Some(st) = g.as_mut() {
                    for b in st.banners.iter_mut() {
                        b.leaving = true;
                        b.slide.set(0.0);
                    }
                }
            }
        });
    }
}

pub fn wants_frames() -> bool {
    if QUEUE.lock().map(|q| !q.is_empty()).unwrap_or(false) {
        return true;
    }
    STATE.with(|c| c.try_borrow().ok().and_then(|g| g.as_ref().map(|st| st.wants_frames())).unwrap_or(false))
}

pub fn frame() {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let incoming: Vec<Incoming> = if ENABLED.load(Ordering::Acquire) { QUEUE.lock().map(|mut q| q.drain(..).collect()).unwrap_or_default() } else { Vec::new() };
        let have = STATE.with(|c| c.try_borrow().map(|g| g.is_some()).unwrap_or(true));
        if !have && !incoming.is_empty() {
            match create_window() {
                Ok(st) => STATE.with(|c| {
                    if let Ok(mut g) = c.try_borrow_mut() {
                        *g = Some(st);
                    }
                }),
                Err(e) => {
                    crate::log(&format!("уведомления: окно баннера не создалось: {e}"));
                    return;
                }
            }
        }
        let mut dead = false;
        STATE.with(|c| {
            if let Ok(mut g) = c.try_borrow_mut() {
                if let Some(st) = g.as_mut() {
                    for inc in incoming {
                        st.add(inc);
                    }
                    if st.wants_frames() {
                        dead = !st.frame() || !st.wants_frames();
                    } else {
                        dead = true;
                    }
                }
            }
        });
        if dead {
            kill_window();
        }
    }));
    if r.is_err() {
        crate::log("уведомления: паника в кадре, закрываю баннеры");
        kill_window();
    }
}

pub fn shutdown() {
    STOP.store(true, Ordering::Release);
    kill_window();
}

// ---------------- сообщения окна ----------------

fn client_point(hwnd: HWND, lp: LPARAM) -> (i32, i32) {
    let _ = hwnd;
    (lp.0 as i16 as i32, (lp.0 >> 16) as i16 as i32)
}

/// Действие по клику: найти и поднять окно программы (вне заимствования состояния).
fn open_app(aumid: &str, app: &str) {
    if let Some(w) = find_window(aumid, app) {
        crate::winlist::activate(w.hwnd);
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => {
            // мимо баннеров окно прозрачно для мыши
            let mut pt = POINT { x: lp.0 as i16 as i32, y: (lp.0 >> 16) as i16 as i32 };
            let _ = ScreenToClient(hwnd, &mut pt);
            let over = STATE.with(|c| c.try_borrow().ok().map(|g| g.as_ref().map(|st| st.hit(pt.x, pt.y).is_some()).unwrap_or(false)).unwrap_or(true));
            return LRESULT((if over { HTCLIENT as i32 } else { HTTRANSPARENT }) as isize);
        }
        WM_MOUSEMOVE => {
            let (x, y) = client_point(hwnd, lp);
            STATE.with(|c| {
                if let Ok(mut g) = c.try_borrow_mut() {
                    if let Some(st) = g.as_mut() {
                        st.mouse = Some((x, y));
                        st.need_frame = true;
                        if !st.tracking {
                            st.tracking = true;
                            let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                            let _ = TrackMouseEvent(&mut tme);
                        }
                    }
                }
            });
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            STATE.with(|c| {
                if let Ok(mut g) = c.try_borrow_mut() {
                    if let Some(st) = g.as_mut() {
                        st.mouse = None;
                        st.tracking = false;
                        st.need_frame = true;
                    }
                }
            });
            return LRESULT(0);
        }
        WM_SETCURSOR => {
            if (lp.0 & 0xFFFF) as u32 == HTCLIENT {
                if let Ok(c) = LoadCursorW(None, IDC_HAND) {
                    let _ = SetCursor(Some(c));
                }
                return LRESULT(1);
            }
        }
        WM_LBUTTONUP | WM_RBUTTONUP => {
            let (x, y) = client_point(hwnd, lp);
            let mut target: Option<(String, String)> = None;
            STATE.with(|c| {
                if let Ok(mut g) = c.try_borrow_mut() {
                    if let Some(st) = g.as_mut() {
                        if let Some(i) = st.hit(x, y) {
                            let b = &mut st.banners[i];
                            b.leaving = true;
                            b.slide.set(0.0);
                            st.need_frame = true;
                            if msg == WM_LBUTTONUP {
                                target = Some((b.aumid.clone(), b.app.clone()));
                            }
                        }
                    }
                }
            });
            if let Some((aumid, app)) = target {
                open_app(&aumid, &app);
            }
            wake_main();
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let _ = BeginPaint(hwnd, &mut ps);
            let _ = EndPaint(hwnd, &ps);
            STATE.with(|c| {
                if let Ok(mut g) = c.try_borrow_mut() {
                    if let Some(st) = g.as_mut() {
                        st.need_frame = true;
                    }
                }
            });
            return LRESULT(0);
        }
        WM_DPICHANGED | WM_DISPLAYCHANGE => return LRESULT(0),
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}
