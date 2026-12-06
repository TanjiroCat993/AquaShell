//! Окно «Изменить иконку…» для значка дока (как в MyDockFinder и «Свойствах» macOS).
//! Стеклянная панель в стиле окна настроек: светофор, крупное превью текущей иконки, сетка вариантов
//! (иконки из ресурсов exe/dll программы и картинки из %LOCALAPPDATA%\AquaShell\icons), кнопки
//! «Вернуть обычную» и «Открыть папку иконок». Выбор применяется сразу (icons.txt + сброс значка в доке).
//! PNG/ICO/EXE, брошенные на окно, копируются в папку icons и сразу применяются.
//!
//! Устройство как у settings.rs: состояние в thread_local, wndproc с catch_unwind, всё, что синхронно шлёт
//! сообщения, после заимствования (Post). Иконки грузит фоновый поток (диск и оболочка не держат UI),
//! плитки появляются пружинами по мере загрузки. В покое кадров нет.

use std::cell::{Cell, RefCell};
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Instant;

use windows::core::{w, Interface, Result, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dwm::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_numerics::{Matrix3x2, Vector2};

use crate::anim::{lerp, Spring};
use crate::dockglass::{Backdrop, DockGlass, DockParams, WM_APP_BACKDROP};
use crate::gfx::{color, rect, Gfx};
use crate::icons::{self, Icon, IconSpec};

const CLASS: PCWSTR = w!("AquaShellIconPick");
/// Внутреннее: закрыть сразу (после паники).
const WM_IP_KILL: u32 = 0x8000 + 0x3F8;
/// Фоновый загрузчик положил готовые иконки.
const WM_IP_LOADED: u32 = 0x8000 + 0x3F9;
const WM_MOUSELEAVE: u32 = 0x02A3;
/// WM_COPYGLOBALDATA: нужен для броска файлов из Проводника, если AquaShell запущен с правами администратора
const WM_COPYGLOBALDATA: u32 = 0x0049;
const T_DRAG: usize = 1;
const T_TOAST: usize = 2;
const T_SBAR: usize = 3;
const IDLE_FPS: u32 = 4;
const DRAG_FPS: u32 = 60;

// раскладка в логических px (панель PW x PH, вокруг окна поле MARGIN под край стекла)
const PW: f32 = 600.0;
const PH: f32 = 548.0;
const MARGIN: f32 = 26.0;
const RADIUS: f32 = 22.0;
const HEADER: f32 = 48.0;
const LIGHT_X0: f32 = 26.0;
const LIGHT_Y: f32 = 26.0;
const LIGHT_GAP: f32 = 20.0;
const LIGHT_R: f32 = 6.0;
const HERO_TOP: f32 = 50.0;
const HERO_BOTTOM: f32 = 172.0;
const HERO_ICON: f32 = 100.0;
const HERO_X: f32 = 34.0;
const BTN_H: f32 = 28.0;
const VIEW_TOP: f32 = 182.0;
const VIEW_BOTTOM: f32 = PH - 38.0;
const GX0: f32 = 20.0;
const GX1: f32 = PW - 20.0;
const COLS: usize = 6;
const CELL_ICON: f32 = 64.0;
const HEAD_H: f32 = 28.0;
const SEC_GAP: f32 = 12.0;
const DROP_H: f32 = 96.0;
const SB_X0: f32 = PW - 12.0;
const SB_X1: f32 = PW - 5.0;
const LIQUID: f32 = 0.32;
/// больше иконок из одного файла не показываем (у некоторых dll их тысячи)
const MAX_RES: u32 = 600;

const BLUE: (f32, f32, f32) = (0.039, 0.518, 1.0);
const RED: (f32, f32, f32) = (1.0, 0.271, 0.227);
const GREEN: (f32, f32, f32) = (0.188, 0.820, 0.345);
/// MyDockFinder: свои картинки программ (как в dock.rs), чтобы «обычная» совпадала с доком
const MDF: &str = "C:\\MyDockFinder";
const EXPLORER: &str = "c:\\windows\\explorer.exe";

const T_TITLE: &str = "Изменить иконку";
const T_RESET: &str = "Вернуть обычную";
const T_FOLDER: &str = "Открыть папку иконок";
const T_HINT: &str = "Перетащите PNG, ICO или EXE на окно, чтобы добавить свою иконку";

thread_local! {
    static STATE: RefCell<Option<St>> = const { RefCell::new(None) };
    static CLASS_OK: Cell<bool> = const { Cell::new(false) };
    /// просьба открыть (из меню дока): выполняем в кадре, вне обработчиков дока
    static PENDING: RefCell<Option<Req>> = const { RefCell::new(None) };
    static LOST_BACKDROP: Cell<bool> = const { Cell::new(false) };
    static LOST_LOADED: Cell<bool> = const { Cell::new(false) };
    static LOST_RELOAD: Cell<bool> = const { Cell::new(false) };
}

#[derive(Clone, Debug)]
struct Req {
    key: String,
    path: String,
    name: String,
    ax: i32,
    ay: i32,
}

/// Цвет акцента из настроек (ui_accent, как в окне настроек; «разноцветный» = синий).
fn accent_from(v: Option<&str>) -> (f32, f32, f32) {
    match v.unwrap_or("blue").trim() {
        "purple" => (0.749, 0.353, 0.949),
        "pink" => (1.0, 0.216, 0.373),
        "red" => RED,
        "orange" => (1.0, 0.624, 0.039),
        "yellow" => (1.0, 0.839, 0.039),
        "green" => GREEN,
        "graphite" => (0.596, 0.596, 0.616),
        _ => BLUE,
    }
}

fn plural(n: usize, one: &str, few: &str, many: &str) -> String {
    let (m10, m100) = (n % 10, n % 100);
    let w = if m10 == 1 && m100 != 11 {
        one
    } else if (2..=4).contains(&m10) && !(12..=14).contains(&m100) {
        few
    } else {
        many
    };
    format!("{n} {w}")
}

fn file_name(p: &str) -> &str {
    p.rsplit(['\\', '/']).next().unwrap_or(p)
}

fn exe_stem(path: &str) -> String {
    let file = file_name(path);
    file.rsplit_once('.').map(|(a, _)| a).unwrap_or(file).to_lowercase()
}

/// Подпись под именем: что сейчас стоит.
fn describe(current: Option<&str>) -> String {
    match current.and_then(icons::parse_spec) {
        None => "Сейчас: обычная иконка".into(),
        Some(IconSpec::Res(f, i)) => format!("Сейчас: {} · иконка {}", file_name(&f), i.saturating_add(1)),
        Some(IconSpec::File(f)) => format!("Сейчас: {}", file_name(&f)),
    }
}

/// Иконка без своей замены, как её берёт док (картинки MyDockFinder, потом оболочка).
fn default_icon(key: &str, path: &str, px: u32) -> Option<Icon> {
    let mdf = |rel: &str, plain: bool| -> Option<Icon> {
        let p = format!("{MDF}\\{rel}");
        if std::path::Path::new(&p).exists() {
            if plain { icons::from_file_plain(&p, px) } else { icons::from_file(&p, px) }
        } else {
            None
        }
    };
    if key == EXPLORER {
        if let Some(i) = mdf("icons\\mac-icon\\app\\Finder.png", true) {
            return Some(i);
        }
    }
    mdf(&format!("runpng\\{}.png", exe_stem(path)), false).or_else(|| match key.strip_prefix("aumid:") {
        Some(_) => path.strip_prefix("shell:AppsFolder\\").and_then(|a| icons::for_aumid(a, px)),
        None => icons::for_path(path, px),
    })
}

// ---------------- плитки и раскладка ----------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Btn {
    Reset,
    Folder,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Hit {
    Light(usize),
    Cell(usize),
    Btn(Btn),
    Scrollbar,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Load {
    Pending,
    Ready,
    Failed,
}

struct Group {
    title: String,
    /// пустая группа: подсказка вместо сетки
    note: Option<&'static str>,
    /// пустая папка icons: большая зона «перетащите сюда»
    drop_zone: bool,
}

struct Tile {
    spec: String,
    group: usize,
    bmp: Option<ID2D1Bitmap1>,
    load: Load,
    appear: Spring,
    hov: Spring,
    press: Spring,
}

impl Tile {
    fn new(spec: String, group: usize) -> Tile {
        Tile {
            spec,
            group,
            bmp: None,
            load: Load::Pending,
            appear: Spring::unit(0.0, 0.32, 0.78),
            hov: Spring::unit(0.0, 0.16, 1.0),
            press: Spring::unit(0.0, 0.14, 0.70),
        }
    }
}

#[derive(Default, Debug, Clone)]
struct Lay {
    /// (y, номер группы)
    heads: Vec<(f32, usize)>,
    notes: Vec<(f32, &'static str)>,
    /// ячейка каждой плитки (координаты панели при прокрутке 0)
    cells: Vec<D2D_RECT_F>,
    drop: Option<D2D_RECT_F>,
    bottom: f32,
}

fn cell_w() -> f32 {
    (GX1 - GX0) / COLS as f32
}

fn layout(groups: &[Group], tiles: &[Tile]) -> Lay {
    let cw = cell_w();
    let mut lay = Lay { cells: vec![rect(0.0, 0.0, 0.0, 0.0); tiles.len()], ..Default::default() };
    let mut y = VIEW_TOP + 8.0;
    for (gi, g) in groups.iter().enumerate() {
        if gi > 0 {
            y += SEC_GAP;
        }
        lay.heads.push((y, gi));
        y += HEAD_H;
        // пустые иконки (не загрузились) из сетки выпадают, остальные сдвигаются
        let idx: Vec<usize> = tiles.iter().enumerate().filter(|(_, t)| t.group == gi && t.load != Load::Failed).map(|(i, _)| i).collect();
        if idx.is_empty() {
            if g.drop_zone {
                lay.drop = Some(rect(GX0 + 4.0, y, GX1 - 4.0, y + DROP_H));
                y += DROP_H + 4.0;
            } else if let Some(n) = g.note {
                lay.notes.push((y, n));
                y += 24.0;
            }
            continue;
        }
        for (k, &ti) in idx.iter().enumerate() {
            let (col, row) = ((k % COLS) as f32, (k / COLS) as f32);
            let x0 = GX0 + col * cw;
            let y0 = y + row * cw;
            lay.cells[ti] = rect(x0, y0, x0 + cw, y0 + cw);
        }
        y += idx.len().div_ceil(COLS) as f32 * cw;
    }
    lay.bottom = y;
    lay
}

fn inside(rc: D2D_RECT_F, x: f32, y: f32) -> bool {
    x >= rc.left && x < rc.right && y >= rc.top && y < rc.bottom
}

fn inflate(rc: D2D_RECT_F, dx: f32, dy: f32) -> D2D_RECT_F {
    rect(rc.left - dx, rc.top - dy, rc.right + dx, rc.bottom + dy)
}

fn light_center(i: usize) -> (f32, f32) {
    (LIGHT_X0 + i as f32 * LIGHT_GAP, LIGHT_Y)
}

fn lights_zone() -> D2D_RECT_F {
    rect(LIGHT_X0 - 12.0, LIGHT_Y - 12.0, LIGHT_X0 + 2.0 * LIGHT_GAP + 12.0, LIGHT_Y + 12.0)
}

fn is_caption(x: f32, y: f32) -> bool {
    x >= 0.0 && x < PW && y >= 0.0 && y < HEADER && !inside(lights_zone(), x, y)
}

fn hero_rect() -> D2D_RECT_F {
    rect(16.0, HERO_TOP, PW - 16.0, HERO_BOTTOM)
}

/// Кнопки справа в карточке превью (одной ширины, одна под другой).
fn btn_rect(b: Btn, bw: f32) -> D2D_RECT_F {
    let cy = (HERO_TOP + HERO_BOTTOM) / 2.0;
    let x1 = PW - 32.0;
    let y0 = match b {
        Btn::Reset => cy - BTN_H - 4.0,
        Btn::Folder => cy + 4.0,
    };
    rect(x1 - bw, y0, x1, y0 + BTN_H)
}

fn max_scroll(lay: &Lay) -> f32 {
    (lay.bottom + 12.0 - VIEW_BOTTOM).max(0.0)
}

/// Плитка под точкой (координаты панели) при прокрутке scroll.
fn tile_at(lay: &Lay, x: f32, y: f32, scroll: f32) -> Option<usize> {
    if !(VIEW_TOP..VIEW_BOTTOM).contains(&y) {
        return None;
    }
    let cy = y + scroll;
    lay.cells.iter().position(|c| c.right > c.left && inside(inflate(*c, -3.0, -3.0), x, cy))
}

/// Соседняя плитка по сетке (стрелки): dx влево/вправо по порядку, dy на строку выше/ниже, ближайшая
/// по столбцу. Пустые (выпавшие) пропускаются. Ничего не выбрано: первая.
fn neighbor(lay: &Lay, tiles: &[Tile], cur: Option<usize>, dx: i32, dy: i32) -> Option<usize> {
    let vis: Vec<usize> = (0..tiles.len()).filter(|&i| tiles[i].load != Load::Failed && lay.cells[i].right > lay.cells[i].left).collect();
    let Some(cur) = cur.filter(|c| vis.contains(c)) else { return vis.first().copied() };
    let pos = vis.iter().position(|&i| i == cur)?;
    if dx != 0 {
        let p = pos as i32 + dx.signum();
        return (p >= 0 && (p as usize) < vis.len()).then(|| vis[p as usize]).filter(|&i| i != cur);
    }
    let c = lay.cells[cur];
    let rows = vis.iter().map(|&i| lay.cells[i].top);
    let row = if dy > 0 { rows.filter(|&t| t > c.top + 1.0).fold(f32::MAX, f32::min) } else { rows.filter(|&t| t < c.top - 1.0).fold(f32::MIN, f32::max) };
    if row == f32::MAX || row == f32::MIN {
        return None;
    }
    vis.iter()
        .copied()
        .filter(|&i| (lay.cells[i].top - row).abs() < 1.0)
        .min_by(|&a, &b| (lay.cells[a].left - c.left).abs().total_cmp(&(lay.cells[b].left - c.left).abs()))
}

/// Где поставить окно w x h (физ. px): над точкой значка (ax, ay) по центру, в рабочей области.
/// Нет точки (i32::MIN): по центру рабочей области.
fn place(ax: i32, ay: i32, w: i32, h: i32, s: f32, work: RECT) -> (i32, i32) {
    let m = (MARGIN * s).round() as i32;
    if ax == i32::MIN || ay == i32::MIN {
        let x = work.left + ((work.right - work.left) - w) / 2;
        let y = work.top + ((work.bottom - work.top) - h) / 2;
        return (x.max(work.left - m), y.max(work.top - m));
    }
    let gap = (10.0 * s).round() as i32;
    let x = ax - w / 2;
    // низ панели над значком; поле MARGIN может уходить за край рабочей области
    let y = ay - gap - (h - m);
    let x = x.clamp(work.left - m, (work.right - w + m).max(work.left - m));
    let y = y.clamp(work.top - m, (work.bottom - h + m).max(work.top - m));
    (x, y)
}

// ---------------- фоновая загрузка иконок ----------------

enum Job {
    Tile { gen: u32, idx: usize, spec: String, px: u32 },
    Hero { gen: u32, seq: u32, spec: Option<String>, key: String, path: String, px: u32 },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Target {
    Tile(usize),
    Hero(u32),
}

struct Done {
    gen: u32,
    target: Target,
    icon: Option<Icon>,
}

fn job_gen(j: &Job) -> u32 {
    match j {
        Job::Tile { gen, .. } | Job::Hero { gen, .. } => *gen,
    }
}

fn run_job(job: Job) -> Done {
    match job {
        Job::Tile { gen, idx, spec, px } => Done { gen, target: Target::Tile(idx), icon: icons::from_spec(&spec, px) },
        Job::Hero { gen, seq, spec, key, path, px } => {
            let icon = spec.and_then(|s| icons::from_spec(&s, px)).or_else(|| default_icon(&key, &path, px));
            Done { gen, target: Target::Hero(seq), icon }
        }
    }
}

/// Поток-загрузчик окна: живёт, пока жив отправитель (закрыли окно: поток доделывает текущую иконку и выходит).
struct Loader {
    tx: mpsc::Sender<Job>,
    out: Arc<Mutex<Vec<Done>>>,
    gen: Arc<AtomicU32>,
}

impl Loader {
    fn start(hwnd: HWND, gen: u32) -> Option<Loader> {
        let (tx, rx) = mpsc::channel::<Job>();
        let out: Arc<Mutex<Vec<Done>>> = Arc::new(Mutex::new(Vec::new()));
        let g = Arc::new(AtomicU32::new(gen));
        let (out2, g2, h) = (out.clone(), g.clone(), hwnd.0 as isize);
        let r = std::thread::Builder::new().name("iconpick".into()).spawn(move || {
            // SAFETY: COM на этом потоке для WIC и оболочки
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED);
            }
            while let Ok(job) = rx.recv() {
                let now = g2.load(Ordering::Acquire);
                // окно закрыто (Loader уничтожен): очередь не доделываем, сразу выходим
                if now == 0 {
                    break;
                }
                // окно уже показывает другую программу: старые задания пропускаем
                if job_gen(&job) != now {
                    continue;
                }
                let d = run_job(job);
                let first = match out2.lock() {
                    Ok(mut v) => {
                        let first = v.is_empty();
                        v.push(d);
                        first
                    }
                    Err(_) => break,
                };
                if first {
                    // SAFETY: окно могло закрыться: PostMessage в чужой/мёртвый HWND просто не дойдёт
                    unsafe {
                        let _ = PostMessageW(Some(HWND(h as *mut _)), WM_IP_LOADED, WPARAM(0), LPARAM(0));
                    }
                }
            }
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        });
        match r {
            Ok(_) => Some(Loader { tx, out, gen: g }),
            Err(e) => {
                crate::log(&format!("иконки: поток загрузки не запустился: {e}"));
                None
            }
        }
    }

    fn take(&self) -> Vec<Done> {
        self.out.lock().map(|mut v| std::mem::take(&mut *v)).unwrap_or_default()
    }
}

impl Drop for Loader {
    fn drop(&mut self) {
        // ревью: без этого поток после закрытия окна догружал всю очередь (у shell32 сотни иконок)
        self.gen.store(0, Ordering::Release);
    }
}

// ---------------- графика ----------------

struct Fonts {
    title: IDWriteTextFormat,
    head: IDWriteTextFormat,
    text: IDWriteTextFormat,
    small: IDWriteTextFormat,
    small_c: IDWriteTextFormat,
    small_b: IDWriteTextFormat,
    small_r: IDWriteTextFormat,
    btn: IDWriteTextFormat,
    glyph: IDWriteTextFormat,
    glyph_s: IDWriteTextFormat,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Bg {
    Screen,
    Wallpaper,
}

struct Res {
    g: Gfx,
    glass: Option<DockGlass>,
    backdrop: Option<Backdrop>,
    brush: ID2D1SolidColorBrush,
    rim: ID2D1LinearGradientBrush,
    lights: [ID2D1LinearGradientBrush; 3],
    round: ID2D1StrokeStyle,
    dash: ID2D1StrokeStyle,
    fade: ID2D1Brush,
    panel: ID2D1PathGeometry1,
    f: Fonts,
    /// ширина кнопок (одинаковая)
    bw: f32,
}

fn icon_family() -> PCWSTR {
    let path = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into()) + "\\Fonts\\SegoeIcons.ttf";
    if std::path::Path::new(&path).exists() {
        w!("Segoe Fluent Icons")
    } else {
        w!("Segoe MDL2 Assets")
    }
}

fn text_format(dw: &IDWriteFactory, family: PCWSTR, weight: DWRITE_FONT_WEIGHT, size: f32, align: DWRITE_TEXT_ALIGNMENT) -> Result<IDWriteTextFormat> {
    unsafe {
        let f = dw.CreateTextFormat(family, None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!("ru-ru"))?;
        f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
        f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        f.SetTextAlignment(align)?;
        let sign = dw.CreateEllipsisTrimmingSign(&f)?;
        let trim = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, delimiter: 0, delimiterCount: 0 };
        f.SetTrimming(&trim, &sign)?;
        Ok(f)
    }
}

fn measure(dw: &IDWriteFactory, f: &IDWriteTextFormat, s: &str) -> f32 {
    let t: Vec<u16> = s.encode_utf16().collect();
    unsafe {
        let Ok(l) = dw.CreateTextLayout(&t, f, 4000.0, 100.0) else { return s.chars().count() as f32 * 7.5 };
        let mut m = DWRITE_TEXT_METRICS::default();
        if l.GetMetrics(&mut m).is_ok() {
            m.widthIncludingTrailingWhitespace.ceil()
        } else {
            s.chars().count() as f32 * 7.5
        }
    }
}

/// Контур панели как в шейдере стекла: суперэллипс степени 4.
fn squircle(factory: &ID2D1Factory1, rc: D2D_RECT_F, r: f32) -> Result<ID2D1PathGeometry1> {
    unsafe {
        let geo = factory.CreatePathGeometry()?;
        let sink = geo.Open()?;
        let corners = [
            (rc.right - r, rc.top + r, -std::f32::consts::FRAC_PI_2),
            (rc.right - r, rc.bottom - r, 0.0),
            (rc.left + r, rc.bottom - r, std::f32::consts::FRAC_PI_2),
            (rc.left + r, rc.top + r, std::f32::consts::PI),
        ];
        let n = 14;
        let mut pts = Vec::with_capacity(4 * (n + 1));
        for (cx, cy, a0) in corners {
            for i in 0..=n {
                let a = a0 + std::f32::consts::FRAC_PI_2 * i as f32 / n as f32;
                let (sn, cs) = a.sin_cos();
                pts.push(Vector2 { x: cx + r * cs.signum() * cs.abs().sqrt(), y: cy + r * sn.signum() * sn.abs().sqrt() });
            }
        }
        sink.BeginFigure(pts[0], D2D1_FIGURE_BEGIN_FILLED);
        sink.AddLines(&pts[1..]);
        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
        sink.Close()?;
        Ok(geo)
    }
}

fn gradient(d: &ID2D1DeviceContext, stops: &[D2D1_GRADIENT_STOP], y0: f32, y1: f32) -> Result<ID2D1LinearGradientBrush> {
    unsafe {
        let coll = d.CreateGradientStopCollection(
            stops,
            D2D1_COLOR_SPACE_SRGB,
            D2D1_COLOR_SPACE_SRGB,
            D2D1_BUFFER_PRECISION_8BPC_UNORM,
            D2D1_EXTEND_MODE_CLAMP,
            D2D1_COLOR_INTERPOLATION_MODE_STRAIGHT,
        )?;
        let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: Vector2 { x: 0.0, y: y0 }, endPoint: Vector2 { x: 0.0, y: y1 } };
        d.CreateLinearGradientBrush(&props, None, &coll)
    }
}

