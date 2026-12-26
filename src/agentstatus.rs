//! Local, opt-in status bus. Data only; no commands, networking, credentials or automatic hooks.
use std::{fs, io::{self, Read}, path::{Path, PathBuf}, os::windows::fs::MetadataExt};
use std::sync::{Mutex, atomic::{AtomicBool, Ordering}};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::{HWND, WPARAM, LPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

const MAGIC: &str = "AQUA_AGENT_STATUS_V1";
const MAX_FILE: u64 = 1024;
const MAX_RECORDS: usize = 64;
const MAX_SCAN: usize = 256;
const DETAIL_CHARS: usize = 64;
const DEFAULT_TTL: u64 = 120;
const MIN_TTL: u64 = 15;
const MAX_TTL: u64 = 600;
const DONE_TTL: u64 = 10;
const ROTATE_SECS: u64 = 6;
const REPARSE: u32 = 0x400;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Provider { Codex, Antigravity, Claude, OpenCode }
impl Provider {
    fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "codex" | "chatgpt" => Some(Self::Codex),
            "antigravity" | "gemini" => Some(Self::Antigravity),
            "claude" => Some(Self::Claude),
            "opencode" => Some(Self::OpenCode), _ => None,
        }
    }
    fn id(self) -> &'static str { match self { Self::Codex=>"codex", Self::Antigravity=>"antigravity", Self::Claude=>"claude", Self::OpenCode=>"opencode" } }
    pub fn name(self) -> &'static str { match self { Self::Codex=>"Codex / GPT", Self::Antigravity=>"Antigravity", Self::Claude=>"Claude", Self::OpenCode=>"OpenCode" } }
    pub fn glyph(self) -> &'static str { match self { Self::Codex=>"AI", Self::Antigravity=>"AG", Self::Claude=>"CL", Self::OpenCode=>"OC" } }
    pub fn accent(self) -> (f32,f32,f32) { match self { Self::Codex=>(0.28,0.84,0.75), Self::Antigravity=>(0.55,0.67,1.0), Self::Claude=>(0.851,0.467,0.341), Self::OpenCode=>(0.82,0.84,0.88) } }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Record { provider: Provider, session: String, working: bool, since: u64, updated: u64, ttl: u64, action: String }
