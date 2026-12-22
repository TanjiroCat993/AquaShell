//! Scoped ownership of per-sender ShowBanner. Only the guard writes these DWORDs.
//! Exit/EOF restores them; a journal left by power loss is reconciled on the next launch.
use std::{
    collections::BTreeMap, fs::{self, File, OpenOptions}, io::{self, BufRead, Write},
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, process::CommandExt},
    path::{Path, PathBuf}, process::{Child, ChildStdin, Command, Stdio},
    sync::Mutex, time::{Duration, Instant}
};
use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_ITEMS, WIN32_ERROR},
    Storage::FileSystem::{MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH},
    System::Registry::*,
};
const SETTINGS: &str = r"Software\Microsoft\Windows\CurrentVersion\Notifications\Settings";
const JOURNAL: &str = "banners_backup.txt"; // existing header/rows: preserve legacy baselines
const LOCK: &str = "banners_guard.lock";
const GUARD_ARG: &str = "--native-banner-guard";
type Journal = BTreeMap<String, Option<u32>>;
fn folder() -> Option<PathBuf> { Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("AquaShell")) }
fn valid(s: &str) -> bool { !s.is_empty() && s.len() <= 2048 && !s.starts_with('#') && !s.contains('\\') && !s.contains('/') && !s.chars().any(char::is_control) }
fn own(s: &str) -> bool { s.to_ascii_lowercase().contains("aquashell") }
fn wide(s: &str) -> Vec<u16> { s.encode_utf16().chain([0]).collect() }
fn error(e: WIN32_ERROR) -> io::Error { io::Error::from_raw_os_error(e.0 as i32) }
fn missing(e: &io::Error) -> bool { e.kind() == io::ErrorKind::NotFound }
#[derive(Clone, Copy, PartialEq, Debug)] enum Value { NoKey, Absent, Other, Dword(u32) }
struct Key(HKEY);
impl Drop for Key { fn drop(&mut self) { unsafe { let _=RegCloseKey(self.0); } } }
struct Store<'a> { root: &'a str, dir: &'a Path }
impl Store<'_> {
    fn open(&self, sub: &str, access: REG_SAM_FLAGS) -> io::Result<Key> {
        let path=if sub.is_empty(){self.root.to_string()} else if valid(sub){format!("{}\\{}",self.root,sub)}else{return Err(io::Error::other("invalid sender key"))};
        let path=wide(&path); let mut h=HKEY::default();
        let r=unsafe{RegOpenKeyExW(HKEY_CURRENT_USER,PCWSTR(path.as_ptr()),None,access,&mut h)};
        if r.is_ok(){Ok(Key(h))}else{Err(error(r))}
    }
    fn list(&self) -> io::Result<Vec<String>> {
        let h=self.open("", KEY_ENUMERATE_SUB_KEYS)?; let mut out=Vec::new();
        for index in 0.. { let mut buf=[0u16;512]; let mut n=buf.len() as u32;
            let r=unsafe{RegEnumKeyExW(h.0,index,Some(PWSTR(buf.as_mut_ptr())),&mut n,None,None,None,None)};
            if r==ERROR_NO_MORE_ITEMS {break} if r.is_err(){return Err(error(r))}
            if let Ok(s)=String::from_utf16(&buf[..n as usize]) { if valid(&s) && !own(&s){out.push(s)} }
        } Ok(out)
    }
    fn read_key(h:&Key) -> io::Result<Value> {
        let mut ty=REG_VALUE_TYPE(0); let mut size=0;
        let r=unsafe{RegGetValueW(h.0,PCWSTR::null(),w!("ShowBanner"),RRF_RT_ANY,Some(&mut ty),None,Some(&mut size))};
        if r==ERROR_FILE_NOT_FOUND {return Ok(Value::Absent)} if r.is_err(){return Err(error(r))}
        if ty!=REG_DWORD || size!=4 {return Ok(Value::Other)}
        let mut data=0u32;
        let r=unsafe{RegGetValueW(h.0,PCWSTR::null(),w!("ShowBanner"),RRF_RT_REG_DWORD,None,Some((&mut data as *mut u32).cast()),Some(&mut size))};
        if r.is_err(){return Err(error(r))} Ok(Value::Dword(data))
    }
    fn current(&self, name:&str)->io::Result<Value>{
        match self.open(name, KEY_QUERY_VALUE) {Ok(k)=>Self::read_key(&k),Err(e) if missing(&e)=>Ok(Value::NoKey),Err(e)=>Err(e)}
    }
    // Never create a key, force-enable a sender, or overwrite a setting now different from ours.
    fn swap(&self, name:&str, expected:Value, next:Option<u32>)->io::Result<bool>{
        let k=match self.open(name,KEY_QUERY_VALUE|KEY_SET_VALUE){Ok(k)=>k,Err(e) if missing(&e)=>return Ok(false),Err(e)=>return Err(e)};
        if Self::read_key(&k)?!=expected {return Ok(false)}
        let result=unsafe{ match next {Some(n)=>RegSetValueExW(k.0,w!("ShowBanner"),None,REG_DWORD,Some(&n.to_le_bytes())),None=>RegDeleteValueW(k.0,w!("ShowBanner"))} };
        if result.is_ok() { Ok(true) } else if result==ERROR_FILE_NOT_FOUND { Ok(false) } else { Err(error(result)) }
    }
    fn load(&self)->io::Result<Journal>{
        let body=match fs::read_to_string(self.dir.join(JOURNAL)){Ok(t)=>t,Err(e) if missing(&e)=>return Ok(Journal::new()),Err(e)=>return Err(e)};
        if body.trim().is_empty(){return Err(io::Error::other("empty existing banner journal"))}
        let mut m=Journal::new();
        for line in body.lines().filter(|l| !l.is_empty() && !l.starts_with('#')){
            let (k,v)=line.rsplit_once('\t').ok_or_else(||io::Error::other("invalid banner journal"))?;
            if !valid(k) || own(k) {return Err(io::Error::other("unsafe journal key"))}
            let v=if v=="-"{None}else{Some(v.parse::<u32>().map_err(|_|io::Error::other("invalid banner value"))?)};
            let k=k.to_lowercase(); if m.insert(k,v).is_some(){return Err(io::Error::other("duplicate journal key"))}
        } Ok(m)
    }
    fn save(&self,m:&Journal)->io::Result<()> {
        let p=self.dir.join(JOURNAL);
        if m.is_empty(){return match fs::remove_file(p){Err(e) if missing(&e)=>Ok(()),r=>r}}
        let tmp=self.dir.join("banners_backup.next"); let mut out=File::create(&tmp)?;
        writeln!(out,"# AquaShell ShowBanner journal v2; previous DWORD or absent (-)")?;
        for(k,v)in m{writeln!(out,"{}\t{}",k,v.map(|n|n.to_string()).unwrap_or_else(||"-".into()))?}
        out.sync_all()?;drop(out);
        let wp=|s:&Path|s.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>(); let from=wp(&tmp);let to=wp(&p);
        unsafe{MoveFileExW(PCWSTR(from.as_ptr()), PCWSTR(to.as_ptr()), MOVEFILE_REPLACE_EXISTING|MOVEFILE_WRITE_THROUGH)}
          .map_err(|e|io::Error::other(e.to_string()))
    }
    fn hide(&self,keys:impl IntoIterator<Item=String>)->io::Result<()>{
        let mut m=self.load()?;let mut pending=Vec::new();
        for name in keys {
            if !valid(&name)||own(&name){continue}let key=name.to_lowercase();if m.contains_key(&key){continue}
            // A disabled, unsupported, missing or unreadable sender never becomes owned.
            let prev=match self.current(&name){Ok(Value::Absent)=>None,Ok(Value::Dword(n)) if n!=0=>Some(n),_=>continue};
            m.insert(key.clone(),prev);pending.push((key,prev));
        }
        if pending.is_empty(){return Ok(())}
        self.save(&m)?; // flush and atomically replace journal BEFORE any registry writes
        let mut skipped=false;
        for(k,v)in pending{
            if !matches!(self.swap(&k,v.map(Value::Dword).unwrap_or(Value::Absent),Some(0)),Ok(true)){
                // This was an intent, not an owned write (removed/reconfigured/read-only app).
                m.remove(&k);
                skipped=true;
            }
        }
        if skipped{self.save(&m)?;}
        Ok(())
    }
    fn restore(&self)->io::Result<()>{
        let mut m=self.load()?; if m.is_empty(){return Ok(())}
        let count=m.len();
        m.retain(|k,v|self.swap(k,Value::Dword(0),*v).is_err());
        let remaining=m.len();self.save(&m)?;
        if remaining!=0 { Err(io::Error::other(format!("{remaining} of {count} banner baselines pending"))) } else {Ok(())}
    }
}
fn lock(dir:&Path)->io::Result<File>{
    fs::create_dir_all(dir)?;let until=Instant::now()+Duration::from_secs(3);
    loop {match OpenOptions::new().read(true).write(true).create(true).truncate(false).share_mode(0).open(dir.join(LOCK)){
        Err(e) if e.raw_os_error()==Some(32) && Instant::now()<until=>std::thread::sleep(Duration::from_millis(40)),res=>return res}}
}
fn serve(s:&Store<'_>,input:impl BufRead)->io::Result<()>{
    let _owner=lock(s.dir)?; // real kernel file lock across sessions; no stale PID guesses
    s.restore()?; // recover legacy exit or last power loss even if listener access is denied
    let mut on=false;
    for line in input.lines(){let Ok(line)=line else{break};
        let result=if line=="+"{
            if on{continue} s.restore().and_then(|_|s.list()).and_then(|keys|s.hide(keys)).map(|()|{on=true;})
        }else if line=="-" {on=false;s.restore()}
        else if let Some(key)=line.strip_prefix("k\t"){if on&&valid(key){s.hide([key.to_string()])}else{Ok(())}}
        else{break};
        if let Err(e)=result{crate::log(&format!("native banner guard: operation incomplete: {e}"))}
    }
    s.restore() // includes parent crash (inherited pipe writer is not shared with other children)
}
pub(crate) fn guard_main(){
    if let Some(dir)=folder(){if let Err(e)=serve(&Store{root:SETTINGS,dir:&dir},io::stdin().lock()){
        crate::log(&format!("native banner guard: {e}"));}}
}
struct Controller{child:Child,pipe:ChildStdin,on:bool}
static CHILD: Mutex<Option<Controller>>=Mutex::new(None);
// Child only sees commands and validated sender IDs, never titles/bodies.
pub(super) fn start(){
    let Some(exe)=std::env::current_exe().ok() else{return};
    let cmd=Command::new(exe).arg(GUARD_ARG).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).creation_flags(0x0800_0000).spawn();
    match cmd{Ok(mut child)=>if let Some(pipe)=child.stdin.take(){*CHILD.lock().unwrap_or_else(|e|e.into_inner())=Some(Controller{child,pipe,on:false});},
    Err(e)=>crate::log(&format!("native banners left alone: cannot start recovery guard: {e}"))}
}
pub(super) fn should_replace(stopped:bool, enabled:bool, wants_hide:bool, listener:bool, renderer:bool)->bool {
    !stopped && enabled && wants_hide && listener && renderer
}
pub(super) fn sync(should_hide:impl FnOnce()->bool) {
    let mut g=CHILD.lock().unwrap_or_else(|e|e.into_inner());
    if let Some(c)=g.as_mut(){let on=should_hide();if c.on!=on{if c.pipe.write_all(if on{b"+\n"}else{b"-\n"}).is_ok(){c.on=on;}}}
}
pub(super) fn new_sender(name:&str){if !valid(name)||own(name){return}
    if let Some(c)=CHILD.lock().unwrap_or_else(|e|e.into_inner()).as_mut(){if c.on{let _=writeln!(c.pipe,"k\t{name}");}}
}
// A sender that already had native banners off is not promoted into a custom popup.
pub(super) fn permits_popup(name:&str)->bool{
    if !valid(name)||own(name){return true} let Some(dir)=folder()else{return true};let s=Store{root:SETTINGS,dir:&dir};
    if matches!(s.current(name),Ok(Value::Dword(0))) {s.load().is_ok_and(|j|j.get(&name.to_lowercase()).is_some_and(|old|*old!=Some(0)))} else {true}
}
pub(super) fn stop(){
    let guard=CHILD.lock().unwrap_or_else(|e|e.into_inner()).take();
    if let Some(Controller{mut child,pipe,..})=guard {drop(pipe);
        let until=Instant::now()+Duration::from_secs(4);
        while Instant::now()<until {match child.try_wait(){Ok(None)=>std::thread::sleep(Duration::from_millis(20)),_=>break}}
        // Don't kill it if Windows is slow: child can complete the owned restore after our exit.
    }
}