fn stop(position: f32, c: D2D1_COLOR_F) -> D2D1_GRADIENT_STOP {
    D2D1_GRADIENT_STOP { position, color: c }
}

fn win_size(s: f32) -> (i32, i32) {
    (((PW + 2.0 * MARGIN) * s).round() as i32, ((PH + 2.0 * MARGIN) * s).round() as i32)
}

fn window_rect(hwnd: HWND) -> RECT {
    let mut wr = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut wr);
    }
    wr
}

/// Светофор macOS: заливка, ободок, значок.
const LIGHT_COLORS: [((f32, f32, f32), (f32, f32, f32), (f32, f32, f32)); 3] = [
    ((1.0, 0.373, 0.341), (0.886, 0.275, 0.247), (0.302, 0.0, 0.0)),
    ((0.996, 0.737, 0.180), (0.882, 0.631, 0.086), (0.600, 0.341, 0.0)),
    ((0.157, 0.784, 0.251), (0.102, 0.671, 0.161), (0.0, 0.396, 0.0)),
];

fn white(a: f32) -> D2D1_COLOR_F {
    color(1.0, 1.0, 1.0, a)
}

fn rgb(c: (f32, f32, f32), a: f32) -> D2D1_COLOR_F {
    color(c.0, c.1, c.2, a)
}

fn mix(a: D2D1_COLOR_F, b: D2D1_COLOR_F, t: f32) -> D2D1_COLOR_F {
    let t = t.clamp(0.0, 1.0);
    color(lerp(a.r, b.r, t), lerp(a.g, b.g, t), lerp(a.b, b.b, t), lerp(a.a, b.a, t))
}

fn lighten(c: (f32, f32, f32), k: f32) -> (f32, f32, f32) {
    (lerp(c.0, 1.0, k), lerp(c.1, 1.0, k), lerp(c.2, 1.0, k))
}

fn xform(sk: f32, ox: f32, oy: f32) -> Matrix3x2 {
    Matrix3x2 { m11: sk, m12: 0.0, m21: 0.0, m22: sk, m31: ox, m32: oy }
}

fn retune(sp: &Spring, response: f32, damping: f32, target: f32) -> Spring {
    let mut n = Spring::unit(sp.value, response, damping);
    n.velocity = sp.velocity;
    n.target = target;
    n
}

impl Res {
    fn new(hwnd: HWND, s: f32, mon: RECT, bg: Bg) -> Result<Res> {
        let (w, h) = win_size(s);
        let g = Gfx::new(hwnd, w as u32, h as u32)?;
        let glass = match DockGlass::new(&g) {
            Ok(gl) => Some(gl),
            Err(e) => {
                crate::log(&format!("иконки: стекло недоступно, рисую простую панель: {e}"));
                None
            }
        };
        if let Some(gl) = &glass {
            let wr = window_rect(hwnd);
            let ok = bg == Bg::Screen && gl.backdrop_from_screen(&g, wr.left, wr.top);
            if !ok {
                gl.backdrop_from_wallpaper(&g, mon, wr);
            }
        }
        let d = &g.d2d;
        let brush = unsafe { d.CreateSolidColorBrush(&color(1.0, 1.0, 1.0, 1.0), None)? };
        let rim = gradient(d, &[stop(0.0, white(0.24)), stop(0.5, white(0.07)), stop(1.0, white(0.04))], 0.0, 1.0)?;
        let light = |i: usize| -> Result<ID2D1LinearGradientBrush> {
            let (c, _, _) = LIGHT_COLORS[i];
            let top = rgb(lighten(c, 0.10), 1.0);
            let bot = color(c.0 * 0.93, c.1 * 0.93, c.2 * 0.93, 1.0);
            gradient(d, &[stop(0.0, top), stop(0.55, rgb(c, 1.0)), stop(1.0, bot)], 0.0, 1.0)
        };
        let lights = [light(0)?, light(1)?, light(2)?];
        let stroke = |dash: D2D1_DASH_STYLE| -> Result<ID2D1StrokeStyle> {
            unsafe {
                let p = D2D1_STROKE_STYLE_PROPERTIES1 {
                    startCap: D2D1_CAP_STYLE_ROUND,
                    endCap: D2D1_CAP_STYLE_ROUND,
                    dashCap: D2D1_CAP_STYLE_ROUND,
                    lineJoin: D2D1_LINE_JOIN_ROUND,
                    miterLimit: 1.0,
                    dashStyle: dash,
                    dashOffset: 0.0,
                    transformType: D2D1_STROKE_TRANSFORM_TYPE_NORMAL,
                };
                g.d2d_factory.CreateStrokeStyle(&p, None)?.cast()
            }
        };
        let round = stroke(D2D1_DASH_STYLE_SOLID)?;
        let dash = stroke(D2D1_DASH_STYLE_DASH)?;
        let span = VIEW_BOTTOM - VIEW_TOP;
        let fade: ID2D1Brush = gradient(
            d,
            &[
                stop(0.0, color(0.0, 0.0, 0.0, 0.0)),
                stop(8.0 / span, color(0.0, 0.0, 0.0, 1.0)),
                stop((span - 12.0) / span, color(0.0, 0.0, 0.0, 1.0)),
                stop(1.0, color(0.0, 0.0, 0.0, 0.0)),
            ],
            VIEW_TOP,
            VIEW_BOTTOM,
        )?
        .cast()?;
        let panel = squircle(&g.d2d_factory, rect(0.0, 0.0, PW, PH), RADIUS)?;
        let dw = &g.dwrite;
        let text = w!("Segoe UI Variable Text");
        let ic = icon_family();
        let lead = DWRITE_TEXT_ALIGNMENT_LEADING;
        let center = DWRITE_TEXT_ALIGNMENT_CENTER;
        let f = Fonts {
            title: text_format(dw, w!("Segoe UI Variable Display"), DWRITE_FONT_WEIGHT_SEMI_BOLD, 20.0, lead)?,
            head: text_format(dw, text, DWRITE_FONT_WEIGHT_SEMI_BOLD, 13.0, center)?,
            text: text_format(dw, text, DWRITE_FONT_WEIGHT_NORMAL, 13.0, center)?,
            small: text_format(dw, text, DWRITE_FONT_WEIGHT_NORMAL, 11.0, lead)?,
            small_c: text_format(dw, text, DWRITE_FONT_WEIGHT_NORMAL, 11.0, center)?,
            small_b: text_format(dw, text, DWRITE_FONT_WEIGHT_SEMI_BOLD, 11.0, lead)?,
            small_r: text_format(dw, text, DWRITE_FONT_WEIGHT_NORMAL, 11.0, DWRITE_TEXT_ALIGNMENT_TRAILING)?,
            btn: text_format(dw, text, DWRITE_FONT_WEIGHT_MEDIUM, 13.0, center)?,
            glyph: text_format(dw, ic, DWRITE_FONT_WEIGHT_NORMAL, 24.0, center)?,
            glyph_s: text_format(dw, ic, DWRITE_FONT_WEIGHT_NORMAL, 12.0, center)?,
        };
        let bw = measure(dw, &f.btn, T_RESET).max(measure(dw, &f.btn, T_FOLDER)) + 32.0;
        Ok(Res { g, glass, backdrop: None, brush, rim, lights, round, dash, fade, panel, f, bw })
    }

