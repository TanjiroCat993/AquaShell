//! Experimental menu metadata only. Never persist provider strings or COM handles.
use super::{Duration, Instant};
use std::collections::VecDeque;
use std::time::SystemTime;

pub(super) const PREF: &str = "menubar_discover_commands";
pub(super) const TTL: Duration = Duration::from_secs(90);
const NEG_TTL: Duration = Duration::from_secs(30);
const CAP: usize = 24;
pub(super) const MAX_GROUPS: usize = 24;
pub(super) const MAX_ROWS: usize = 48;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Item {
    pub label: String,
    pub accelerator: String,
    pub access: String,
    pub culture: Option<i32>,
    pub can_activate: bool,
}
impl Item {
    pub fn hint(&self) -> String {
        match (self.accelerator.as_str(), self.access.as_str()) {
            ("", a) => a.into(),
            (s, "") => s.into(),
            (s, a) if s == a => s.into(),
            (s, a) => format!("{s} · {a}"),
        }
    }
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Group { pub item: Item, pub children: Vec<Item> }

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Owner { pub hwnd: isize, pub pid: u32, pub path: String }
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Revision {
    pub file_version: Option<(u32,u32)>,
    pub bytes: u64,
    pub modified: SystemTime,
    pub culture: Option<i32>,
}
pub(super) fn clean_text(s: &str, max: usize) -> Option<String> {
    let v = s.trim();
    (!v.is_empty() && v.chars().count() <= max && !v.chars().any(|c| c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')))
        .then(|| v.to_string())
}
pub(super) fn culture(n: i32) -> Option<i32> { (n > 0 && n != 0x7f).then_some(n) }
/// No network I/O for metadata. If there is no trustworthy local revision, do not memoize.
pub(super) fn revision(path: &str, language: Option<i32>) -> Option<Revision> {
    let b = path.as_bytes();
    if b.len() < 3 || !b[0].is_ascii_alphabetic() || b[1] != b':' || !(b[2] == b'\\' || b[2] == b'/') { return None; }
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{GetDriveTypeW, GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW, VS_FIXEDFILEINFO, VS_FFI_SIGNATURE};
    let root=[b[0] as u16, b':' as u16, b'\\' as u16, 0];
    if unsafe {GetDriveTypeW(PCWSTR(root.as_ptr()))}!=3{return None} // DRIVE_FIXED; no mapped shares
    let m = std::fs::metadata(path).ok()?;
    let wide:Vec<_>=path.encode_utf16().chain(Some(0)).collect();
    let file_version=unsafe {
        (|| {
            let needed=GetFileVersionInfoSizeW(PCWSTR(wide.as_ptr()),None);
            if needed==0 || needed>512*1024{return None}
            let mut buf=vec![0u8;needed as usize];
            GetFileVersionInfoW(PCWSTR(wide.as_ptr()),None,needed,buf.as_mut_ptr().cast()).ok()?;
            let sub=[b'\\' as u16,0];
            let mut ptr=std::ptr::null_mut();let mut size=0;
            if !VerQueryValueW(buf.as_ptr().cast(),PCWSTR(sub.as_ptr()),&mut ptr,&mut size).as_bool() || ptr.is_null() || (size as usize)<std::mem::size_of::<VS_FIXEDFILEINFO>() {return None}
            let info=(ptr as *const VS_FIXEDFILEINFO).read_unaligned();
            (info.dwSignature==VS_FFI_SIGNATURE as u32).then_some((info.dwFileVersionMS,info.dwFileVersionLS))
        })()
    };
    Some(Revision { file_version, bytes: m.len(), modified: m.modified().ok()?, culture: language })
}
/// Arbitrary provider labels can include document names. They may be displayed in their
/// active native menu but only this conservative, exact static vocabulary may enter the cache.
pub(super) const HEADERS: &[&str] = &["file","edit","view","tools","window","help","format","insert","search","go",
    "файл","правка","редактирование","вид","сервис","инструменты","окно","справка","формат","вставка","поиск","переход"];
pub(super) const COMMANDS: &[&str] = &["new","open","save","save as","close","print","exit","quit","undo","redo","cut","copy","paste","delete",
    "select all","find","replace","find next","preferences","settings","zoom in","zoom out","fullscreen","full screen","about",
    "создать","открыть","сохранить","сохранить как","закрыть","печать","выход","отменить","повторить","вырезать","копировать",
    "вставить","удалить","выделить всё","выделить все","найти","заменить","найти далее","параметры","настройки","увеличить масштаб",
    "уменьшить масштаб","во весь экран","о программе"];
pub(super) fn allowed(label: &str, list:&[&str]) -> bool {
    let v=label.trim_end_matches('…').trim_end_matches("...").to_lowercase();
    list.contains(&v.as_str())
}
pub(super) fn read_children(label:&str)->bool {
    allowed(label,HEADERS) && !matches!(label.to_lowercase().as_str(),"window"|"окно")
}
fn static_label(s:&str)->bool { allowed(s,HEADERS) || allowed(s,COMMANDS) }
/// Only bounded conventional key tokens can be memoized. Never convert provider data to input.
fn static_binding(s: &str) -> bool {
    if s.is_empty() { return true; }
    if s.chars().count() > 40 { return false; }
    s.split(|c: char| matches!(c, '+' | ',' | ' ')).filter(|x| !x.is_empty()).all(|tok| {
        let low = tok.to_lowercase();
        tok.chars().count() == 1 || matches!(low.as_str(), "ctrl"|"control"|"shift"|"alt"|"win"|"del"|"delete"|"ins"|"insert"|"home"|"end"|"tab"|"enter"|"space"|"esc"|"escape"|"backspace"|"pgup"|"pgdn"|"left"|"right"|"up"|"down")
        || low.strip_prefix('f').and_then(|n| n.parse::<u8>().ok()).is_some_and(|n| (1..=24).contains(&n))
    })
}
pub(super) fn safe_hints(i:&Item)->bool { static_binding(&i.accelerator) && static_binding(&i.access) }
fn cacheable(items: &[Group]) -> bool {
    let safe = |i: &Item| static_label(&i.label) && static_binding(&i.accelerator) && static_binding(&i.access);
    items.iter().all(|g| safe(&g.item) && g.children.iter().all(safe))
}
#[derive(Default)]
pub(super) struct Memo(VecDeque<(Owner, Revision, Instant, Vec<Group>)>);
impl Memo {
    pub(super) fn get(&mut self, o: &Owner, v: &Revision, now: Instant) -> Option<Vec<Group>> {
        self.0.retain(|(owner, rev, t, rows)| now.saturating_duration_since(*t) < if rows.is_empty(){NEG_TTL}else{TTL}
            && (owner.hwnd != o.hwnd || (owner == o && rev == v)));
        self.0.iter().find(|(owner, rev, _, _)| owner == o && rev == v).map(|r| r.3.clone())
    }
    pub(super) fn put(&mut self, o: Owner, v: Revision, now: Instant, items: &[Group]) {
        self.0.retain(|e| e.0.hwnd != o.hwnd);
        if !cacheable(items) { return; }
        if self.0.len() == CAP { self.0.pop_front(); }
        self.0.push_back((o, v, now, items.to_vec()));
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn owner(n: i32)->Owner { Owner{hwnd:n as isize,pid:n as u32,path:"C:\\apps\\editor.exe".into()} }
    fn rev(n:i32)->Revision{ Revision{file_version:Some((1,0)),bytes:42,modified:SystemTime::UNIX_EPOCH,culture:culture(n)} }
    fn group(label:&str)->Vec<Group>{ vec![Group{item:Item{label:label.into(),..Default::default()}, children: vec![]}] }
    #[test] fn discovery_scope_and_expiry(){
        let mut m=Memo::default(); let t=Instant::now(); let o=owner(23); let v=rev(1049); let rows=group("Файл");
        m.put(o.clone(),v.clone(),t,&rows);
        assert_eq!(m.get(&o,&v,t),Some(rows.clone())); assert!(m.get(&o,&rev(1033),t).is_none());
        m.put(o.clone(),v.clone(),t,&rows);let mut changed=v.clone();changed.bytes+=1;assert!(m.get(&o,&changed,t).is_none());
        m.put(o.clone(),v.clone(),t,&rows);let mut other=o.clone();other.pid+=1;assert!(m.get(&other,&v,t).is_none());
        m.put(o.clone(),v.clone(),t,&rows);assert!(m.get(&o,&v,t+TTL).is_none());
        m.put(o.clone(),v.clone(),t,&[]);assert!(m.get(&o,&v,t+NEG_TTL).is_none());
        for i in 1..40 {m.put(owner(i),v.clone(),t,&rows)} assert_eq!(m.0.len(),CAP);
    }
    #[test] fn discovery_excludes_private_menu_values(){
        assert!(!read_children("Window"));assert!(!read_children("Окно"));assert!(!read_children("Recent files"));assert!(!allowed("secret.docx",COMMANDS));assert!(allowed("Сохранить как…",COMMANDS));
        let mut m=Memo::default();let o=owner(13);let v=rev(1049);let t=Instant::now();
        for row in [group("work report.docx"),group("Private project"), vec![Group { item:Item{label:"File".into(),..Default::default()},children:vec![Item{label:"Copy".into(),accelerator:"private account".into(),..Default::default()}]}]]{
            m.put(o.clone(),v.clone(),t,&row);assert!(m.get(&o,&v,t).is_none());
        }
        let item=Item{label:"Копировать".into(),accelerator:"Ctrl+C".into(),access:"Alt+К".into(),culture:Some(1049),can_activate:true};
        assert_eq!(item.hint(),"Ctrl+C · Alt+К");assert!(culture(0).is_none());assert!(clean_text("evil\nname",96).is_none());
    }
}