#[cfg(test)]
mod recovery_tests {
    use super::*;
    use std::{ffi::OsStr, sync::atomic::{AtomicU64,Ordering}};
    struct Fixture{root:String, dir:PathBuf}
    impl Fixture {
        fn new()->Self{
            static N:AtomicU64=AtomicU64::new(0);
            let name=format!("AquaBannerQA-{}-{}-{}",std::process::id(),std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(),N.fetch_add(1,Ordering::Relaxed));
            let f=Self{root:format!(r"Software\AquaBannerTests\{name}"),dir:std::env::temp_dir().join(name)};
            fs::create_dir(&f.dir).unwrap();f.create("",None);f
        }
        fn store(&self)->Store<'_>{Store{root:&self.root,dir:&self.dir}}
        fn create(&self,n:&str,v:Option<u32>){
            let path=wide(&if n.is_empty(){self.root.clone()}else{format!(r"{}\{}",self.root,n)});
            let mut k=HKEY::default();
            unsafe {let r=RegCreateKeyExW(HKEY_CURRENT_USER,PCWSTR(path.as_ptr()),None,PCWSTR::null(),REG_OPTION_NON_VOLATILE,KEY_READ|KEY_WRITE,None,&mut k,None);assert!(r.is_ok());}
            let k=Key(k);
            if let Some(v)=v{assert!(unsafe{RegSetValueExW(k.0,w!("ShowBanner"),None,REG_DWORD,Some(&v.to_le_bytes()))}.is_ok());}
        }
    }
    impl Drop for Fixture{
        fn drop(&mut self){
            assert!(self.root.starts_with(r"Software\AquaBannerTests\AquaBannerQA-"));
            let wp=wide(&self.root);unsafe{let _=RegDeleteTreeW(HKEY_CURRENT_USER,PCWSTR(wp.as_ptr()));}
            assert!(self.dir.parent()==Some(std::env::temp_dir().as_path()) && self.dir.file_name().and_then(OsStr::to_str).is_some_and(|n|n.starts_with("AquaBannerQA-")));
            let _=fs::remove_dir_all(&self.dir);
        }
    }
    #[test] fn only_suppress_with_listener_renderer_and_consent(){
        for n in 0..32u8 { assert_eq!(should_replace(n&1!=0,n&2!=0,n&4!=0,n&8!=0,n&16!=0),n==30); }
    }
    #[test] fn exact_restore_absent_enabled_and_already_off(){
        let f=Fixture::new();f.create("Enabled",Some(1));f.create("Default",None);f.create("Disabled",Some(0));f.create("MyAquaShell",Some(1));
        let s=f.store();s.hide(s.list().unwrap()).unwrap();
        assert_eq!(s.load().unwrap().len(),2);
        for n in ["Enabled","Default","Disabled"]{assert_eq!(s.current(n).unwrap(),Value::Dword(0));}
        assert_eq!(s.current("MyAquaShell").unwrap(),Value::Dword(1));s.restore().unwrap();
        assert_eq!(s.current("Enabled").unwrap(),Value::Dword(1));assert_eq!(s.current("Default").unwrap(),Value::Absent);
        assert_eq!(s.current("Disabled").unwrap(),Value::Dword(0));assert!(!f.dir.join(JOURNAL).exists());
    }
    #[test] fn never_recreates_or_overwrites_user_changes(){
        let f=Fixture::new();f.create("User",Some(1));f.create("Removed",Some(1));
        let s=f.store();s.hide(["User".into(),"Removed".into(),"Nonexistent".into()]).unwrap();f.create("User",Some(7));
        let wp=wide(&format!(r"{}\Removed",f.root));assert!(unsafe{RegDeleteTreeW(HKEY_CURRENT_USER,PCWSTR(wp.as_ptr()))}.is_ok());
        s.restore().unwrap();assert_eq!(s.current("User").unwrap(),Value::Dword(7));assert_eq!(s.current("Removed").unwrap(),Value::NoKey);
        assert_eq!(s.current("Nonexistent").unwrap(),Value::NoKey);
    }
    #[test] fn legacy_recovery_without_listener(){
        let f=Fixture::new();f.create("Sender",Some(0));fs::write(f.dir.join(JOURNAL),"# legacy\nSender\t-\n").unwrap();
        serve(&f.store(),io::Cursor::new(b"")).unwrap();assert_eq!(f.store().current("Sender").unwrap(),Value::Absent);
    }
    #[test] fn malformed_journal_does_not_change_any_setting(){
        let f=Fixture::new();f.create("Sender",Some(1));fs::write(f.dir.join(JOURNAL),"junk").unwrap();
        assert!(serve(&f.store(),io::Cursor::new(b"+\n")).is_err());assert_eq!(f.store().current("Sender").unwrap(),Value::Dword(1));
        assert_eq!(fs::read_to_string(f.dir.join(JOURNAL)).unwrap(),"junk");
    }
    #[test] fn kernel_pipe_eof_and_live_toggle_restore(){
        use std::{net::{TcpListener,TcpStream},io::BufReader,thread};
        let f=Fixture::new();f.create("TestApp",Some(1));
        let ep=TcpListener::bind(("127.0.0.1",0)).unwrap();let sock=TcpStream::connect(ep.local_addr().unwrap()).unwrap();
        let other=ep.accept().unwrap().0;
        thread::scope(|scope|{
            let h=scope.spawn(||serve(&f.store(),BufReader::new(other)));
            let wait=|v:Value|{let until=Instant::now()+Duration::from_secs(8);while f.store().current("TestApp").unwrap()!=v{assert!(Instant::now()<until);thread::sleep(Duration::from_millis(10));}};
            let mut sock=sock;writeln!(sock,"+").unwrap();wait(Value::Dword(0));writeln!(sock,"-").unwrap();wait(Value::Dword(1));
            writeln!(sock,"+").unwrap();wait(Value::Dword(0));drop(sock);h.join().unwrap().unwrap();wait(Value::Dword(1));
        });
    }
}