    fn color(&self, c: D2D1_COLOR_F) -> &ID2D1SolidColorBrush {
        unsafe { self.brush.SetColor(&c) };
        &self.brush
    }

    fn fill_rr(&self, rc: D2D_RECT_F, r: f32, c: D2D1_COLOR_F) {
        let rr = D2D1_ROUNDED_RECT { rect: rc, radiusX: r, radiusY: r };
        unsafe { self.g.d2d.FillRoundedRectangle(&rr, self.color(c)) };
    }

    fn stroke_rr(&self, rc: D2D_RECT_F, r: f32, c: D2D1_COLOR_F, w: f32, style: Option<&ID2D1StrokeStyle>) {
        let rr = D2D1_ROUNDED_RECT { rect: rc, radiusX: r, radiusY: r };
        unsafe { self.g.d2d.DrawRoundedRectangle(&rr, self.color(c), w, style) };
    }

    fn rim_rr(&self, rc: D2D_RECT_F, r: f32, alpha: f32, lw: f32) {
        if alpha <= 0.003 {
            return;
        }
        let rc = rect(rc.left + lw / 2.0, rc.top + lw / 2.0, rc.right - lw / 2.0, rc.bottom - lw / 2.0);
        let rr = D2D1_ROUNDED_RECT { rect: rc, radiusX: (r - lw / 2.0).max(0.0), radiusY: (r - lw / 2.0).max(0.0) };
        unsafe {
            self.rim.SetStartPoint(Vector2 { x: 0.0, y: rc.top });
            self.rim.SetEndPoint(Vector2 { x: 0.0, y: rc.bottom });
            self.rim.SetOpacity(alpha.min(1.0));
            self.g.d2d.DrawRoundedRectangle(&rr, &self.rim, lw, None);
        }
    }

    fn sheen_rr(&self, rc: D2D_RECT_F, r: f32, alpha: f32) {
        if alpha <= 0.003 {
            return;
        }
        let rr = D2D1_ROUNDED_RECT { rect: rc, radiusX: r, radiusY: r };
        unsafe {
            self.rim.SetStartPoint(Vector2 { x: 0.0, y: rc.top });
            self.rim.SetEndPoint(Vector2 { x: 0.0, y: rc.bottom });
            self.rim.SetOpacity(alpha.min(1.0));
            self.g.d2d.FillRoundedRectangle(&rr, &self.rim);
        }
    }

    fn circle(&self, cx: f32, cy: f32, r: f32, c: D2D1_COLOR_F) {
        let e = D2D1_ELLIPSE { point: Vector2 { x: cx, y: cy }, radiusX: r, radiusY: r };
        unsafe { self.g.d2d.FillEllipse(&e, self.color(c)) };
    }

    fn rline(&self, x0: f32, y0: f32, x1: f32, y1: f32, c: D2D1_COLOR_F, w: f32) {
        unsafe { self.g.d2d.DrawLine(Vector2 { x: x0, y: y0 }, Vector2 { x: x1, y: y1 }, self.color(c), w, &self.round) };
    }

    fn fill_poly(&self, pts: &[(f32, f32)], c: D2D1_COLOR_F) {
        if pts.len() < 3 {
            return;
        }
        unsafe {
            let Ok(geo) = self.g.d2d_factory.CreatePathGeometry() else { return };
            let Ok(sink) = geo.Open() else { return };
            let v: Vec<Vector2> = pts.iter().map(|&(x, y)| Vector2 { x, y }).collect();
            sink.BeginFigure(v[0], D2D1_FIGURE_BEGIN_FILLED);
            sink.AddLines(&v[1..]);
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            if sink.Close().is_ok() {
                self.g.d2d.FillGeometry(&geo, self.color(c), None);
            }
        }
    }

    fn text(&self, s: &str, f: &IDWriteTextFormat, rc: D2D_RECT_F, c: D2D1_COLOR_F) {
        let t: Vec<u16> = s.encode_utf16().collect();
        unsafe { self.g.d2d.DrawText(&t, f, &rc, self.color(c), D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL) };
    }

    fn glyph(&self, g: u16, f: &IDWriteTextFormat, rc: D2D_RECT_F, c: D2D1_COLOR_F) {
        unsafe { self.g.d2d.DrawText(&[g], f, &rc, self.color(c), D2D1_DRAW_TEXT_OPTIONS_NONE, DWRITE_MEASURING_MODE_NATURAL) };
    }

    fn bitmap(&self, ic: &Icon) -> Option<ID2D1Bitmap1> {
        if ic.w == 0 || ic.h == 0 || ic.pixels.len() < (ic.w * ic.h * 4) as usize {
            return None;
        }
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            colorContext: ManuallyDrop::new(None),
        };
        unsafe { self.g.d2d.CreateBitmap(D2D_SIZE_U { width: ic.w, height: ic.h }, Some(ic.pixels.as_ptr() as *const _), ic.w * 4, &props).ok() }
    }

    fn draw_bmp(&self, bmp: &ID2D1Bitmap1, rc: D2D_RECT_F, op: f32) {
        unsafe { self.g.d2d.DrawBitmap(bmp, Some(&rc), op.clamp(0.0, 1.0), D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC, None, None) };
    }
}

// ---------------- состояние окна ----------------

/// Действия после заимствования состояния (они синхронно шлют сообщения окнам).
#[derive(Default)]
struct Post {
    capture: Option<bool>,
    minimize: bool,
    center: bool,
    open_folder: bool,
    start_backdrop: bool,
    destroy: bool,
    show: bool,
    move_to: Option<(i32, i32)>,
    /// док: сбросить и перерисовать значок этой программы
    notify_dock: Option<String>,
}

struct St {
    hwnd: HWND,
    s: f32,
    hmon: HMONITOR,
    mon: RECT,
    win_w: i32,
    win_h: i32,
    res: Option<Res>,
    backdrop_pending: bool,
    bg_wallpaper: bool,
    // программа
    key: String,
    path: String,
    name: String,
    current: Option<String>,
    groups: Vec<Group>,
    tiles: Vec<Tile>,
    lay: Lay,
    selected: Option<usize>,
    hero: Option<ID2D1Bitmap1>,
    /// превью ждёт новую иконку (сброс на обычную): пружина «щелчка» запустится, когда придёт
    hero_wait: bool,
    hero_seq: u32,
    loader: Option<Loader>,
    gen: u32,
    toast_text: String,
    toast_ok: bool,
    /// док был занят и не перерисовал значок: повторим в кадре
    dock_retry: bool,
    // пружины
    op: Spring,
    sc: Spring,
    rise: Spring,
    lights: Spring,
    hero_pop: Spring,
    sel_x: Spring,
    sel_y: Spring,
    sel_a: Spring,
    scroll: Spring,
    sbar: Spring,
    toast: Spring,
    content_a: Spring,
    btn_hov: [Spring; 2],
    btn_press: [Spring; 2],
    btn_en: [Spring; 2],
    acc: [Spring; 3],
    // ввод
    mouse: Option<(f32, f32)>,
    hover: Option<Hit>,
    pressed: Option<Hit>,
    sb_drag: Option<(f32, f32)>,
    tracking: bool,
    active: bool,
    minimized: bool,
    in_move: bool,
    closing: bool,
    need_frame: bool,
    backdrop_fresh: bool,
    last_pos: (i32, i32),
    last_frame: Instant,
}

fn btn_idx(b: Btn) -> usize {
    match b {
        Btn::Reset => 0,
        Btn::Folder => 1,
    }
}

impl St {
    /// capture: потом запустить захват WGC (в тестах false: фон только из первого кадра).
    #[allow(clippy::too_many_arguments)]
    fn new(hwnd: HWND, s: f32, hmon: HMONITOR, mon: RECT, req: &Req, bg: Bg, capture: bool, threaded: bool) -> Result<St> {
        let visible_mode = crate::setting("dock_visible").as_deref() == Some("1");
        let bg = if visible_mode { Bg::Wallpaper } else { bg };
        let res = Res::new(hwnd, s, mon, bg)?;
        let (win_w, win_h) = win_size(s);
        let wr = window_rect(hwnd);
        let a = accent_from(crate::setting("ui_accent").as_deref());
        let loader = if threaded { Loader::start(hwnd, 1) } else { None };
        let mut st = St {
            hwnd,
            s,
            hmon,
            mon,
            win_w,
            win_h,
            res: Some(res),
            backdrop_pending: capture && !visible_mode,
            bg_wallpaper: visible_mode || !capture,
            key: String::new(),
            path: String::new(),
            name: String::new(),
            current: None,
            groups: Vec::new(),
            tiles: Vec::new(),
            lay: Lay::default(),
            selected: None,
            hero: None,
            hero_wait: false,
            hero_seq: 0,
            loader,
            gen: 1,
            toast_text: String::new(),
            toast_ok: true,
            dock_retry: false,
            // первый кадр уже видимый, панель чуть ниже: всплывает от значка в доке
            op: Spring::unit(0.80, 0.28, 0.92),
            sc: Spring::unit(0.965, 0.30, 0.84),
            rise: Spring::apple(14.0, 0.32, 0.86),
            lights: Spring::unit(0.0, 0.16, 1.0),
            hero_pop: Spring::unit(1.0, 0.34, 0.52),
            sel_x: Spring::apple(0.0, 0.30, 0.78),
            sel_y: Spring::apple(0.0, 0.30, 0.78),
            sel_a: Spring::unit(0.0, 0.20, 1.0),
            scroll: Spring::apple(0.0, 0.30, 1.0),
            sbar: Spring::unit(0.0, 0.20, 1.0),
            toast: Spring::unit(0.0, 0.26, 0.90),
            content_a: Spring::unit(1.0, 0.24, 0.92),
            btn_hov: [Spring::unit(0.0, 0.18, 1.0); 2],
            btn_press: [Spring::unit(0.0, 0.14, 0.72); 2],
            btn_en: [Spring::unit(1.0, 0.25, 1.0); 2],
            acc: [Spring::unit(a.0, 0.35, 1.0), Spring::unit(a.1, 0.35, 1.0), Spring::unit(a.2, 0.35, 1.0)],
            mouse: None,
            hover: None,
            pressed: None,
            sb_drag: None,
            tracking: false,
            active: true,
            minimized: false,
            in_move: false,
            closing: false,
            need_frame: true,
            backdrop_fresh: true,
            last_pos: (wr.left, wr.top),
            last_frame: Instant::now(),
        };
        st.retarget(req);
        st.op.set(1.0);
        st.sc.set(1.0);
        st.rise.set(0.0);
        Ok(st)
    }

    fn tile_px(&self) -> u32 {
        // с запасом под увеличение при наведении
        (CELL_ICON * 1.1 * self.s).ceil().clamp(16.0, 256.0) as u32
    }

    fn hero_px(&self) -> u32 {
        (HERO_ICON * 1.06 * self.s).ceil().clamp(16.0, 256.0) as u32
    }

    fn accent(&self) -> (f32, f32, f32) {
        (self.acc[0].value.clamp(0.0, 1.0), self.acc[1].value.clamp(0.0, 1.0), self.acc[2].value.clamp(0.0, 1.0))
    }

    fn folder_group(&self) -> usize {
        self.groups.len().saturating_sub(1)
    }

    /// Показать другую программу (или первую при открытии): группы, плитки, задания загрузчику.
    fn retarget(&mut self, req: &Req) {
        self.key = req.key.trim().to_lowercase();
        self.path = req.path.trim().to_string();
        self.name = if req.name.trim().is_empty() { exe_stem(&req.path) } else { req.name.trim().to_string() };
        self.gen = self.gen.wrapping_add(1).max(1);
        if let Some(l) = &self.loader {
            l.gen.store(self.gen, Ordering::Release);
            let _ = l.take();
        }
        self.current = icons::override_for(&self.key).or_else(|| icons::override_for(&self.path));
        self.groups.clear();
        self.tiles.clear();
        let files = icons::resource_files(&[&self.path, &self.key]);
        for f in files {
            let n = icons::resource_count(&f).min(MAX_RES);
            if n == 0 {
                continue;
            }
            let gi = self.groups.len();
            self.groups.push(Group { title: format!("Из {}", file_name(&f)), note: None, drop_zone: false });
            for i in 0..n {
                self.tiles.push(Tile::new(icons::res_spec(&f, i as i32), gi));
            }
        }
        if self.groups.is_empty() {
            self.groups.push(Group { title: "Из программы".into(), note: Some("У этой программы нет своих иконок в ресурсах"), drop_zone: false });
        }
        let fg = self.groups.len();
        self.groups.push(Group { title: "Папка icons".into(), note: None, drop_zone: true });
        for p in icons::folder_icons() {
            self.tiles.push(Tile::new(p, fg));
        }
        // текущая своя картинка не из этих мест: тоже показываем (в папке icons, чтобы было что выбрать)
        if let Some(c) = self.current.clone() {
            if !self.tiles.iter().any(|t| t.spec.eq_ignore_ascii_case(&c)) {
                self.tiles.push(Tile::new(c, fg));
            }
        }
        self.lay = layout(&self.groups, &self.tiles);
        self.hero = None;
        self.hero_wait = true;
        self.selected = None;
        self.sel_a.snap(0.0);
        self.sync_selection(true);
        self.btn_en[0].snap(if self.current.is_some() { 1.0 } else { 0.0 });
        self.scroll.snap(0.0);
        self.hover = None;
        self.pressed = None;
        self.sb_drag = None;
        // если выбранная плитка далеко внизу: сразу к ней
        if let Some(i) = self.selected {
            self.scroll_into_view(i, true);
        }
        // превью текущей иконки сразу (одна иконка): окно появляется уже с ним
        self.hero_seq = self.hero_seq.wrapping_add(1);
        let d = run_job(Job::Hero { gen: self.gen, seq: self.hero_seq, spec: self.current.clone(), key: self.key.clone(), path: self.path.clone(), px: self.hero_px() });
        self.accept(d);
        if self.loader.is_some() {
            // по порядку сверху вниз: первыми видимые
            let (gen, px) = (self.gen, self.tile_px());
            let jobs: Vec<Job> = self.tiles.iter().enumerate().map(|(i, t)| Job::Tile { gen, idx: i, spec: t.spec.clone(), px }).collect();
            for j in jobs {
                self.send(j);
            }
        }
        self.need_frame = true;
    }