#[derive(Clone, Debug, PartialEq)]
pub struct Activity { pub provider: Provider, pub working: bool, pub since: u64, pub until: Option<u64>, pub action: String, pub sessions: usize, pub total: usize }
impl Activity {
    pub fn elapsed_secs(&self) -> u64 { self.until.unwrap_or_else(now).saturating_sub(self.since) }
    pub fn from_claude(c: crate::claudeact::ClaudeActivity) -> Self {
        let unix = |t:SystemTime| t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        Self { provider:Provider::Claude, working:c.working, since:unix(c.since), until:c.until.map(unix), action:c.action, sessions:c.sessions, total:c.sessions.max(1) }
    }
}
fn now() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() }
fn valid_id(id: &str) -> bool { !id.is_empty() && id.len() <= 48 && id.bytes().all(|c| c.is_ascii_alphanumeric() || c==b'_' || c==b'-') }
fn is_hidden_control(c: char) -> bool {
    c.is_control() || matches!(c, '\u{061c}'|'\u{200b}'..='\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2060}'..='\u{206f}'|'\u{feff}')
}
fn sanitize(s:&str)->String {
    let v:String=s.chars().take(256).map(|c| if is_hidden_control(c)||c.is_whitespace(){' '}else{c}).collect();
    v.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(DETAIL_CHARS).collect()
}
impl Record {
    fn name(&self) -> String { format!("{}-{}.status",self.provider.id(),self.session) }
    fn valid(&self,t:u64)->bool {
        self.since<=self.updated && self.updated<=t && (MIN_TTL..=MAX_TTL).contains(&self.ttl)
            && t-self.updated < if self.working {self.ttl}else{DONE_TTL}
    }
    fn encode(&self)->String {
        format!("{MAGIC}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n",self.provider.id(),self.session,if self.working {"work"}else{"done"},self.since,self.updated,self.ttl,self.action)
    }
    fn decode(s:&str)->Option<Self> {
        let mut i=s.lines();
        if i.next()?!=MAGIC {return None}
        let provider=Provider::parse(i.next()?)?;
        let session=i.next()?.to_ascii_lowercase();
        if !valid_id(&session){return None}
        let working=match i.next()? {"work"=>true,"done"=>false,_=>return None};
        let since=i.next()?.parse().ok()?;
        let updated=i.next()?.parse().ok()?;
        let ttl=i.next()?.parse().ok()?;
        let action=sanitize(i.next()?);
        if i.next().is_some() || action.is_empty() {return None}
        Some(Self {provider,session,working,since,updated,ttl,action})
    }
}
fn enabled()->bool { crate::setting("island_agents").as_deref()==Some("1") }
fn base()->Option<PathBuf>{Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("AquaShell"))}
fn directory()->Option<PathBuf>{Some(base()?.join("agent-status-v1"))}
fn safe_dir(p:&Path)->bool { fs::symlink_metadata(p).is_ok_and(|m|m.is_dir()&&m.file_attributes()&REPARSE==0) }
fn safe_file(p:&Path)->bool { fs::symlink_metadata(p).is_ok_and(|m|m.is_file()&&m.file_attributes()&REPARSE==0&&m.len()<=MAX_FILE) }
// Verify directory's exact protected DACL: a single access-allowed ACE for the own SID.
// This is not a cryptographic identity check: local processes under the same account are trusted
// only to submit display text, not to trigger any work.
fn private_dir(p:&Path)->bool{
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{ERROR_SUCCESS,HLOCAL,LocalFree};
    use windows::Win32::Security::*;
    use windows::Win32::Security::Authorization::{GetNamedSecurityInfoW,ConvertStringSidToSidW,SE_FILE_OBJECT};
    use std::os::windows::ffi::OsStrExt;
    if !safe_dir(p){return false}
    let Some(sid_str)=crate::lockscreen::user_sid() else{return false};
    let path:Vec<u16>=p.as_os_str().encode_wide().chain(Some(0)).collect();
    let sid_utf16:Vec<u16>=sid_str.encode_utf16().chain(Some(0)).collect();
    unsafe{
        let mut dacl:*mut ACL=std::ptr::null_mut();
        let mut sd=PSECURITY_DESCRIPTOR::default();
        let code=GetNamedSecurityInfoW(PCWSTR(path.as_ptr()),SE_FILE_OBJECT,DACL_SECURITY_INFORMATION,None,None,Some(&mut dacl),None,&mut sd);
        let result=if code==ERROR_SUCCESS&&!dacl.is_null()&&(*dacl).AceCount==1 {
            let mut ctl=0u16;
            let mut rev=0u32;
            let mut ace=std::ptr::null_mut();
            if GetSecurityDescriptorControl(sd,&mut ctl,&mut rev).is_ok() && ctl&SE_DACL_PROTECTED.0!=0 &&
               GetAce(dacl,0,&mut ace).is_ok()&&!ace.is_null() {
                let allowed=&*(ace as *const ACCESS_ALLOWED_ACE);
                let mut sid=PSID::default();
                if allowed.Header.AceType==0 && allowed.Header.AceFlags&3==3 && allowed.Mask&0x1f01ff==0x1f01ff && ConvertStringSidToSidW(PCWSTR(sid_utf16.as_ptr()),&mut sid).is_ok(){
                    let actual=PSID((&allowed.SidStart as *const u32).cast_mut().cast());
                    let eq=EqualSid(actual,sid).is_ok();
                    let _=LocalFree(Some(HLOCAL(sid.0)));eq
                }else{false}
            }else{false}
        }else{false};
        if !sd.0.is_null(){let _=LocalFree(Some(HLOCAL(sd.0)));}
        result
    }
}
fn init_dir(d:PathBuf)->io::Result<PathBuf>{
    let b=d.parent().ok_or_else(||io::Error::other("no parent"))?;
    if !safe_dir(b){return Err(io::Error::other("unexpected AquaShell folder"))}
    let fresh=match fs::create_dir(&d) {Ok(())=>true,Err(e) if e.kind()==io::ErrorKind::AlreadyExists=>false,Err(e)=>return Err(e)};
    if !safe_dir(&d){return Err(io::Error::other("unexpected status folder"))}
    // Set permissions on new empty directory only; never recursively alter an existing directory.
    if fresh {
        crate::claudeact::restrict_to_user(d.to_str().ok_or_else(||io::Error::other("invalid folder"))?)
            .map_err(io::Error::other)?;
    }
    if !private_dir(&d){return Err(io::Error::other("status directory ACL is not private"))}
    Ok(d)
}
fn read_record(p:&Path)->Option<Record>{
    if !safe_file(p){return None}
    let mut s=String::new();
    fs::File::open(p).ok()?.take(MAX_FILE+1).read_to_string(&mut s).ok()?;
    if s.len() as u64>MAX_FILE{return None}
    let r=Record::decode(&s)?;
    if p.file_name()?.to_str()? != r.name() {return None}
    Some(r)
}
fn list(d:&Path,t:u64)->Vec<Record>{
    if !safe_dir(d){return vec![]}
    let mut out=Vec::new();
    if let Ok(entries)=fs::read_dir(d) {
        for e in entries.take(MAX_SCAN).flatten(){
            if out.len()>=MAX_RECORDS{break}
            if let Some(r)=read_record(&e.path()){if r.valid(t){out.push(r)}}
        }
    }
    out.sort_by(|a,b| (a.provider,&a.session).cmp(&(b.provider,&b.session)));
    out
}
#[derive(Debug)]
enum Operation { Set{action:String,ttl:u64}, Heartbeat, Complete, Clear }
fn parse(args:&[String])->Option<(Provider,String,Operation)>{
    let op=args.first()?.as_str();
    let provider=Provider::parse(args.get(1)?)?;
    let session=args.get(2)?.to_ascii_lowercase();
    if !valid_id(&session){return None}
    let operation=match (op,args.len()) {
        ("set",4|5)=>{
            let action=sanitize(&args[3]);if action.is_empty(){return None}
            let ttl=if args.len()==5{args[4].parse().ok()?}else{DEFAULT_TTL};
            if !(MIN_TTL..=MAX_TTL).contains(&ttl){return None}
            Operation::Set{action,ttl}
        },
        ("heartbeat",3)=>Operation::Heartbeat, ("complete",3)=>Operation::Complete, ("clear",3)=>Operation::Clear,_=>return None
    };
    Some((provider,session,operation))
}
fn apply(d:&Path, provider:Provider, session:String, op:Operation,t:u64)->io::Result<()> {
    if !safe_dir(d){return Err(io::Error::other("unsafe status folder"))}
    let path=d.join(format!("{}-{}.status",provider.id(),session));
    let old=read_record(&path).filter(|r|r.valid(t));
    if matches!(op,Operation::Clear) {
        return match fs::symlink_metadata(&path) {
            Err(e) if e.kind()==io::ErrorKind::NotFound=>Ok(()), Err(e)=>Err(e),
            Ok(_) if read_record(&path).is_some()=>fs::remove_file(path),
            Ok(_)=>Err(io::Error::other("unexpected status record")),
        };
    }
    let mut r=match op {
        Operation::Set{action,ttl}=>{
            // Bound status files; remove only known expired records, never arbitrary files.
            let mut count=0usize;
            if let Ok(entries)=fs::read_dir(d) {for e in entries.take(MAX_SCAN+1).flatten(){
                count+=1;
                if count>MAX_SCAN {return Err(io::Error::other("status directory full"))}
                if let Some(r)=read_record(&e.path()) {if !r.valid(t) && e.path()!=path {let _=fs::remove_file(e.path());}}
            }}
            if old.is_none() && list(d,t).len()>=MAX_RECORDS{return Err(io::Error::other("too many sessions"))}
            let since=old.filter(|r|r.working).map(|r|r.since).unwrap_or(t);
            Record{provider,session,working:true,since,updated:t,ttl,action}
        },
        Operation::Heartbeat|Operation::Complete=>{
            let mut r=old.ok_or_else(||io::Error::other("session not active"))?;
            if !r.working {return Ok(())}
            if matches!(op,Operation::Complete){r.working=false}
            r.updated=t;r
        },
        Operation::Clear=>unreachable!(),
    };
    // Refuse to replace an unexpected existing file (including a link).
    if fs::symlink_metadata(&path).is_ok() && read_record(&path).is_none(){return Err(io::Error::other("unexpected record"))}
    r.action=sanitize(&r.action);
    crate::atomic_file::replace(&path,r.encode().as_bytes())
}
/// CLI returns before singleton/windows setup. 0 success, 2 invalid args, 3 disabled, 4 I/O/not active.
pub fn cli(args:&[String])->Option<i32>{
    if args.first().map(String::as_str)!=Some("--agent-status"){return None}
    cli_at(args,enabled(),directory(),now())
}
fn cli_at(args:&[String],on:bool,dir:Option<PathBuf>,t:u64)->Option<i32>{
    if args.first().map(String::as_str)!=Some("--agent-status"){return None}
    let Some((p,s,op))=parse(&args[1..]) else {return Some(2)};
    // Clear is permitted even if disabled, but only for its own valid record.
    if !on && !matches!(op,Operation::Clear){return Some(3)}
    Some(match dir.ok_or_else(||io::Error::other("no LOCALAPPDATA")).and_then(init_dir).and_then(|d|apply(&d,p,s,op,t)){Ok(())=>0,Err(_)=>4})
}
// Local registered application marks, memory-only. Exact AUMIDs, never paths or URLs from hooks.
static MARKS:Mutex<Vec<(Provider,std::sync::Arc<crate::icons::Icon>)>>=Mutex::new(Vec::new());
fn registered_app(p:Provider)->Option<(&'static str,&'static str)>{
    match p {
        Provider::Codex=>Some(("OpenAI.Codex_2p2nqsd0c76g0!App","ChatGPT")),
        Provider::Antigravity=>Some(("electron.app.Antigravity","Antigravity")),
        Provider::Claude=>Some(("Claude_pzs8sxrjxfjjc!Claude","Claude")),
        Provider::OpenCode=>None,
    }
}
fn local_icon(p:Provider)->Option<crate::icons::Icon>{
    let (id,expected)=registered_app(p)?;
    let shell=format!("shell:AppsFolder\\{id}");
    let name=crate::icons::display_name(&shell);
    let known=name.eq_ignore_ascii_case(expected)||(p==Provider::Codex&&name.eq_ignore_ascii_case("Codex"));
    let acceptable=|ic:&crate::icons::Icon|ic.w==48&&ic.h==48&&ic.pixels.len()==48*48*4&&ic.pixels.chunks_exact(4).any(|px|px[3]>160);
    if known {
        if let Some(ic)=crate::icons::for_path_original(&shell,48).filter(acceptable){return Some(ic)}
    }
    if p==Provider::Antigravity {
        // Electron registered Shell entry need not provide an icon (verified on this PC).
        // Only standard install locations and matching app resource descriptions are eligible.
        let local=std::env::var_os("LOCALAPPDATA").map(|p|PathBuf::from(p).join("Programs"));
        let program_files=std::env::var_os("ProgramFiles").map(PathBuf::from);
        let program_files_x86=std::env::var_os("ProgramFiles(x86)").map(PathBuf::from);
        for root in [local,program_files,program_files_x86].into_iter().flatten(){
            for app in ["antigravity","Antigravity IDE"] {
                let f=root.join(app).join("Antigravity.exe");
                if fs::symlink_metadata(&f).is_ok_and(|m|m.is_file()&&m.file_attributes()&REPARSE==0){
                    if let Some(path)=f.to_str(){
                        if crate::icons::display_name(path).eq_ignore_ascii_case(expected){
                            if let Some(ic)=crate::icons::for_path_original(path,48).filter(acceptable){return Some(ic)}
                        }
                    }
                }
            }
        }
    } else if known {
        // Packaged application may expose its manifest logo but no native Shell thumbnail.
        return crate::icons::for_aumid(id,48).filter(acceptable)
    }
    None
}
pub fn icon(p:Provider)->Option<std::sync::Arc<crate::icons::Icon>>{
    MARKS.lock().ok()?.iter().find(|(k,_)|*k==p).map(|(_,i)|i.clone())
}
static STATE: Mutex<Vec<Activity>>=Mutex::new(Vec::new());
static RUN: AtomicBool=AtomicBool::new(false);
fn cards(records:&[Record])->Vec<Activity>{
    let mut result=Vec::new();
    for p in [Provider::Codex,Provider::Antigravity,Provider::Claude,Provider::OpenCode]{
        let v:Vec<_>=records.iter().filter(|r|r.provider==p).collect();
        let working=v.iter().filter(|r|r.working).count();
        for r in v {
            result.push(Activity{provider:p,working:r.working,since:r.since,until:(!r.working).then_some(r.updated),action:r.action.clone(),sessions:working,total:1});
        }
    }
    result
}
fn select(mut v:Vec<Activity>, legacy:Option<Activity>, t:u64)->Option<Activity>{
    if let Some(l)=legacy {
        // Explicit user-provided Claude status wins over automatic legacy Claude for its provider.
        if !v.iter().any(|a|a.provider==Provider::Claude){v.push(l)}
    }
    // Rotate providers deterministically, prioritize currently working over finished cards.
    if v.iter().any(|a|a.working){v.retain(|a|a.working)}
    v.sort_by_key(|a|a.provider);
    let len=v.len();
    let total=v.iter().map(|a|a.total.max(1)).sum();
    let mut selected=v.get((t/ROTATE_SECS) as usize%len.max(1))?.clone();
    selected.total=total;
    Some(selected)
}
pub fn snapshot(include_explicit:bool, legacy:Option<Activity>)->Option<Activity>{
    let v=if include_explicit{STATE.lock().map(|g|g.clone()).unwrap_or_default()}else{vec![]};
    select(v,legacy,now())
}
pub fn start(hub:HWND,msg:u32){
    if RUN.swap(true,Ordering::AcqRel){return}
    let h=hub.0 as isize;
    let r=std::thread::Builder::new().name("agent-status".into()).spawn(move||{
        use windows::Win32::System::Com::{CoInitializeEx,CoUninitialize,COINIT_APARTMENTTHREADED,COINIT_DISABLE_OLE1DDE};
        let com=unsafe{CoInitializeEx(None,COINIT_APARTMENTTHREADED|COINIT_DISABLE_OLE1DDE)}.is_ok();
        let mut previous_slot=0;
        let mut attempts=std::collections::BTreeMap::<Provider,u64>::new();
        while RUN.load(Ordering::Acquire){
            let t=now();
            let active=enabled();
            let v=if active {directory().filter(|d|private_dir(d)).map(|d|cards(&list(&d,t))).unwrap_or_default()}else{vec![]};
            let shown=!v.is_empty();
            let changed=STATE.lock().map(|mut g|{if *g==v{false}else{*g=v;true}}).unwrap_or(false);
            let rotated=t/ROTATE_SECS!=previous_slot;
            previous_slot=t/ROTATE_SECS;
            if changed || (shown&&rotated){
                unsafe{let _=PostMessageW(Some(HWND(h as *mut _)),msg,WPARAM(0),LPARAM(0));}
            }
            // Existing Shell helper may take time: do not run it on the island UI thread.
            // Query only providers currently displaying statuses, at most once per minute.
            if com {
                let mut providers:Vec<Provider>=STATE.lock().map(|g|g.iter().map(|a|a.provider).collect()).unwrap_or_default();
                if crate::setting("island_claude").as_deref()!=Some("0")&&crate::claudeact::snapshot().is_some(){providers.push(Provider::Claude)}
                providers.sort(); providers.dedup();
                for provider in providers {
                    if registered_app(provider).is_none() || icon(provider).is_some() || attempts.get(&provider).is_some_and(|last|t.saturating_sub(*last)<60){continue}
                    attempts.insert(provider,t);
                    if let Some(ic)=local_icon(provider){
                        if let Ok(mut m)=MARKS.lock(){m.push((provider,std::sync::Arc::new(ic)));}
                        unsafe{let _=PostMessageW(Some(HWND(h as *mut _)),msg,WPARAM(0),LPARAM(0));}
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(if active{1000}else{2000}));
        }
        if com {unsafe{CoUninitialize();}}
    });
    if r.is_err(){RUN.store(false,Ordering::Release)}
}
pub fn shutdown(){RUN.store(false,Ordering::Release);if let Ok(mut g)=STATE.lock(){g.clear()} if let Ok(mut m)=MARKS.lock(){m.clear()}}

#[cfg(test)]
pub fn set_for_test(v:Vec<Activity>){*STATE.lock().unwrap()=v;}


#[cfg(test)]
mod tests{
    use super::*;
    fn r(p:Provider,id:&str,working:bool,updated:u64)->Record{Record{provider:p,session:id.into(),working,since:10,updated,ttl:120,action:"Тест".into()}}
    fn args(s:&[&str])->Vec<String>{s.iter().map(|x|x.to_string()).collect()}
    // Machine-specific probe: query registered installed app marks, never export image data.
    #[test] #[ignore="requires these applications installed"]
    fn installed_marks_runtime(){
        use windows::Win32::System::Com::{CoInitializeEx,CoUninitialize,COINIT_APARTMENTTHREADED};
        let com=unsafe{CoInitializeEx(None,COINIT_APARTMENTTHREADED)}.is_ok();
        assert!(com);
        let mut missing=Vec::new();
        for p in [Provider::Codex,Provider::Antigravity,Provider::Claude]{
            if let Some(icon)=local_icon(p){
                assert_eq!((icon.w,icon.h),(48,48));assert!(icon.pixels.iter().any(|b|*b>0));
                println!("Runtime mark {:?}: {}x{}",p,icon.w,icon.h);
            }else{missing.push(p);}
        }
        unsafe{CoUninitialize();}
        assert!(missing.is_empty(),"Unable to read local marks: {missing:?}");
    }
    #[test]fn validates(){assert!(parse(&args(&["set","chatgpt","safe_1","готовлю проект","120"])).is_some());
        for v in [vec!["set","unknown","ok","x"],vec!["set","codex","../bad","x"],vec!["set","codex","ok","x","0"],vec!["set","codex","ok","\u{202e}\n"],vec!["complete","codex","ok","extra"]]{assert!(parse(&args(&v)).is_none(),"{v:?}")}
        assert_eq!(sanitize("А\n\u{202e}Б\tВ"),"А Б В");assert_eq!(sanitize(&"x".repeat(200)).len(),64);
    }
    #[test]fn decode_and_expiry(){let a=r(Provider::Codex,"session",true,20);assert_eq!(Record::decode(&a.encode()),Some(a.clone()));assert!(!a.valid(19));assert!(a.valid(139));assert!(!a.valid(140));
        let b=r(Provider::Claude,"a",false,20);assert!(b.valid(29));assert!(!b.valid(30));assert!(Record::decode(&(b.encode()+"extra\n")).is_none());
    }
    #[test]fn rotation_and_priority(){let records=[r(Provider::Codex,"a",true,20),r(Provider::Codex,"b",true,21),r(Provider::Antigravity,"m",true,22),r(Provider::Claude,"x",false,23)];
        let c=cards(&records);let a=select(c.clone(),None,0).unwrap();let b=select(c,None,12).unwrap();assert_eq!(a.provider,Provider::Codex);assert_eq!(a.sessions,2);assert_eq!(a.total,3);assert_eq!(b.provider,Provider::Antigravity);
    }
    #[test]fn cli_contract(){
        let base=std::env::temp_dir().join(format!("aqua-agent-cli-test-{}-{}",std::process::id(),now()));
        fs::create_dir(&base).unwrap();
        let d=base.join("agent-status-v1");
        let run=|a:&[&str],on:bool,t:u64|cli_at(&args(a),on,Some(d.clone()),t);
        assert_eq!(run(&["--unknown"],true,20),None);
        assert_eq!(run(&["--agent-status","set","codex","a","Работа","120"],false,20),Some(3));
        assert!(!d.exists());
        assert_eq!(run(&["--agent-status","set","codex","../x","Работа"],true,20),Some(2));
        assert_eq!(run(&["--agent-status","set","chatgpt","a","Работа","120"],true,20),Some(0));
        assert!(private_dir(&d));
        assert_eq!(run(&["--agent-status","heartbeat","codex","a"],true,21),Some(0));
        assert_eq!(list(&d,21)[0].updated,21);
        assert_eq!(run(&["--agent-status","complete","codex","a"],true,22),Some(0));
        assert!(!list(&d,22)[0].working);
        assert_eq!(run(&["--agent-status","clear","codex","a"],false,23),Some(0));
        assert_eq!(run(&["--agent-status","clear","codex","a"],false,24),Some(0));
        assert_eq!(run(&["--agent-status","heartbeat","codex","a"],true,25),Some(4));
        assert!(list(&d,25).is_empty());
        fs::remove_dir(&d).unwrap();fs::remove_dir(&base).unwrap();
    }
    #[test]fn independent_files(){
        let d=std::env::temp_dir().join(format!("aqua-agent-bus-test-{}-{}",std::process::id(),now()));
        fs::create_dir(&d).unwrap();
        let p=Provider::Codex;let q=Provider::OpenCode;
        apply(&d,p,"a".into(),Operation::Set{action:"One".into(),ttl:120},20).unwrap();
        apply(&d,q,"a".into(),Operation::Set{action:"Two".into(),ttl:120},20).unwrap();
        apply(&d,p,"a".into(),Operation::Heartbeat,25).unwrap();
        assert_eq!(list(&d,25).len(),2);
        apply(&d,p,"a".into(),Operation::Complete,30).unwrap();
        assert!(!list(&d,30).iter().find(|r|r.provider==p).unwrap().working);
        assert_eq!(list(&d,40).len(),1);
        apply(&d,q,"a".into(),Operation::Clear,40).unwrap();assert!(list(&d,40).is_empty());
        fs::remove_file(d.join("codex-a.status")).unwrap();fs::remove_dir(&d).unwrap();
    }
}