    fn send(&mut self, job: Job) {
        let ok = self.loader.as_ref().map(|l| l.tx.send(job).is_ok()).unwrap_or(false);
        if !ok && self.loader.is_some() {
            crate::log("иконки: поток загрузки умер");
            self.loader = None;
        }
    }

    fn request_hero(&mut self) {
        self.hero_seq = self.hero_seq.wrapping_add(1);
        let job = Job::Hero { gen: self.gen, seq: self.hero_seq, spec: self.current.clone(), key: self.key.clone(), path: self.path.clone(), px: self.hero_px() };
        if self.loader.is_some() {
            self.send(job);
        } else {
            // без потока (тесты): сразу
            let d = run_job(job);
            self.accept(d);
        }
    }

    /// Загрузить всё сразу на этом потоке (тесты, превью).
    #[cfg(test)]
    fn load_sync(&mut self) {
        let (gen, px) = (self.gen, self.tile_px());
        for i in 0..self.tiles.len() {
            if self.tiles[i].load == Load::Pending {
                let d = run_job(Job::Tile { gen, idx: i, spec: self.tiles[i].spec.clone(), px });
                self.accept(d);
            }
        }
    }

    fn drain_loaded(&mut self) {
        if self.res.is_none() {
            LOST_LOADED.with(|l| l.set(true));
            return;
        }
        let done = self.loader.as_ref().map(|l| l.take()).unwrap_or_default();
        for d in done {
            self.accept(d);
        }
    }

    fn accept(&mut self, d: Done) {
        if d.gen != self.gen {
            return;
        }
        let bmp = match (&self.res, &d.icon) {
            (Some(r), Some(ic)) => r.bitmap(ic),
            _ => None,
        };
        match d.target {
            Target::Tile(i) => {
                let Some(t) = self.tiles.get_mut(i) else { return };
                let failed = bmp.is_none();
                t.load = if failed { Load::Failed } else { Load::Ready };
                t.bmp = bmp;
                t.appear.set(1.0);
                if failed {
                    self.lay = layout(&self.groups, &self.tiles);
                    self.sync_selection(true);
                    if self.hover == Some(Hit::Cell(i)) {
                        self.hover = None;
                    }
                }
            }
            Target::Hero(seq) => {
                if seq != self.hero_seq {
                    return;
                }
                if bmp.is_some() || self.hero_wait {
                    self.hero = bmp;
                }
                if self.hero_wait {
                    self.hero_wait = false;
                    self.hero_pop.value = 0.86;
                    self.hero_pop.velocity = 0.0;
                    self.hero_pop.set(1.0);
                }
            }
        }
        self.need_frame = true;
    }

    fn sync_selection(&mut self, snap: bool) {
        self.selected = self.current.as_ref().and_then(|c| self.tiles.iter().position(|t| t.spec.eq_ignore_ascii_case(c)));
        // ревью: выбранная плитка выпала из сетки (файл своей иконки пропал): у неё пустая ячейка (0,0),
        // рамку выделения не рисуем, иначе она висела бы в левом верхнем углу поверх светофора
        let cell = self.selected.and_then(|i| self.lay.cells.get(i).copied()).filter(|r| r.right > r.left);
        match cell {
            Some(r) => {
                if snap || self.sel_a.value < 0.05 {
                    self.sel_x.snap(r.left);
                    self.sel_y.snap(r.top);
                } else {
                    self.sel_x.set(r.left);
                    self.sel_y.set(r.top);
                }
                self.sel_a.set(1.0);
                if snap {
                    self.sel_a.snap(1.0);
                }
            }
            None => self.sel_a.set(0.0),
        }
    }

    fn max_scroll(&self) -> f32 {
        max_scroll(&self.lay)
    }

    fn scroll_to(&mut self, t: f32, snap: bool) {
        let t = t.clamp(0.0, self.max_scroll());
        if snap {
            self.scroll.snap(t);
        } else {
            self.scroll.set(t);
        }
        if self.max_scroll() > 0.0 {
            self.sbar.set(1.0);
            unsafe {
                SetTimer(Some(self.hwnd), T_SBAR, 1100, None);
            }
        }
        self.need_frame = true;
    }

    fn scroll_into_view(&mut self, i: usize, snap: bool) {
        let Some(c) = self.lay.cells.get(i).copied() else { return };
        let s = self.scroll.target;
        let t = if c.top - 8.0 < VIEW_TOP + s {
            c.top - 8.0 - VIEW_TOP
        } else if c.bottom + 8.0 > VIEW_BOTTOM + s {
            c.bottom + 8.0 - VIEW_BOTTOM
        } else {
            return;
        };
        self.scroll_to(t, snap);
    }

    /// Полоса прокрутки: (дорожка, верх бегунка, высота бегунка).
    fn sb_geom(&self) -> Option<(D2D_RECT_F, f32, f32)> {
        let ms = self.max_scroll();
        if ms <= 0.5 {
            return None;
        }
        let (y0, y1) = (VIEW_TOP + 6.0, VIEW_BOTTOM - 6.0);
        let th = y1 - y0;
        let view = VIEW_BOTTOM - VIEW_TOP;
        let h = (th * view / (view + ms)).clamp(28.0, th);
        let t = (self.scroll.value / ms).clamp(0.0, 1.0);
        Some((rect(SB_X0, y0, SB_X1, y1), y0 + t * (th - h), h))
    }

    fn show_toast(&mut self, text: String, ok: bool) {
        self.toast_text = text;
        self.toast_ok = ok;
        self.toast.set(1.0);
        unsafe {
            SetTimer(Some(self.hwnd), T_TOAST, if ok { 2200 } else { 3200 }, None);
        }
        self.need_frame = true;
    }

    /// Применить вариант (None: обычная иконка). Сразу пишет icons.txt и просит док перерисовать значок.
    fn choose(&mut self, spec: Option<String>, post: &mut Post) {
        let same = match (&self.current, &spec) {
            (None, None) => true,
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            _ => false,
        };
        if same {
            // уже стоит: лёгкий кивок превью
            self.hero_pop.velocity -= 1.2;
            self.need_frame = true;
            return;
        }
        let keys: Vec<&str> = [self.key.as_str(), self.path.as_str()].into_iter().filter(|k| !k.is_empty()).collect();
        if !icons::set_override(&keys, spec.as_deref()) {
            self.show_toast("Не удалось сохранить icons.txt".into(), false);
            return;
        }
        crate::log(&format!("иконки: {} -> {}", self.key, spec.as_deref().unwrap_or("обычная")));
        self.current = spec;
        self.sync_selection(false);
        self.btn_en[0].set(if self.current.is_some() { 1.0 } else { 0.0 });
        // превью сразу из плитки (чёткое придёт из загрузчика); обычную ждём
        let quick = self.selected.and_then(|i| self.tiles[i].bmp.clone());
        match quick {
            Some(b) => {
                self.hero = Some(b);
                self.hero_wait = false;
                self.hero_pop.value = 0.86;
                self.hero_pop.velocity = 0.0;
                self.hero_pop.set(1.0);
            }
            None => self.hero_wait = true,
        }
        self.request_hero();
        post.notify_dock = Some(self.key.clone());
        self.need_frame = true;
    }

    /// Плитка картинки из папки icons (новая добавляется в конец сетки).
    fn add_folder_tile(&mut self, path: &str) -> usize {
        if let Some(i) = self.tiles.iter().position(|t| t.spec.eq_ignore_ascii_case(path)) {
            return i;
        }
        let fg = self.folder_group();
        self.tiles.push(Tile::new(path.to_string(), fg));
        let i = self.tiles.len() - 1;
        self.lay = layout(&self.groups, &self.tiles);
        let job = Job::Tile { gen: self.gen, idx: i, spec: path.to_string(), px: self.tile_px() };
        if self.loader.is_some() {
            self.send(job);
        } else {
            let d = run_job(job);
            self.accept(d);
        }
        i
    }

    /// Брошенные файлы: в папку icons, первый удачный сразу применяется.
    fn import(&mut self, files: &[String], post: &mut Post) {
        let mut first: Option<usize> = None;
        let mut added = 0usize;
        let mut err: Option<String> = None;
        for f in files {
            match icons::import_file(f) {
                Ok(dst) => {
                    let i = self.add_folder_tile(&dst);
                    first.get_or_insert(i);
                    added += 1;
                }
                Err(e) => {
                    crate::log(&format!("иконки: {f} не добавлен: {e}"));
                    err = Some(e);
                }
            }
        }
        match first {
            Some(i) => {
                let spec = self.tiles[i].spec.clone();
                self.choose(Some(spec.clone()), post);
                self.scroll_into_view(i, false);
                let t = if added == 1 { format!("Добавлено: {}", file_name(&spec)) } else { format!("Добавлено: {}", plural(added, "файл", "файла", "файлов")) };
                self.show_toast(t, true);
            }
            None => {
                if let Some(e) = err {
                    self.show_toast(e, false);
                }
            }
        }
    }

    fn springs_mut(&mut self) -> impl Iterator<Item = &mut Spring> {
        [
            &mut self.op,
            &mut self.sc,
            &mut self.rise,
            &mut self.lights,
            &mut self.hero_pop,
            &mut self.sel_x,
            &mut self.sel_y,
            &mut self.sel_a,
            &mut self.scroll,
            &mut self.sbar,
            &mut self.toast,
            &mut self.content_a,
        ]
        .into_iter()
        .chain(self.btn_hov.iter_mut())
        .chain(self.btn_press.iter_mut())
        .chain(self.btn_en.iter_mut())
        .chain(self.acc.iter_mut())
        .chain(self.tiles.iter_mut().flat_map(|t| [&mut t.appear, &mut t.hov, &mut t.press]))
    }

    fn settled(&self) -> bool {
        [&self.op, &self.sc, &self.rise, &self.lights, &self.hero_pop, &self.sel_x, &self.sel_y, &self.sel_a, &self.scroll, &self.sbar, &self.toast, &self.content_a]
            .into_iter()
            .chain(self.btn_hov.iter())
            .chain(self.btn_press.iter())
            .chain(self.btn_en.iter())
            .chain(self.acc.iter())
            .all(|s| s.settled())
            && self.tiles.iter().all(|t| t.appear.settled() && t.hov.settled() && t.press.settled())
    }

    fn wants_frames(&self) -> bool {
        if self.minimized && !self.closing {
            return false;
        }
        self.need_frame || self.backdrop_fresh || self.closing || self.dock_retry || !self.settled()
    }

    fn to_logical(&self, x: i32, y: i32) -> (f32, f32) {
        let sk = self.s * self.sc.value.max(0.5);
        let rise = self.rise.value;
        ((x as f32 - self.win_w as f32 / 2.0) / sk + PW / 2.0, (y as f32 - self.win_h as f32 / 2.0) / sk + PH / 2.0 - rise)
    }

    fn hit(&self, x: f32, y: f32) -> Option<Hit> {
        for i in 0..3 {
            let (cx, cy) = light_center(i);
            if (x - cx).powi(2) + (y - cy).powi(2) <= (LIGHT_R + 3.0).powi(2) {
                return Some(Hit::Light(i));
            }
        }
        let bw = self.res.as_ref().map(|r| r.bw).unwrap_or(170.0);
        for b in [Btn::Reset, Btn::Folder] {
            if inside(btn_rect(b, bw), x, y) {
                return Some(Hit::Btn(b));
            }
        }
        if self.max_scroll() > 0.0 && x >= SB_X0 - 4.0 && (VIEW_TOP..VIEW_BOTTOM).contains(&y) {
            return Some(Hit::Scrollbar);
        }
        tile_at(&self.lay, x, y, self.scroll.value).map(Hit::Cell)
    }

    fn set_hover(&mut self, h: Option<Hit>) {
        if h == self.hover {
            return;
        }
        if let Some(Hit::Cell(i)) = self.hover {
            if let Some(t) = self.tiles.get_mut(i) {
                t.hov.set(0.0);
            }
        }
        if let Some(Hit::Btn(b)) = self.hover {
            self.btn_hov[btn_idx(b)].set(0.0);
        }
        match h {
            Some(Hit::Cell(i)) => {
                if let Some(t) = self.tiles.get_mut(i) {
                    t.hov.set(1.0);
                }
            }
            Some(Hit::Btn(b)) => self.btn_hov[btn_idx(b)].set(1.0),
            _ => {}
        }
        self.hover = h;
        self.need_frame = true;
    }

    fn set_press(&mut self, h: Option<Hit>, v: f32) {
        match h {
            Some(Hit::Cell(i)) => {
                if let Some(t) = self.tiles.get_mut(i) {
                    t.press.set(v);
                }
            }
            Some(Hit::Btn(b)) => self.btn_press[btn_idx(b)].set(v),
            _ => {}
        }
    }

    fn close(&mut self, post: &mut Post) {
        if self.closing {
            return;
        }
        self.closing = true;
        self.op = retune(&self.op, 0.20, 1.0, 0.0);
        self.sc = retune(&self.sc, 0.20, 1.0, 0.97);
        self.rise.set(8.0);
        self.sb_drag = None;
        self.pressed = None;
        post.capture = Some(false);
        self.need_frame = true;
    }

    fn activate(&mut self, h: Hit, post: &mut Post) {
        match h {
            Hit::Light(0) => self.close(post),
            Hit::Light(1) => post.minimize = true,
            Hit::Light(_) => {
                post.center = true;
                if self.backdrop_pending {
                    self.backdrop_pending = false;
                    post.start_backdrop = true;
                }
            }
            Hit::Cell(i) => {
                if let Some(t) = self.tiles.get(i) {
                    if t.load != Load::Failed {
                        let s = t.spec.clone();
                        self.choose(Some(s), post);
                    }
                }
            }
            Hit::Btn(Btn::Reset) => {
                if self.current.is_some() {
                    self.choose(None, post);
                }
            }
            Hit::Btn(Btn::Folder) => post.open_folder = true,
            Hit::Scrollbar => {}
        }
        self.need_frame = true;
    }

    /// Стрелки: соседний вариант (и сразу применить).
    fn step_selection(&mut self, dx: i32, dy: i32, post: &mut Post) {
        let Some(i) = neighbor(&self.lay, &self.tiles, self.selected, dx, dy) else { return };
        let s = self.tiles[i].spec.clone();
        self.choose(Some(s), post);
        self.scroll_into_view(i, false);
    }

    fn reload(&mut self) {
        let a = accent_from(crate::setting("ui_accent").as_deref());
        for (sp, v) in self.acc.iter_mut().zip([a.0, a.1, a.2]) {
            sp.set(v);
        }
        self.need_frame = true;
    }

    fn frame(&mut self, post: &mut Post) {
        let now = Instant::now();
        let mut dt = now.duration_since(self.last_frame).as_secs_f32();
        if dt > 0.1 {
            dt = 1.0 / 60.0;
        }
        let dt = dt.clamp(0.001, 0.05);
        self.last_frame = now;
        for sp in self.springs_mut() {
            sp.step(dt);
        }
        if self.closing && (self.op.value <= 0.01 || self.op.settled()) {
            post.destroy = true;
            return;
        }
        if self.dock_retry {
            self.dock_retry = false;
            post.notify_dock = Some(self.key.clone());
        }
        if self.backdrop_pending && (self.in_move || (self.op.settled() && self.sc.settled())) {
            self.backdrop_pending = false;
            post.start_backdrop = true;
        }
        self.pull_backdrop();
        self.need_frame = false;
        self.backdrop_fresh = false;
        if !self.render(true) {
            post.destroy = true;
        }
    }

    fn pull_backdrop(&mut self) {
        let wr = window_rect(self.hwnd);
        let moved = (wr.left, wr.top) != self.last_pos;
        self.last_pos = (wr.left, wr.top);
        let Some(res) = self.res.as_mut() else { return };
        let Some(gl) = res.glass.as_ref() else { return };
        if let Some(b) = res.backdrop.as_mut() {
            if self.backdrop_fresh || moved {
                b.pull(&res.g, gl, wr.left, wr.top);
            }
        } else if moved && self.bg_wallpaper && !self.backdrop_pending {
            gl.backdrop_from_wallpaper(&res.g, self.mon, wr);
        }
    }

    // ---------------- отрисовка ----------------

    fn render(&self, present: bool) -> bool {
        let Some(res) = self.res.as_ref() else { return true };
        let s = self.s;
        let k = self.sc.value;
        let op = self.op.value.clamp(0.0, 1.0);
        let (cw, ch) = (res.g.w as f32, res.g.h as f32);
        let sk = s * k;
        let (cx, cy) = (cw / 2.0, ch / 2.0 + self.rise.value * s);
        res.g.clear();
        if let (Some(gl), true) = (&res.glass, op > 0.003) {
            let mouse = self.mouse.map(|(x, y)| [cx + (x - PW / 2.0) * sk, cy + (y - PH / 2.0) * sk]).unwrap_or([-1.0, -1.0]);
            let p = DockParams {
                view_size: [cw, ch],
                panel_center: [cx, cy],
                panel_half: [PW / 2.0 * sk, PH / 2.0 * sk],
                radius: RADIUS * sk,
                liquid: LIQUID,
                time: 0.0,
                dpi: s,
                mouse,
                opacity: op,
                ..Default::default()
            };
            gl.draw(&res.g, &p);
        }
        let d = &res.g.d2d;
        let r = unsafe {
            d.BeginDraw();
            d.SetTransform(&Matrix3x2::identity());
            if op > 0.003 {
                let base = xform(sk, cx - PW / 2.0 * sk, cy - PH / 2.0 * sk);
                d.SetTransform(&base);
                let layered = op < 0.999;
                if layered {
                    let lp = D2D1_LAYER_PARAMETERS1 {
                        contentBounds: rect(-1e6, -1e6, 1e6, 1e6),
                        geometricMask: ManuallyDrop::new(None),
                        maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                        maskTransform: Matrix3x2::identity(),
                        opacity: op,
                        opacityBrush: ManuallyDrop::new(None),
                        layerOptions: D2D1_LAYER_OPTIONS1_NONE,
                    };
                    d.PushLayer(&lp, None);
                }
                self.draw_body(res, sk, base);
                if layered {
                    d.PopLayer();
                }
            }
            d.EndDraw(None, None)
        };
        if let Err(e) = r {
            crate::log(&format!("иконки: EndDraw: {e}"));
            return false;
        }
        if present {
            res.g.present();
        }
        true
    }

    fn draw_body(&self, res: &Res, sk: f32, base: Matrix3x2) {
        let d = &res.g.d2d;
        let lw = 1.0 / sk.max(0.1);
        unsafe {
            if res.glass.is_some() {
                d.FillGeometry(&res.panel, res.color(color(0.0, 0.0, 0.0, 0.14)), None);
            } else {
                d.FillGeometry(&res.panel, res.color(color(0.08, 0.08, 0.10, 0.94)), None);
            }
            d.DrawGeometry(&res.panel, res.color(white(0.10)), lw, None);
        }
        self.draw_lights(res, lw);
        res.text(T_TITLE, &res.f.head, rect(80.0, 12.0, PW - 80.0, 40.0), white(if self.active { 0.86 } else { 0.55 }));
        self.draw_hero(res, lw);

        // сетка с прокруткой: слой с маской, края мягко уходят
        let ca = self.content_a.value.clamp(0.0, 1.0);
        unsafe {
            let lp = D2D1_LAYER_PARAMETERS1 {
                contentBounds: rect(0.0, VIEW_TOP, PW, VIEW_BOTTOM),
                geometricMask: ManuallyDrop::new(None),
                maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                maskTransform: Matrix3x2::identity(),
                opacity: ca,
                opacityBrush: ManuallyDrop::new(Some(res.fade.clone())),
                layerOptions: D2D1_LAYER_OPTIONS1_NONE,
            };
            d.PushLayer(&lp, None);
            let D2D1_LAYER_PARAMETERS1 { opacityBrush, .. } = lp;
            drop(ManuallyDrop::into_inner(opacityBrush));
            let dy = -self.scroll.value + (1.0 - ca) * 8.0;
            d.SetTransform(&xform(sk, base.m31, base.m32 + dy * sk));
            self.draw_grid(res, lw);
            d.SetTransform(&base);
            d.PopLayer();
        }
        self.draw_scrollbar(res);
        self.draw_footer(res);
    }

    fn draw_lights(&self, res: &Res, lw: f32) {
        let d = &res.g.d2d;
        let hv = self.lights.value.clamp(0.0, 1.0);
        let lit = if self.active { 1.0 } else { hv };
        for (i, &(_, rimc, glyphc)) in LIGHT_COLORS.iter().enumerate() {
            let (cx, cy) = light_center(i);
            let e = D2D1_ELLIPSE { point: Vector2 { x: cx, y: cy }, radiusX: LIGHT_R, radiusY: LIGHT_R };
            unsafe {
                if lit < 0.999 {
                    d.FillEllipse(&e, res.color(color(0.30, 0.30, 0.32, 1.0)));
                }
                if lit > 0.001 {
                    let b = &res.lights[i];
                    b.SetStartPoint(Vector2 { x: 0.0, y: cy - LIGHT_R });
                    b.SetEndPoint(Vector2 { x: 0.0, y: cy + LIGHT_R });
                    b.SetOpacity(lit);
                    d.FillEllipse(&e, b);
                }
                let er = D2D1_ELLIPSE { point: e.point, radiusX: LIGHT_R - lw / 2.0, radiusY: LIGHT_R - lw / 2.0 };
                let rc = mix(color(0.0, 0.0, 0.0, 0.28), rgb(rimc, 0.95), lit);
                d.DrawEllipse(&er, res.color(rc), lw, None);
            }
            if self.pressed == Some(Hit::Light(i)) && self.hover == Some(Hit::Light(i)) {
                res.circle(cx, cy, LIGHT_R, color(0.0, 0.0, 0.0, 0.24));
            }
            if hv > 0.01 {
                let gc = rgb(glyphc, 0.92 * hv);
                match i {
                    0 => {
                        let a = 2.3;
                        res.rline(cx - a, cy - a, cx + a, cy + a, gc, 1.15);
                        res.rline(cx - a, cy + a, cx + a, cy - a, gc, 1.15);
                    }
                    1 => res.rline(cx - 2.9, cy, cx + 2.9, cy, gc, 1.3),
                    _ => {
                        let (a, b) = (2.9, 0.55);
                        res.fill_poly(&[(cx - a, cy - a), (cx + b, cy - a), (cx - a, cy + b)], gc);
                        res.fill_poly(&[(cx + a, cy + a), (cx - b, cy + a), (cx + a, cy - b)], gc);
                    }
                }
            }
        }
    }

    fn draw_hero(&self, res: &Res, lw: f32) {
        let card = hero_rect();
        res.fill_rr(card, 16.0, white(0.055));
        res.rim_rr(card, 16.0, 0.55, lw);
        let cy = (card.top + card.bottom) / 2.0;
        let icx = HERO_X + HERO_ICON / 2.0;
        // подложка-лунка под иконкой: превью читается на любом стекле
        let well = rect(icx - HERO_ICON / 2.0 - 8.0, cy - HERO_ICON / 2.0 - 8.0, icx + HERO_ICON / 2.0 + 8.0, cy + HERO_ICON / 2.0 + 8.0);
        res.fill_rr(well, 18.0, color(0.0, 0.0, 0.0, 0.16));
        res.rim_rr(well, 18.0, 0.35, lw);
        let k = self.hero_pop.value.max(0.3);
        let half = HERO_ICON / 2.0 * k;
        let ir = rect(icx - half, cy - half, icx + half, cy + half);
        match &self.hero {
            Some(b) => res.draw_bmp(b, ir, 1.0),
            None => res.fill_rr(inflate(ir, -6.0, -6.0), 16.0, white(0.06)),
        }
        let bw = res.bw;
        let x0 = HERO_X + HERO_ICON + 22.0;
        let xr = PW - 32.0 - bw - 14.0;
        res.text(&self.name, &res.f.title, rect(x0, cy - 26.0, xr, cy + 2.0), white(0.96));
        res.text(&describe(self.current.as_deref()), &res.f.small, rect(x0, cy + 4.0, xr, cy + 20.0), white(0.58));
        res.text("Щелчок по варианту меняет значок сразу", &res.f.small, rect(x0, cy + 20.0, xr, cy + 36.0), white(0.36));
        self.draw_button(res, Btn::Reset, T_RESET, lw);
        self.draw_button(res, Btn::Folder, T_FOLDER, lw);
    }

    fn draw_button(&self, res: &Res, b: Btn, label: &str, lw: f32) {
        let i = btn_idx(b);
        let en = self.btn_en[i].value.clamp(0.0, 1.0);
        let am = 0.35 + 0.65 * en;
        let h = self.btn_hov[i].value.clamp(0.0, 1.0) * en;
        let p = self.btn_press[i].value.clamp(0.0, 1.2) * en;
        let rc = inflate(btn_rect(b, res.bw), -1.6 * p, -1.0 * p);
        let r = (rc.bottom - rc.top) / 2.0;
        res.fill_rr(rc, r, white((0.11 + 0.07 * h) * am));
        res.sheen_rr(rc, r, 0.45 * am);
        res.rim_rr(rc, r, 0.7 * am, lw);
        res.text(label, &res.f.btn, rc, white(0.92 * am));
    }

    fn draw_grid(&self, res: &Res, lw: f32) {
        let lay = &self.lay;
        let cw = cell_w();
        for &(y, gi) in &lay.heads {
            let g = &self.groups[gi];
            res.text(&g.title, &res.f.small_b, rect(GX0 + 6.0, y, GX1 - 90.0, y + 20.0), white(0.60));
            let n = self.tiles.iter().filter(|t| t.group == gi && t.load != Load::Failed).count();
            if n > 0 {
                res.text(&plural(n, "иконка", "иконки", "иконок"), &res.f.small_r, rect(GX1 - 120.0, y, GX1 - 6.0, y + 20.0), white(0.36));
            }
            // тонкая линия под заголовком
            res.rline(GX0 + 6.0, y + 23.0, GX1 - 6.0, y + 23.0, white(0.07), lw);
        }
        for &(y, t) in &lay.notes {
            res.text(t, &res.f.small, rect(GX0 + 6.0, y, GX1, y + 18.0), white(0.45));
        }
        if let Some(dz) = lay.drop {
            res.fill_rr(dz, 14.0, white(0.03));
            res.stroke_rr(inflate(dz, -lw, -lw), 14.0, white(0.24), 1.3, Some(&res.dash));
            let cx = (dz.left + dz.right) / 2.0;
            res.glyph(0xE8B9, &res.f.glyph, rect(cx - 20.0, dz.top + 14.0, cx + 20.0, dz.top + 44.0), white(0.55));
            res.text("Перетащите сюда PNG, ICO или EXE", &res.f.text, rect(dz.left, dz.top + 48.0, dz.right, dz.top + 66.0), white(0.72));
            res.text("Файл скопируется в папку icons", &res.f.small_c, rect(dz.left, dz.top + 66.0, dz.right, dz.top + 82.0), white(0.40));
        }
        // выделение под выбранной плиткой: переезжает пружиной
        let sa = self.sel_a.value.clamp(0.0, 1.0);
        let acc = self.accent();
        if sa > 0.003 {
            let sr = inflate(rect(self.sel_x.value, self.sel_y.value, self.sel_x.value + cw, self.sel_y.value + cw), -3.0, -3.0);
            res.fill_rr(sr, 13.0, rgb(acc, 0.26 * sa));
            res.sheen_rr(sr, 13.0, 0.30 * sa);
            res.stroke_rr(inflate(sr, -0.9, -0.9), 12.1, rgb(lighten(acc, 0.15), 0.95 * sa), 1.8, None);
        }
        let (vis0, vis1) = (self.scroll.value + VIEW_TOP - cw, self.scroll.value + VIEW_BOTTOM + cw);
        for (i, t) in self.tiles.iter().enumerate() {
            let c = lay.cells[i];
            if c.bottom < vis0 || c.top > vis1 || c.right <= c.left {
                continue;
            }
            let h = t.hov.value.clamp(0.0, 1.0);
            let p = t.press.value.clamp(0.0, 1.2);
            let inner = inflate(c, -3.0, -3.0);
            if h > 0.003 && self.selected != Some(i) {
                res.fill_rr(inner, 13.0, white(0.075 * h));
                res.rim_rr(inner, 13.0, 0.45 * h, lw);
            }
            let (mx, my) = ((c.left + c.right) / 2.0, (c.top + c.bottom) / 2.0);
            match t.load {
                Load::Ready => {
                    let a = t.appear.value.clamp(0.0, 1.2);
                    let k = (0.82 + 0.18 * a) * (1.0 + 0.07 * h) * (1.0 - 0.07 * p);
                    let half = CELL_ICON / 2.0 * k;
                    if let Some(b) = &t.bmp {
                        res.draw_bmp(b, rect(mx - half, my - half, mx + half, my + half), a.min(1.0));
                    }
                }
                Load::Pending => {
                    let half = CELL_ICON / 2.0 * 0.82;
                    res.fill_rr(rect(mx - half, my - half, mx + half, my + half), 10.0, white(0.05));
                }
                Load::Failed => {}
            }
        }
    }

    fn draw_scrollbar(&self, res: &Res) {
        let a = self.sbar.value.clamp(0.0, 1.0);
        if a < 0.01 {
            return;
        }
        let Some((tr, ty, th)) = self.sb_geom() else { return };
        let wide = matches!(self.hover, Some(Hit::Scrollbar)) || self.sb_drag.is_some();
        let x0 = if wide { tr.left - 1.0 } else { tr.left + 1.5 };
        let thumb = rect(x0, ty, tr.right, ty + th);
        res.fill_rr(thumb, (thumb.right - thumb.left) / 2.0, white(0.34 * a));
    }

    fn draw_footer(&self, res: &Res) {
        let t = self.toast.value.clamp(0.0, 1.0);
        let y0 = PH - 34.0;
        // пустая папка: та же подсказка уже крупно в зоне броска
        if t < 0.999 && self.lay.drop.is_none() {
            res.text(T_HINT, &res.f.small_c, rect(24.0, y0 + 4.0 + t * 6.0, PW - 24.0, y0 + 24.0 + t * 6.0), white(0.42 * (1.0 - t)));
        }
        if t > 0.001 && !self.toast_text.is_empty() {
            let dy = (1.0 - t) * 8.0;
            let c = if self.toast_ok { white(0.92 * t) } else { rgb((1.0, 0.50, 0.46), t) };
            let gc = if self.toast_ok { rgb(GREEN, t) } else { rgb(RED, t) };
            let tw = measure(&res.g.dwrite, &res.f.small_b, &self.toast_text).min(PW - 80.0);
            let x = (PW - tw - 22.0) / 2.0;
            let pill = rect(x - 12.0, y0 + 1.0 + dy, x + tw + 34.0, y0 + 27.0 + dy);
            res.fill_rr(pill, 13.0, white(0.08 * t));
            res.rim_rr(pill, 13.0, 0.5 * t, 1.0 / self.s);
            res.glyph(if self.toast_ok { 0xE73E } else { 0xE783 }, &res.f.glyph_s, rect(x - 2.0, y0 + 1.0 + dy, x + 16.0, y0 + 27.0 + dy), gc);
            res.text(&self.toast_text, &res.f.small_b, rect(x + 22.0, y0 + 1.0 + dy, x + 22.0 + tw + 2.0, y0 + 27.0 + dy), c);
        }
    }

    // ---------------- сообщения ----------------

    fn on_message(&mut self, msg: u32, wp: WPARAM, lp: LPARAM, post: &mut Post) -> Option<LRESULT> {
        let client = || ((lp.0 & 0xFFFF) as u16 as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as u16 as i16 as i32);
        match msg {
            WM_MOUSEMOVE => {
                let (x, y) = client();
                let (lx, ly) = self.to_logical(x, y);
                self.mouse = Some((lx, ly));
                if !self.tracking {
                    let mut tme = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: self.hwnd, dwHoverTime: 0 };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                    self.tracking = true;
                }
                if self.closing {
                    return Some(LRESULT(0));
                }
                if let Some((y0, s0)) = self.sb_drag {
                    if let Some((tr, _, h)) = self.sb_geom() {
                        let span = (tr.bottom - tr.top - h).max(1.0);
                        let t = s0 + (ly - y0) / span * self.max_scroll();
                        self.scroll_to(t, true);
                    }
                } else {
                    let h = self.hit(lx, ly);
                    // нажатый элемент подсвечен, только пока курсор на нём
                    if self.pressed.is_some() && h != self.pressed {
                        self.set_press(self.pressed, 0.0);
                    } else if self.pressed.is_some() {
                        self.set_press(self.pressed, 1.0);
                    }
                    self.set_hover(h);
                    let in_lights = inside(lights_zone(), lx, ly);
                    self.lights.set(if in_lights { 1.0 } else { 0.0 });
                    if h == Some(Hit::Scrollbar) {
                        self.sbar.set(1.0);
                    }
                }
                self.need_frame = true;
                Some(LRESULT(0))
            }
            WM_MOUSELEAVE => {
                self.tracking = false;
                if self.sb_drag.is_none() {
                    self.mouse = None;
                    self.set_hover(None);
                    self.lights.set(0.0);
                }
                self.need_frame = true;
                Some(LRESULT(0))
            }
            WM_LBUTTONDOWN => {
                if self.closing {
                    return Some(LRESULT(0));
                }
                let (x, y) = client();
                let (lx, ly) = self.to_logical(x, y);
                let h = self.hit(lx, ly);
                self.pressed = h;
                match h {
                    Some(Hit::Scrollbar) => {
                        if let Some((tr, ty, th)) = self.sb_geom() {
                            if !(ty..ty + th).contains(&ly) {
                                let span = (tr.bottom - tr.top - th).max(1.0);
                                let t = ((ly - tr.top - th / 2.0) / span).clamp(0.0, 1.0) * self.max_scroll();
                                self.scroll_to(t, false);
                                self.sb_drag = Some((ly, t));
                            } else {
                                self.sb_drag = Some((ly, self.scroll.value));
                            }
                        }
                    }
                    Some(Hit::Btn(Btn::Reset)) if self.current.is_none() => self.pressed = None,
                    _ => self.set_press(h, 1.0),
                }
                post.capture = Some(true);
                self.need_frame = true;
                Some(LRESULT(0))
            }
            WM_LBUTTONUP => {
                let (x, y) = client();
                let (lx, ly) = self.to_logical(x, y);
                post.capture = Some(false);
                if self.sb_drag.take().is_some() {
                    self.pressed = None;
                } else if let Some(p) = self.pressed.take() {
                    self.set_press(Some(p), 0.0);
                    if !self.closing && self.hit(lx, ly) == Some(p) {
                        self.activate(p, post);
                    }
                }
                if !self.closing {
                    let h = self.hit(lx, ly);
                    self.set_hover(h);
                }
                self.need_frame = true;
                Some(LRESULT(0))
            }
            WM_CAPTURECHANGED => {
                if lp.0 != self.hwnd.0 as isize {
                    self.sb_drag = None;
                    let p = self.pressed.take();
                    self.set_press(p, 0.0);
                    self.need_frame = true;
                }
                Some(LRESULT(0))
            }
            WM_MOUSEWHEEL => {
                let delta = ((wp.0 >> 16) & 0xFFFF) as u16 as i16 as f32;
                if self.max_scroll() > 0.0 {
                    let t = self.scroll.target - delta / 120.0 * cell_w();
                    self.scroll_to(t, false);
                    // плитка под курсором поменялась
                    if let Some((lx, ly)) = self.mouse {
                        let h = tile_at(&self.lay, lx, ly, self.scroll.target).map(Hit::Cell);
                        if matches!(self.hover, Some(Hit::Cell(_)) | None) {
                            self.set_hover(h);
                        }
                    }
                }
                Some(LRESULT(0))
            }
            WM_KEYDOWN => {
                let vk = wp.0 as u16;
                let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
                let page = VIEW_BOTTOM - VIEW_TOP - 40.0;
                if vk == VK_ESCAPE.0 || (ctrl && vk == b'W' as u16) {
                    self.close(post);
                } else if vk == VK_LEFT.0 {
                    self.step_selection(-1, 0, post);
                } else if vk == VK_RIGHT.0 {
                    self.step_selection(1, 0, post);
                } else if vk == VK_UP.0 {
                    self.step_selection(0, -1, post);
                } else if vk == VK_DOWN.0 {
                    self.step_selection(0, 1, post);
                } else if vk == VK_NEXT.0 {
                    let t = self.scroll.target + page;
                    self.scroll_to(t, false);
                } else if vk == VK_PRIOR.0 {
                    let t = self.scroll.target - page;
                    self.scroll_to(t, false);
                } else if vk == VK_HOME.0 {
                    self.scroll_to(0.0, false);
                } else if vk == VK_END.0 {
                    let t = self.max_scroll();
                    self.scroll_to(t, false);
                } else if vk == VK_BACK.0 || vk == VK_DELETE.0 {
                    if self.current.is_some() {
                        self.choose(None, post);
                    }
                }
                Some(LRESULT(0))
            }
            WM_DROPFILES => {
                let hd = HDROP(wp.0 as *mut _);
                let mut files = Vec::new();
                unsafe {
                    let n = DragQueryFileW(hd, 0xFFFF_FFFF, None);
                    for i in 0..n.min(64) {
                        let len = DragQueryFileW(hd, i, None) as usize;
                        let mut buf = vec![0u16; len + 1];
                        let got = DragQueryFileW(hd, i, Some(&mut buf)) as usize;
                        files.push(String::from_utf16_lossy(&buf[..got.min(len)]));
                    }
                    DragFinish(hd);
                }
                if !self.closing && !files.is_empty() {
                    self.import(&files, post);
                    post.show = true;
                }
                Some(LRESULT(0))
            }
            WM_NCHITTEST => {
                if self.closing {
                    return Some(LRESULT(HTCLIENT as isize));
                }
                let mut pt = POINT { x: client().0, y: client().1 };
                unsafe {
                    let _ = ScreenToClient(self.hwnd, &mut pt);
                }
                let (lx, ly) = self.to_logical(pt.x, pt.y);
                let code = if is_caption(lx, ly) { HTCAPTION } else { HTCLIENT };
                Some(LRESULT(code as isize))
            }
            WM_ACTIVATE => {
                self.active = (wp.0 & 0xFFFF) as u32 != WA_INACTIVE;
                self.need_frame = true;
                None
            }
            WM_SIZE => {
                if wp.0 as u32 == SIZE_MINIMIZED {
                    self.minimized = true;
                } else if self.minimized {
                    self.minimized = false;
                    self.need_frame = true;
                }
                None
            }
            WM_ENTERSIZEMOVE => {
                self.in_move = true;
                if self.backdrop_pending {
                    self.backdrop_pending = false;
                    post.start_backdrop = true;
                }
                if let Some(b) = self.res.as_ref().and_then(|r| r.backdrop.as_ref()) {
                    b.set_fps(DRAG_FPS);
                }
                unsafe {
                    SetTimer(Some(self.hwnd), T_DRAG, 15, None);
                }
                None
            }
            WM_EXITSIZEMOVE => {
                self.in_move = false;
                unsafe {
                    let _ = KillTimer(Some(self.hwnd), T_DRAG);
                }
                if let Some(b) = self.res.as_ref().and_then(|r| r.backdrop.as_ref()) {
                    b.set_fps(IDLE_FPS);
                }
                self.backdrop_fresh = true;
                self.need_frame = true;
                None
            }
            WM_TIMER => {
                match wp.0 {
                    T_DRAG => {
                        self.backdrop_fresh = true;
                        self.frame(post);
                    }
                    T_TOAST => {
                        unsafe {
                            let _ = KillTimer(Some(self.hwnd), T_TOAST);
                        }
                        self.toast.set(0.0);
                        self.need_frame = true;
                    }
                    T_SBAR => {
                        unsafe {
                            let _ = KillTimer(Some(self.hwnd), T_SBAR);
                        }
                        if self.sb_drag.is_none() && self.hover != Some(Hit::Scrollbar) {
                            self.sbar.set(0.0);
                            self.need_frame = true;
                        }
                    }
                    _ => {}
                }
                Some(LRESULT(0))
            }
            WM_MOVE => {
                self.backdrop_fresh = true;
                self.need_frame = true;
                None
            }
            WM_DPICHANGED | WM_DISPLAYCHANGE => {
                // окно маленькое и живёт недолго: под новый экран проще открыть заново
                if !self.in_move {
                    post.destroy = true;
                }
                Some(LRESULT(0))
            }
            WM_APP_BACKDROP => {
                self.backdrop_fresh = true;
                Some(LRESULT(0))
            }
            WM_IP_LOADED => {
                self.drain_loaded();
                Some(LRESULT(0))
            }
            WM_CLOSE => {
                self.close(post);
                Some(LRESULT(0))
            }
            WM_IP_KILL => {
                post.destroy = true;
                Some(LRESULT(0))
            }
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

// ---------------- окно ----------------

fn register_class(hinst: HINSTANCE) -> bool {
    if CLASS_OK.with(|c| c.get()) {
        return true;
    }
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hIcon: LoadIconW(None, IDI_APPLICATION).unwrap_or_default(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            crate::log("иконки: RegisterClassExW не удался");
            return false;
        }
    }
    CLASS_OK.with(|c| c.set(true));
    true
}

fn monitor_info(hmon: HMONITOR) -> (RECT, RECT, f32) {
    unsafe {
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let ok = GetMonitorInfoW(hmon, &mut mi).as_bool();
        let (mut dx, mut dy) = (96u32, 96u32);
        let _ = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
        let s = (dx as f32 / 96.0).clamp(0.5, 4.0);
        if ok {
            (mi.rcMonitor, mi.rcWork, s)
        } else {
            let r = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
            (r, r, s)
        }
    }
}

fn anchor_monitor(ax: i32, ay: i32) -> HMONITOR {
    unsafe {
        if ax == i32::MIN || ay == i32::MIN {
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST)
        } else {
            MonitorFromPoint(POINT { x: ax, y: ay }, MONITOR_DEFAULTTONEAREST)
        }
    }
}

/// Открыть окно выбора иконки для значка дока. key: ключ значка в доке (путь в нижнем регистре или
/// aumid:...), path: что он запускает (exe, lnk, shell:AppsFolder\...), name: подпись. anchor: точка значка
/// на экране (физ. px, середина по x и верх значка); окно встаёт над ней. i32::MIN: по центру экрана.
/// Можно звать из обработчиков дока: само окно создаётся в ближайшем кадре общего цикла.
pub fn open(key: &str, path: &str, name: &str, anchor_x: i32, anchor_y: i32) {
    PENDING.with(|p| *p.borrow_mut() = Some(Req { key: key.into(), path: path.into(), name: name.into(), ax: anchor_x, ay: anchor_y }));
}

#[allow(dead_code)]
pub fn is_open() -> bool {
    STATE.with(|c| c.try_borrow().map(|g| g.as_ref().map(|st| !st.closing).unwrap_or(false)).unwrap_or(true))
}

fn open_now(req: Req) {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| open_inner(req)));
    match r {
        Ok(Ok(())) => {}
        Ok(Err(e)) => crate::log(&format!("иконки: окно не открылось: {e}")),
        Err(_) => {
            crate::log("иконки: паника при открытии");
            kill_now();
        }
    }
}

fn open_inner(req: Req) -> Result<()> {
    let hmon = anchor_monitor(req.ax, req.ay);
    // уже открыто на этом экране: показать другую программу на месте; на другом экране: заново
    let mut post = Post::default();
    let existing = STATE.with(|c| {
        let mut g = c.try_borrow_mut().ok()?;
        let st = g.as_mut()?;
        if st.hmon != hmon {
            return Some(None);
        }
        if st.closing {
            st.closing = false;
            st.op = retune(&st.op, 0.28, 0.92, 1.0);
            st.sc = retune(&st.sc, 0.30, 0.86, 1.0);
            st.rise.set(0.0);
        }
        if st.key != req.key.trim().to_lowercase() {
            st.retarget(&req);
            st.content_a.snap(0.0);
            st.content_a.set(1.0);
            let (_, work, s) = monitor_info(hmon);
            post.move_to = Some(place(req.ax, req.ay, st.win_w, st.win_h, s, work));
        }
        post.show = true;
        st.need_frame = true;
        Some(Some(st.hwnd))
    });
    match existing {
        Some(Some(h)) => {
            apply(h, post);
            return Ok(());
        }
        Some(None) => kill_now(),
        None => {}
    }
    let hinst: HINSTANCE = unsafe { windows::Win32::System::LibraryLoader::GetModuleHandleW(None)?.into() };
    if !register_class(hinst) {
        return Ok(());
    }
    let t0 = Instant::now();
    unsafe {
        let (mon, work, s) = monitor_info(hmon);
        let (w, h) = win_size(s);
        let (x, y) = place(req.ax, req.ay, w, h, s, work);
        let title: Vec<u16> = format!("Иконка: {}", req.name).encode_utf16().chain(std::iter::once(0)).collect();
        let hwnd = CreateWindowExW(
            WS_EX_APPWINDOW | WS_EX_NOREDIRECTIONBITMAP,
            CLASS,
            PCWSTR(title.as_ptr()),
            WS_POPUP | WS_MINIMIZEBOX | WS_SYSMENU,
            x,
            y,
            w,
            h,
            None,
            None,
            Some(hinst),
            None,
        )?;
        let pref = DWMWCP_DONOTROUND;
        let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &pref as *const _ as *const _, std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32);
        // бросок файлов, в том числе из обычного Проводника в AquaShell с правами администратора
        for m in [WM_DROPFILES, WM_COPYDATA, WM_COPYGLOBALDATA] {
            let _ = ChangeWindowMessageFilterEx(hwnd, m, MSGFLT_ALLOW, None);
        }
        DragAcceptFiles(hwnd, true);
        let st = match St::new(hwnd, s, hmon, mon, &req, Bg::Screen, true, true) {
            Ok(st) => st,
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
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
        crate::log(&format!("иконки: окно для {} открыто за {:.1} мс", req.key, t0.elapsed().as_secs_f64() * 1000.0));
    }
    Ok(())
}

/// Перечитать настройки (цвет акцента).
pub fn reload_settings() {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        STATE.with(|c| match c.try_borrow_mut() {
            Ok(mut g) => {
                if let Some(st) = g.as_mut() {
                    st.reload();
                }
            }
            Err(_) => LOST_RELOAD.with(|l| l.set(true)),
        })
    }));
    if r.is_err() {
        crate::log("иконки: паника при перечитывании настроек");
    }
}

/// Для общего цикла: нужны ли кадры (анимация, ожидающее открытие, отложенные события).
pub fn wants_frames() -> bool {
    if PENDING.with(|p| p.borrow().is_some()) {
        return true;
    }
    if LOST_BACKDROP.with(|c| c.get()) || LOST_LOADED.with(|c| c.get()) || LOST_RELOAD.with(|c| c.get()) {
        return true;
    }
    STATE.with(|c| c.try_borrow().ok().and_then(|g| g.as_ref().map(|st| st.wants_frames())).unwrap_or(false))
}

/// Кадр (из общего цикла, потом DwmFlush). Здесь же открывается окно, о котором попросил док.
pub fn frame() {
    if let Some(req) = PENDING.with(|p| p.borrow_mut().take()) {
        open_now(req);
    }
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut post = Post::default();
        let hwnd = STATE.with(|c| {
            let mut g = c.try_borrow_mut().ok()?;
            let Some(st) = g.as_mut() else {
                LOST_BACKDROP.with(|l| l.set(false));
                LOST_LOADED.with(|l| l.set(false));
                LOST_RELOAD.with(|l| l.set(false));
                return None;
            };
            if LOST_BACKDROP.with(|l| l.replace(false)) {
                st.backdrop_fresh = true;
            }
            if LOST_RELOAD.with(|l| l.replace(false)) {
                st.reload();
            }
            if LOST_LOADED.with(|l| l.replace(false)) {
                st.drain_loaded();
            }
            if st.wants_frames() {
                st.frame(&mut post);
            }
            Some(st.hwnd)
        });
        if let Some(h) = hwnd {
            apply(h, post);
        }
    }));
    if r.is_err() {
        crate::log("иконки: паника в кадре, закрываю");
        kill_now();
    }
}

/// Выход из AquaShell: окно закрывается сразу.
pub fn shutdown() {
    PENDING.with(|p| p.borrow_mut().take());
    kill_now();
}

fn take_state() -> Option<St> {
    STATE.with(|c| c.try_borrow_mut().ok().and_then(|mut g| g.take()))
}

fn kill_now() {
    if let Some(st) = take_state() {
        let h = st.hwnd;
        drop(st);
        unsafe {
            let _ = DestroyWindow(h);
        }
    }
}

/// Захват WGC под окном (как в настройках: ресурсы на время запуска вынимаем из состояния).
fn start_backdrop(hwnd: HWND) {
    let taken = STATE.with(|c| {
        let mut g = c.try_borrow_mut().ok()?;
        let st = g.as_mut().filter(|st| st.hwnd == hwnd)?;
        let res = st.res.take()?;
        Some((res, st.hmon, st.mon, st.in_move))
    });
    let Some((mut res, hmon, mon, in_move)) = taken else { return };
    if res.glass.is_some() && res.backdrop.is_none() {
        match Backdrop::start(&res.g, hmon, mon, hwnd) {
            Ok(b) => {
                b.set_fps(if in_move { DRAG_FPS } else { IDLE_FPS });
                res.backdrop = Some(b);
            }
            Err(e) => crate::log(&format!("иконки: захват фона не работает, беру обои: {e}")),
        }
    }
    let mut res = Some(res);
    STATE.with(|c| {
        if let Ok(mut g) = c.try_borrow_mut() {
            if let Some(st) = g.as_mut().filter(|st| st.hwnd == hwnd) {
                let r = res.take();
                st.bg_wallpaper = r.as_ref().map(|r| r.backdrop.is_none()).unwrap_or(true);
                st.res = r;
                st.backdrop_fresh = true;
                st.need_frame = true;
            }
        }
    });
    drop(res);
    // пока ресурсов не было, загрузчик мог положить иконки
    LOST_LOADED.with(|l| l.set(true));
}

fn open_icons_folder() {
    let dir = icons::icons_dir();
    if let Err(e) = std::process::Command::new("explorer.exe").arg(&dir).spawn() {
        crate::log(&format!("иконки: Проводник не открылся: {e}"));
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
        if let Some(key) = post.notify_dock {
            // док занят (мы внутри его обработчика): повторим в следующем кадре
            if !crate::dock::icon_changed(&key) {
                STATE.with(|c| {
                    if let Ok(mut g) = c.try_borrow_mut() {
                        if let Some(st) = g.as_mut() {
                            st.dock_retry = true;
                        }
                    }
                });
            }
        }
        if post.open_folder {
            open_icons_folder();
        }
        if post.minimize {
            let _ = ShowWindow(hwnd, SW_MINIMIZE);
        }
        if let Some((x, y)) = post.move_to {
            let _ = SetWindowPos(hwnd, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
        if post.show && !post.destroy {
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindow(hwnd, SW_RESTORE);
            }
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
        }
        if post.start_backdrop && !post.destroy {
            start_backdrop(hwnd);
        }
        if post.center {
            let hmon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            let (_, work, s) = monitor_info(hmon);
            let wr = window_rect(hwnd);
            let (x, y) = place(i32::MIN, i32::MIN, wr.right - wr.left, wr.bottom - wr.top, s, work);
            let _ = SetWindowPos(hwnd, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
        if post.destroy {
            let st = STATE.with(|c| c.try_borrow_mut().ok().and_then(|mut g| if g.as_ref().map(|s| s.hwnd == hwnd).unwrap_or(false) { g.take() } else { None }));
            for t in [T_DRAG, T_TOAST, T_SBAR] {
                let _ = KillTimer(Some(hwnd), t);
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
        drop(st);
        return None;
    }
    let mut post = Post::default();
    let res = STATE.with(|c| {
        let Ok(mut g) = c.try_borrow_mut() else {
            match msg {
                WM_APP_BACKDROP => LOST_BACKDROP.with(|l| l.set(true)),
                WM_IP_LOADED => LOST_LOADED.with(|l| l.set(true)),
                _ => {}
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
            crate::log("иконки: паника в обработчике, закрываю");
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_IP_KILL, WPARAM(0), LPARAM(0));
                DefWindowProcW(hwnd, msg, wp, lp)
            }
        }
    }
}

// ---------------- тесты ----------------

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::{GUID, HSTRING};
    use windows::Win32::Graphics::Direct3D11::*;
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;

    fn temp_base(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("aquashell_iconpick_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).expect("временная папка");
        icons::set_test_base(Some(p.clone()));
        p
    }

    fn groups_tiles(counts: &[usize], drop_last: bool) -> (Vec<Group>, Vec<Tile>) {
        let mut g = Vec::new();
        let mut t = Vec::new();
        for (gi, &n) in counts.iter().enumerate() {
            let last = gi + 1 == counts.len();
            g.push(Group { title: format!("g{gi}"), note: if n == 0 && !last { Some("пусто") } else { None }, drop_zone: last && drop_last });
            for i in 0..n {
                t.push(Tile::new(format!("{gi}:{i}"), gi));
            }
        }
        (g, t)
    }

    #[test]
    fn iconpick_layout_hit() {
        let cw = cell_w();
        // 20 иконок из exe, 3 картинки
        let (g, t) = groups_tiles(&[20, 3], true);
        let lay = layout(&g, &t);
        assert_eq!(lay.heads.len(), 2);
        assert_eq!(lay.cells.len(), 23);
        let y0 = VIEW_TOP + 8.0 + HEAD_H;
        assert_eq!(lay.cells[0].top, y0);
        assert_eq!(lay.cells[0].left, GX0);
        assert!((lay.cells[5].left - (GX0 + 5.0 * cw)).abs() < 0.01, "6 в ряд");
        assert_eq!(lay.cells[6].top, y0 + cw, "седьмая на второй строке");
        assert_eq!(lay.cells[19].top, y0 + 3.0 * cw);
        // вторая группа после трёх строк
        let y1 = y0 + 4.0 * cw + SEC_GAP + HEAD_H;
        assert_eq!(lay.heads[1].0, y0 + 4.0 * cw + SEC_GAP);
        assert_eq!(lay.cells[20].top, y1);
        assert!(lay.drop.is_none(), "папка не пустая");
        assert_eq!(lay.bottom, y1 + cw);
        // попадание: центр ячейки, край (3 px поля) мимо, прокрутка сдвигает
        let c = lay.cells[9];
        let (mx, my) = ((c.left + c.right) / 2.0, (c.top + c.bottom) / 2.0);
        assert_eq!(tile_at(&lay, mx, my, 0.0), Some(9));
        assert_eq!(tile_at(&lay, c.left + 1.0, my, 0.0), None);
        assert_eq!(tile_at(&lay, mx, my - 30.0, 30.0), Some(9));
        assert_eq!(tile_at(&lay, mx, VIEW_TOP - 1.0, 0.0), None, "над областью сетки");
        // вторая группа ниже видимой области: только с прокруткой
        let c = lay.cells[22];
        let (mx, my) = ((c.left + c.right) / 2.0, (c.top + c.bottom) / 2.0);
        let need = (my - VIEW_BOTTOM + 10.0).max(0.0);
        assert!(need <= max_scroll(&lay), "до последней можно докрутить");
        assert_eq!(tile_at(&lay, mx, my - need, need), Some(22));

        // программа без ресурсов, пустая папка: подсказка и зона броска
        let (g, t) = groups_tiles(&[0, 0], true);
        let lay = layout(&g, &t);
        assert_eq!(lay.notes.len(), 1);
        let dz = lay.drop.expect("зона броска");
        assert_eq!(dz.bottom - dz.top, DROP_H);
        assert!(dz.bottom < VIEW_BOTTOM, "зона видна без прокрутки");
        assert_eq!(max_scroll(&lay), 0.0);

        // кнопки не налезают на текст и друг на друга
        let (r, f) = (btn_rect(Btn::Reset, 170.0), btn_rect(Btn::Folder, 170.0));
        assert!(r.bottom < f.top && r.top > HERO_TOP && f.bottom < HERO_BOTTOM);
        assert!(r.left > HERO_X + HERO_ICON + 150.0);
        assert!(is_caption(300.0, 20.0) && !is_caption(LIGHT_X0, LIGHT_Y) && !is_caption(300.0, 60.0));
    }

    #[test]
    fn iconpick_neighbors() {
        let (g, mut t) = groups_tiles(&[11, 3], true);
        // вторая иконка пустая: выпадает, остальные сдвигаются
        t[1].load = Load::Failed;
        let lay = layout(&g, &t);
        assert_eq!(lay.cells[1].right, lay.cells[1].left, "у пустой нет места");
        assert_eq!(lay.cells[2].left, GX0 + cell_w(), "третья встала на место второй");
        assert_eq!(neighbor(&lay, &t, None, 1, 0), Some(0));
        assert_eq!(neighbor(&lay, &t, Some(0), 1, 0), Some(2), "через пустую");
        assert_eq!(neighbor(&lay, &t, Some(2), -1, 0), Some(0));
        assert_eq!(neighbor(&lay, &t, Some(0), -1, 0), None, "левее некуда");
        // вниз: тот же столбец на следующей строке (у первой группы 10 видимых: 6 + 4)
        assert_eq!(neighbor(&lay, &t, Some(3), 0, 1), Some(9), "столбец 2 второй строки");
        // со второй строки вниз: в следующую группу, ближайший столбец
        assert_eq!(neighbor(&lay, &t, Some(8), 0, 1), Some(12));
        assert_eq!(neighbor(&lay, &t, Some(13), 0, 1), None, "ниже ничего");
        assert_eq!(neighbor(&lay, &t, Some(12), 0, -1), Some(8));
        assert_eq!(neighbor(&lay, &t, Some(7), 0, -1), Some(0), "вверх в тот же столбец");
    }

    #[test]
    fn iconpick_place() {
        let work = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };
        let s = 1.0;
        let (w, h) = win_size(s);
        let m = MARGIN as i32;
        // над значком в середине: низ панели на 10 px выше точки
        let (x, y) = place(960, 980, w, h, s, work);
        assert_eq!(x, 960 - w / 2);
        assert_eq!(y + h - m, 970);
        // у левого края: панель не вылезает (вылезает только прозрачное поле)
        let (x, _) = place(20, 980, w, h, s, work);
        assert_eq!(x, -m);
        let (x, _) = place(1910, 980, w, h, s, work);
        assert_eq!(x + w - m, 1920);
        // значок у верха (док сверху): окно прижато к верху
        let (_, y) = place(960, 30, w, h, s, work);
        assert_eq!(y, -m);
        // без точки: по центру
        let (x, y) = place(i32::MIN, i32::MIN, w, h, s, work);
        assert_eq!((x, y), ((1920 - w) / 2, (1040 - h) / 2));
        // второй монитор слева, масштаб 1.5
        let work2 = RECT { left: -2560, top: 0, right: 0, bottom: 1400 };
        let (w2, h2) = win_size(1.5);
        let (x, y) = place(-1280, 1350, w2, h2, 1.5, work2);
        assert_eq!(x, -1280 - w2 / 2);
        assert!(y + h2 <= 1400 + (MARGIN * 1.5) as i32);
    }

    #[test]
    fn iconpick_texts() {
        assert_eq!(plural(1, "иконка", "иконки", "иконок"), "1 иконка");
        assert_eq!(plural(3, "иконка", "иконки", "иконок"), "3 иконки");
        assert_eq!(plural(11, "иконка", "иконки", "иконок"), "11 иконок");
        assert_eq!(plural(22, "иконка", "иконки", "иконок"), "22 иконки");
        assert_eq!(plural(312, "иконка", "иконки", "иконок"), "312 иконок");
        assert_eq!(describe(None), "Сейчас: обычная иконка");
        assert_eq!(describe(Some("C:\\x\\shell32.dll,4")), "Сейчас: shell32.dll · иконка 5");
        assert_eq!(describe(Some("C:\\Users\\a\\icons\\Finder.png")), "Сейчас: Finder.png");
        assert_eq!(accent_from(Some("purple")), (0.749, 0.353, 0.949));
        assert_eq!(accent_from(None), BLUE);
        assert_eq!(accent_from(Some("multicolor")), BLUE);
        for t in [T_TITLE, T_RESET, T_FOLDER, T_HINT] {
            assert!(!t.contains('\u{2014}'), "длинное тире в «{t}»");
        }
    }

    /// Скопировать задний буфер в память (BGRA premultiplied).
    fn read_back(g: &Gfx) -> Vec<u8> {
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

    /// PNG с прозрачностью (из premultiplied в обычную альфу).
    fn save_png(px: &[u8], w: u32, h: u32, path: &str) {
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

    fn hidden_window(hinst: HINSTANCE, s: f32, work: RECT) -> HWND {
        let (w, h) = win_size(s);
        let (x, y) = place(i32::MIN, i32::MIN, w, h, s, work);
        let hwnd = unsafe { CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP, CLASS, w!("AquaShell IconPick Test"), WS_POPUP, x, y, w, h, None, None, Some(hinst), None) }.expect("окно");
        assert!(!unsafe { IsWindowVisible(hwnd) }.as_bool());
        hwnd
    }

    fn settle(st: &mut St) {
        for sp in st.springs_mut() {
            let t = sp.target;
            sp.snap(t);
        }
    }

    /// Фоновый загрузчик как в настоящем окне: плитки приходят из потока, старое поколение отбрасывается.
    #[test]
    fn iconpick_loader_thread() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        let base = temp_base("loader");
        unsafe {
            let hinst: HINSTANCE = GetModuleHandleW(None).expect("module").into();
            assert!(register_class(hinst));
            let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let (mon, work, _) = monitor_info(hmon);
            let hwnd = hidden_window(hinst, 1.0, work);
            let req = Req { key: "c:\\windows\\explorer.exe".into(), path: "C:\\Windows\\explorer.exe".into(), name: "Проводник".into(), ax: i32::MIN, ay: i32::MIN };
            let mut st = St::new(hwnd, 1.0, hmon, mon, &req, Bg::Wallpaper, false, true).expect("состояние");
            assert!(st.loader.is_some());
            assert!(st.hero.is_some(), "превью есть уже в первом кадре");
            let n = st.tiles.len();
            assert!(n > 5);
            // старое задание (другое поколение) поток пропускает
            let stale = Job::Tile { gen: st.gen.wrapping_sub(1), idx: 0, spec: st.tiles[0].spec.clone(), px: 32 };
            st.send(stale);
            let t0 = Instant::now();
            while st.tiles.iter().any(|t| t.load == Load::Pending) && t0.elapsed().as_secs() < 10 {
                std::thread::sleep(std::time::Duration::from_millis(15));
                st.drain_loaded();
            }
            assert!(st.tiles.iter().all(|t| t.load != Load::Pending), "загрузка не закончилась за 10 с");
            println!("загрузчик: {n} плиток за {:.0} мс", t0.elapsed().as_secs_f64() * 1000.0);
            assert!(st.tiles.iter().filter(|t| t.load == Load::Ready).count() >= n - 2);
            // окно показывает другую программу: результаты старой не принимаются
            let old_gen = st.gen;
            st.accept(Done { gen: old_gen.wrapping_sub(5), target: Target::Tile(0), icon: None });
            assert_eq!(st.tiles[0].load, Load::Ready);
            drop(st);
            let _ = DestroyWindow(hwnd);
        }
        icons::set_test_base(None);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Скрытое окно, своя графика, кадры в PNG (окно не показывается, настоящий LOCALAPPDATA не трогается).
    #[test]
    fn iconpick_preview_png() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        let base = temp_base("preview");
        // папка icons: несколько картинок из системных библиотек
        let dir_icons = icons::icons_dir();
        for (f, i, name) in [("imageres.dll", 1, "Документы"), ("imageres.dll", 109, "Музыка"), ("shell32.dll", 43, "Звезда"), ("imageres.dll", 3, "Папка")] {
            if let Some(ic) = icons::from_resource(&format!("C:\\Windows\\System32\\{f}"), i, 256) {
                assert!(icons::save_png(&ic, &dir_icons.join(format!("{name}.png")).to_string_lossy()));
            }
        }
        unsafe {
            let hinst: HINSTANCE = GetModuleHandleW(None).expect("module").into();
            assert!(register_class(hinst));
            let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
            let (mon, work, _) = monitor_info(hmon);
            let s = 1.25;
            let hwnd = hidden_window(hinst, s, work);
            let req = Req { key: "c:\\windows\\explorer.exe".into(), path: "C:\\Windows\\explorer.exe".into(), name: "Проводник".into(), ax: i32::MIN, ay: i32::MIN };
            let mut st = St::new(hwnd, s, hmon, mon, &req, Bg::Wallpaper, false, false).expect("состояние");
            assert!(st.groups.len() >= 2, "exe и папка");
            assert!(st.tiles.iter().filter(|t| t.group == 0).count() > 5, "иконки explorer.exe");
            st.load_sync();
            assert!(st.tiles.iter().all(|t| t.load == Load::Ready), "все загрузились");
            assert!(st.hero.is_some(), "превью обычной иконки");
            settle(&mut st);
            let out = env!("CARGO_MANIFEST_DIR").to_string() + "\\preview";
            let _ = std::fs::create_dir_all(&out);
            let shot = |st: &St, name: &str| {
                assert!(st.render(false), "кадр не нарисовался");
                let res = st.res.as_ref().expect("ресурсы");
                let px = read_back(&res.g);
                let (cw, ch) = (res.g.w, res.g.h);
                let at = |x: u32, y: u32| px[((y * cw + x) * 4 + 3) as usize];
                assert!(at(cw / 2, ch / 2) > 240, "центр панели alpha {}", at(cw / 2, ch / 2));
                assert!(at(1, 1) < 8, "угол окна прозрачный");
                save_png(&px, cw, ch, &format!("{out}\\{name}"));
            };

            // 1. обычная иконка, курсор на третьей плитке
            st.set_hover(Some(Hit::Cell(2)));
            st.mouse = Some((200.0, 230.0));
            settle(&mut st);
            shot(&st, "iconpick_default.png");

            // 2. выбрана иконка из exe: выделение, превью, подпись; icons.txt во временной папке
            let mut post = Post::default();
            let spec = st.tiles[4].spec.clone();
            st.activate(Hit::Cell(4), &mut post);
            assert_eq!(post.notify_dock.as_deref(), Some("c:\\windows\\explorer.exe"));
            assert_eq!(st.current.as_deref(), Some(spec.as_str()));
            assert_eq!(st.selected, Some(4));
            assert_eq!(icons::override_for("C:\\Windows\\explorer.exe").as_deref(), Some(spec.as_str()));
            assert!(std::fs::read_to_string(base.join("icons.txt")).unwrap().contains(&spec));
            st.set_hover(Some(Hit::Btn(Btn::Reset)));
            settle(&mut st);
            shot(&st, "iconpick_selected.png");

            // 3. брошен PNG: копия в папке icons, сразу выбран, всплывашка
            let outside = base.join("drop");
            std::fs::create_dir_all(&outside).unwrap();
            let dropped = outside.join("Мой Проводник.png");
            let ic = icons::from_resource("C:\\Windows\\System32\\imageres.dll", 186, 256).or_else(|| icons::from_resource("C:\\Windows\\explorer.exe", 1, 256)).expect("картинка");
            assert!(icons::save_png(&ic, &dropped.to_string_lossy()));
            let mut post = Post::default();
            st.import(&[dropped.to_string_lossy().into_owned()], &mut post);
            let dst = dir_icons.join("Мой Проводник.png");
            assert!(dst.exists(), "скопирован в icons");
            assert_eq!(st.current.as_deref(), Some(dst.to_string_lossy().as_ref()));
            let sel = st.selected.expect("выбран");
            assert_eq!(st.tiles[sel].group, st.folder_group());
            assert!(st.toast.target > 0.5 && st.toast_text.starts_with("Добавлено"));
            st.set_hover(Some(Hit::Cell(sel)));
            settle(&mut st);
            st.sbar.snap(1.0);
            shot(&st, "iconpick_folder.png");

            // 4. «Вернуть обычную»: строка убрана, выделения нет
            st.toast.snap(0.0);
            let mut post = Post::default();
            st.activate(Hit::Btn(Btn::Reset), &mut post);
            assert!(st.current.is_none() && st.selected.is_none());
            assert_eq!(icons::override_for("c:\\windows\\explorer.exe"), None);
            assert!(post.notify_dock.is_some());
            // ошибка броска
            let bad = outside.join("заметка.txt");
            std::fs::write(&bad, "x").unwrap();
            st.import(&[bad.to_string_lossy().into_owned()], &mut post);
            assert!(!st.toast_ok);
            st.scroll.snap(0.0);
            st.set_hover(None);
            st.active = false;
            settle(&mut st);
            shot(&st, "iconpick_reset_error.png");
            drop(st);
            let _ = DestroyWindow(hwnd);

            // 5. программа без ресурсов (UWP) и пустая папка: подсказка и зона броска
            let base2 = temp_base("preview_empty");
            let hwnd = hidden_window(hinst, s, work);
            let req = Req { key: "aumid:microsoft.windowscalculator_8wekyb3d8bbwe!app".into(), path: "shell:AppsFolder\\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into(), name: "Калькулятор".into(), ax: i32::MIN, ay: i32::MIN };
            let mut st = St::new(hwnd, s, hmon, mon, &req, Bg::Wallpaper, false, false).expect("состояние 2");
            assert!(st.tiles.is_empty());
            assert!(st.lay.drop.is_some() && st.lay.notes.len() == 1);
            settle(&mut st);
            shot(&st, "iconpick_empty.png");
            drop(st);
            let _ = DestroyWindow(hwnd);
            icons::set_test_base(None);
            let _ = std::fs::remove_dir_all(&base);
            let _ = std::fs::remove_dir_all(&base2);
        }
    }
}
