//! Reversible Explorer theme and shortcut overrides. No resource/EXE changes.
use super::*;
use std::io::{self,Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SUCCESS};
use windows::Win32::Storage::FileSystem::{FILE_FLAGS_AND_ATTRIBUTES, SetFileAttributesW};

const HEADER: &str = "AQUA-ICONS-JOURNAL-2";
const LIMIT: usize = 96 * 1024 * 1024;
const FILE_LIMIT: usize = 2 * 1024 * 1024;
const ATTR_REPARSE: u32 = 0x400;
const ATTR_DIRECTORY: u32 = 0x10;
const ATTR_NORMAL: u32 = 0x80;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Scope { User, Machine, Shortcuts }
impl Scope {
    fn name(self) -> &'static str { match self { Self::User => "user", Self::Machine => "machine", Self::Shortcuts => "shortcuts" } }
    fn machine(self) -> bool { self == Self::Machine }
}
#[derive(Clone, Debug, PartialEq, Eq)]
enum Target {
    Reg(String, String),
    File(PathBuf),
    Attr(PathBuf),
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Snap { kind: u32, bytes: Vec<u8> }
type Value = Option<Snap>;
#[derive(Clone, Debug, PartialEq, Eq)]
struct Entry { target: Target, before: Value, after: Value, key_new: bool, unknown: bool }
struct Journal { file: PathBuf, scope: Scope, entries: Vec<Entry>, _lock: std::fs::File }
#[derive(Debug,PartialEq,Eq)]
enum Ownership{Original,Applied,External,Unrecoverable}
fn ownership(e:&Entry,current:&Value)->Ownership{
    if e.unknown{
        if *current==e.after || snap_str(current).zip(snap_str(&e.after)).is_some_and(|(x,y)|x.eq_ignore_ascii_case(&y)){
            return Ownership::Unrecoverable
        }
        return Ownership::External
    }
    if *current==e.before{Ownership::Original}
    else if *current==e.after{Ownership::Applied}
    else{Ownership::External}
}


fn hex(v: &[u8]) -> String {
    const A: &[u8] = b"0123456789abcdef";
    let mut s = String::with_capacity(v.len()*2);
    for b in v { s.push(A[(b>>4) as usize] as char); s.push(A[(b&15) as usize] as char); }
    s
}
fn unhex(s: &str) -> Result<Vec<u8>, String> {
    if s.len()%2 != 0 || s.len() > LIMIT { return Err("invalid journal hex length".into()); }
    s.as_bytes().chunks_exact(2).map(|p| {
        let digit=|b:u8| (b as char).to_digit(16).ok_or("invalid hex digit".to_owned());
        Ok(((digit(p[0])?<<4)|digit(p[1])?) as u8)
    }).collect()
}
fn hstr(s: &str)->String { hex(s.as_bytes()) }
fn uhstr(s: &str)->Result<String,String> { String::from_utf8(unhex(s)?).map_err(|_| "invalid journal UTF-8".into()) }
fn val(s: &Value)->String { s.as_ref().map(|x| format!("{}:{}",x.kind,hex(&x.bytes))).unwrap_or("-".into()) }
fn unval(s: &str)->Result<Value,String> {
    if s=="-" { return Ok(None); }
    let (a,b)=s.split_once(':').ok_or("invalid snapshot")?;
    let kind=a.parse::<u32>().map_err(|_| "invalid snapshot type")?;
    let bytes=unhex(b)?;
    if bytes.len()>FILE_LIMIT { return Err("snapshot too large".into()); }
    Ok(Some(Snap{kind,bytes}))
}
fn encode(entries: &[Entry], scope: Scope) -> Vec<u8> {
    let mut out=format!("{HEADER}|{}\n",scope.name());
    for e in entries {
        let (tag,a,b)=match &e.target {
            Target::Reg(k,n)=>("R",hstr(k),hstr(n)),
            Target::File(p)=>("F",hstr(&p.to_string_lossy()),String::new()),
            Target::Attr(p)=>("A",hstr(&p.to_string_lossy()),String::new()),
        };
        out.push_str(&format!("{tag}|{a}|{b}|{}|{}|{}\n",if e.unknown {"u"} else if e.key_new {"1"} else {"0"},val(&e.before),val(&e.after)));
    }
    out.into_bytes()
}
fn decode(bytes: &[u8], scope: Scope)->Result<Vec<Entry>,String> {
    if bytes.len()>LIMIT { return Err("icon journal too large".into()); }
    let txt=std::str::from_utf8(bytes).map_err(|_|"invalid journal UTF-8")?;
    if !txt.ends_with('\n') { return Err("incomplete icon journal".into()); }
    let mut lines=txt.lines();
    if lines.next()!=Some(format!("{HEADER}|{}",scope.name()).as_str()) { return Err("unknown icon journal version/scope".into()); }
    let mut result:Vec<Entry>=Vec::new();
    for line in lines {
        let f:Vec<_>=line.split('|').collect();
        if f.len()!=6 || !matches!(f[3],"0"|"1"|"u") || result.len()>=1024 {return Err("invalid icon journal record".into());}
        let a=uhstr(f[1])?;
        let target=match f[0] {
            "R"=>Target::Reg(a,uhstr(f[2])?),
            "F" if f[2].is_empty()=>Target::File(PathBuf::from(a)),
            "A" if f[2].is_empty()=>Target::Attr(PathBuf::from(a)),
            _=>return Err("unknown icon journal target".into()),
        };
        let entry=Entry{target,before:unval(f[4])?,after:unval(f[5])?,key_new:f[3]=="1",unknown:f[3]=="u"};
        if result.iter().any(|e|e.target==entry.target) {return Err("duplicate icon journal target".into());}
        result.push(entry);
    }
    Ok(result)
}
fn at_path(path:&Path)->Result<Option<std::fs::Metadata>,String>{
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.file_attributes()&ATTR_REPARSE!=0=>Err(format!("reparse point skipped: {}",path.display())),
        Ok(m)=>Ok(Some(m)),
        Err(e) if e.kind()==io::ErrorKind::NotFound=>Ok(None),
        Err(e)=>Err(format!("{}: {e}",path.display())),
    }
}
fn file_value(p:&Path)->Result<Value,String>{
    match at_path(p)? {
        None=>Ok(None),
        Some(m) if m.is_file() && m.len()<=FILE_LIMIT as u64=>{
            let bytes=std::fs::read(p).map_err(|e|format!("{}: {e}",p.display()))?;
            if bytes.len()>FILE_LIMIT{return Err("file changed while reading".into())}
            Ok(Some(Snap{kind:m.file_attributes(),bytes}))
        },
        _=>Err(format!("not a bounded regular file: {}",p.display()))
    }
}
fn attrs_value(p:&Path)->Result<Value,String>{
    Ok(at_path(p)?.filter(|m|m.is_dir()).map(|m|Snap{kind:m.file_attributes(),bytes:vec![]}))
}
fn attr(p:&Path, flags:u32)->Result<(),String> {
    let flags=flags & !ATTR_DIRECTORY;
    let flags=if flags&!ATTR_NORMAL==0 {ATTR_NORMAL} else {flags&!ATTR_NORMAL};
    // DIRECTORY is intrinsic; other stored flags are preserved.
    let p=wide(&p.to_string_lossy());
    unsafe { SetFileAttributesW(PCWSTR(p.as_ptr()),FILE_FLAGS_AND_ATTRIBUTES(flags)) }.map_err(|e|e.to_string())
}
fn key_read(machine:bool,key:&str) -> Result<Option<HKEY>,String> {
    let mut hk=HKEY::default();
    let w=wide(key);
    let status=unsafe{RegOpenKeyExW(root_of(machine),PCWSTR(w.as_ptr()),None,KEY_READ,&mut hk)};
    if status==ERROR_SUCCESS {Ok(Some(hk))}
    else if status==ERROR_FILE_NOT_FOUND || status==ERROR_PATH_NOT_FOUND {Ok(None)}
    else {Err(format!("registry read {key}: {:?}",status))}
}
fn reg_value(machine:bool,key:&str,name:&str) -> Result<Value,String> {
    let Some(hk)=key_read(machine,key)? else {return Ok(None)};
    let n=wide(name);
    let r=(|| {
        let mut ty=REG_VALUE_TYPE(0);
        let mut len=0u32;
        let s=unsafe{RegQueryValueExW(hk,PCWSTR(n.as_ptr()),None,Some(&mut ty),None,Some(&mut len))};
        if s==ERROR_FILE_NOT_FOUND {return Ok(None);}
        if s!=ERROR_SUCCESS || len as usize>FILE_LIMIT {return Err(format!("unknown registry state {key}/{name}: {:?}",s));}
        let mut bytes=vec![0;len as usize];
        let s=unsafe{RegQueryValueExW(hk,PCWSTR(n.as_ptr()),None,Some(&mut ty),Some(bytes.as_mut_ptr()),Some(&mut len))};
        if s!=ERROR_SUCCESS || len as usize>bytes.len() {return Err(format!("registry changed during read {key}/{name}"));}
        bytes.truncate(len as usize);
        Ok(Some(Snap{kind:ty.0,bytes}))
    })();
    unsafe{let _=RegCloseKey(hk);}
    r
}
fn reg_key_new(machine:bool,key:&str)->Result<bool,String>{
    match key_read(machine,key)? { None=>Ok(true), Some(h)=>{unsafe{let _=RegCloseKey(h);} Ok(false)} }
}
fn reg_set(machine:bool,key:&str,name:&str,value:&Value,key_new:bool)->Result<(),String>{
    if value.is_none() && reg_key_new(machine,key)? {return Ok(())}
    let hk=if value.is_some(){open_key(root_of(machine),key).ok_or_else(||format!("registry access denied {key}"))?}else{
        let mut h=HKEY::default(); let w=wide(key);
        let rc=unsafe{RegOpenKeyExW(root_of(machine),PCWSTR(w.as_ptr()),None,KEY_READ|KEY_SET_VALUE,&mut h)};
        if rc==ERROR_FILE_NOT_FOUND || rc==ERROR_PATH_NOT_FOUND{return Ok(())}
        if rc!=ERROR_SUCCESS{return Err(format!("registry access denied {key}"))} h
    };
    let n=wide(name);
    let ok=if let Some(v)=value {
        unsafe{RegSetValueExW(hk,PCWSTR(n.as_ptr()),None,REG_VALUE_TYPE(v.kind),Some(&v.bytes))}.is_ok()
    }else{delete_value(hk,name)};
    unsafe{let _=RegCloseKey(hk);}
    if !ok{return Err(format!("registry write {key}/{name} failed"))}
    if value.is_none() && key_new && key_empty(root_of(machine),key){let _=delete_key(root_of(machine),key);}
    Ok(())
}
fn str_snap(s:&str,ty:u32)->Value {
    Some(Snap{kind:ty,bytes:wide(s).iter().flat_map(|x|x.to_le_bytes()).collect()})
}
fn snap_str(v:&Value)->Option<String>{
    let s=v.as_ref()?;
    if s.kind!=REG_SZ.0 && s.kind!=REG_EXPAND_SZ.0 || s.bytes.len()%2!=0{return None}
    let u=s.bytes.chunks_exact(2).map(|b|u16::from_le_bytes([b[0],b[1]])).collect::<Vec<_>>();
    String::from_utf16(&u).ok().map(|s|s.trim_end_matches('\0').to_string())
}
fn reg_targets(scope:Scope)->Vec<Target>{
    let mut out=Vec::new();
    let mut push=|k:&str,n:&str|out.push(Target::Reg(k.into(),n.into()));
    match scope {
        Scope::Machine=>{
            for n in ["3","4","8"]{push(SHELL_ICONS,n);}
            for c in 'C'..='Z'{let t=drive_tracked(c);push(&t[2],"");}
        }
        Scope::User=>{
            for n in ["","empty","full"]{push(TRASH_ICON,n);}
            push(THIS_PC_ICON,"");
            for (_,clsid) in NAV_CLSIDS { for classes in [true,false] {let p=nav_tracked(classes,clsid);push(&p[1],"");} }
            for c in 'C'..='Z'{push(&user_drive_key(c),"");}
        }
        Scope::Shortcuts=>{}
    }
    out
}
fn folder_roots()->Vec<PathBuf>{
    USER_FOLDERS.iter().copied().chain(std::iter::once("user")).filter_map(known_folder).collect()
}
fn shortcuts_roots()->Vec<PathBuf>{
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{SHGetKnownFolderPath,FOLDERID_Programs,KF_FLAG_DEFAULT};
    let mut v=vec![];
    if let Some(p)=known_folder("desktop"){v.push(p);}
    unsafe {
        if let Ok(p)=SHGetKnownFolderPath(&FOLDERID_Programs,KF_FLAG_DEFAULT,None) {
            if let Ok(s)=p.to_string(){v.push(PathBuf::from(s));}
            CoTaskMemFree(Some(p.0 as *const std::ffi::c_void));
        }
    }
    if let Some(a)=std::env::var_os("APPDATA"){v.push(PathBuf::from(a).join(r"Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar"));}
    v
}
fn below_without_reparse(p:&Path,root:&Path)->bool{
    if !p.is_absolute() || p==root{return false}
    let Ok(relative)=p.strip_prefix(root) else{return false};
    if !relative.components().all(|c|matches!(c,std::path::Component::Normal(_))){return false}
    // Avoid every descendant reparse point. Root itself may be a redirected known folder.
    let mut cur=p;
    while cur!=root{
        match at_path(cur) {Ok(_)=>{},Err(_)=>return false}
        let Some(parent)=cur.parent() else{return false}; cur=parent;
    }
    true
}
/// Only immediate children of the user's real desktop. Never chase directory
/// links, public Desktop, or arbitrary deeper trees. Missing paths are accepted
/// for harmless restoration of records whose folders were later deleted.
fn desktop_child_path(root:&Path, dir:&Path)->bool{
    root.is_absolute() && dir.parent()==Some(root) &&
        dir.file_name().is_some() && dir.strip_prefix(root).ok().is_some_and(|p|{
            p.components().count()==1 && p.components().all(|c|matches!(c,std::path::Component::Normal(_)))
        })
}
fn desktop_root_attrs_valid(root:&Path,attrs:Option<u32>)->bool{
    root.is_absolute() && !root.to_string_lossy().starts_with(r"\\") &&
        attrs.is_some_and(|a|a&ATTR_DIRECTORY!=0 && a&ATTR_REPARSE==0)
}
fn desktop_root_available(root:&Path)->bool{
    desktop_root_attrs_valid(root,at_path(root).ok().flatten().map(|m|m.file_attributes()))
}
fn allowed_desktop_dir(dir:&Path)->bool{
    known_folder("desktop").is_some_and(|root|{
        desktop_root_available(&root) && desktop_child_path(&root,dir)
            && match at_path(dir){Ok(None)=>true,Ok(Some(m))=>m.is_dir(),Err(_)=>false}

    })
}
/// Do not theme arbitrary folders that already have customized icon metadata;
/// unsupported encoding is also a reason to leave the directory untouched.
fn desktop_folder_ini(old:&Value,resource:&str)->Option<Vec<u8>>{
    let (enc,text)=match old{
        None=>(IniEnc::Utf16Le,String::new()),
        Some(v)=>decode_ini(&v.bytes)?,
    };
    if text.lines().any(is_icon_key){return None}
    let (next,_)=ini_apply(&text,resource);
    encode_ini(enc,&next)
}
fn allowed(scope:Scope,t:&Target)->bool{
    if let Target::File(p)|Target::Attr(p)=t{if p.to_str().is_none(){return false}}
    match t {
        Target::Reg(k,n)=>reg_targets(scope).iter().any(|v|match v {Target::Reg(w,m)=>w.eq_ignore_ascii_case(k)&&m.eq_ignore_ascii_case(n),_=>false}),
        Target::File(p) if scope==Scope::User=>at_path(p).is_ok() &&
            (folder_roots().iter().any(|root|root.join("desktop.ini")==*p) ||
                p.file_name().is_some_and(|n|n=="desktop.ini") && p.parent().is_some_and(allowed_desktop_dir)),
        Target::Attr(p) if scope==Scope::User=>at_path(p).is_ok() && (folder_roots().contains(p) || allowed_desktop_dir(p)),
        Target::File(p) if scope==Scope::Shortcuts=>p.extension().and_then(|x|x.to_str()).is_some_and(|x|x.eq_ignore_ascii_case("lnk")) && shortcuts_roots().iter().any(|root|below_without_reparse(p,root)),
        _=>false,
    }
}
fn get(scope:Scope,t:&Target)->Result<Value,String>{
    match t {Target::Reg(k,n)=>reg_value(scope.machine(),k,n),Target::File(p)=>file_value(p),Target::Attr(p)=>attrs_value(p)}
}
// ReplaceFile preserves DACL, creation time, short name and other file metadata
// for existing files, rather than replacing an existing ACL with a temp file's ACL.
fn replace_contents(p:&Path,bytes:&[u8],exists:bool)->Result<(),String>{
    if !exists{return crate::atomic_file::replace(p,bytes).map_err(|e|e.to_string())}
    use windows::Win32::Storage::FileSystem::{ReplaceFileW,REPLACE_FILE_FLAGS};
    use std::sync::atomic::{AtomicU64,Ordering};
    static NEXT:AtomicU64=AtomicU64::new(0);
    let (temp,mut f)=loop{
        let mut name=p.as_os_str().to_owned();
        name.push(format!(".aqua-icon-{}-{}.tmp",std::process::id(),NEXT.fetch_add(1,Ordering::Relaxed)));
        let temp=PathBuf::from(name);
        match std::fs::OpenOptions::new().write(true).create_new(true).share_mode(0).open(&temp){
            Ok(f)=>break(temp,f),Err(e) if e.kind()==io::ErrorKind::AlreadyExists=>continue,Err(e)=>return Err(e.to_string())
        }
    };
    let written=f.write_all(bytes).and_then(|_|f.sync_all());drop(f);
    let result=written.map_err(|e|e.to_string()).and_then(|_|{
        if !at_path(p)?.is_some_and(|m|m.is_file()){return Err("target changed before replacement".into())}
        let a=wide(&p.to_string_lossy());let b=wide(&temp.to_string_lossy());
        unsafe{ReplaceFileW(PCWSTR(a.as_ptr()),PCWSTR(b.as_ptr()),PCWSTR::null(),REPLACE_FILE_FLAGS(0),None,None)}.map_err(|e|e.to_string())
    });
    if result.is_err(){let _=std::fs::remove_file(temp);}
    result
}
fn set(scope:Scope,t:&Target,v:&Value,key_new:bool)->Result<(),String>{
    match t {
        Target::Reg(k,n)=>reg_set(scope.machine(),k,n,v,key_new),
        Target::Attr(p)=>if let Some(v)=v{attr(p,v.kind)}else{Ok(())},
        Target::File(p)=>{
            let old=file_value(p)?;
            if old==*v {return Ok(())}
            if let Some(o)=&old{if o.kind&ATTR_READONLY!=0{attr(p,o.kind&!ATTR_READONLY)?;}}
            let r=if let Some(v)=v{
                replace_contents(p,&v.bytes,old.is_some()).and_then(|_|attr(p,v.kind))
            } else {
                match std::fs::remove_file(p){Ok(())=>Ok(()),Err(e) if e.kind()==io::ErrorKind::NotFound=>Ok(()),Err(e)=>Err(e.to_string())}
            };
            if r.is_err(){if let Some(o)=old{let _=attr(p,o.kind);}}
            r
        }
    }
}
fn safe_icon_ref(p:&Path)->Option<String>{
    if !p.is_absolute() || p.to_string_lossy().starts_with(r"\\") || p.extension().and_then(|x|x.to_str())?.to_ascii_lowercase()!="ico" {return None}
    let m=at_path(p).ok()??;
    if !m.is_file() || m.len()>FILE_LIMIT as u64{return None}
    Some(format!("{},0",p.display()))
}
fn pack_refs(packs:&[Pack])->Vec<String>{
    packs.iter().flat_map(|p|p.system.values().filter_map(|x|safe_icon_ref(x))).collect()
}
fn in_refs(s:&str,refs:&[String])->bool{refs.iter().any(|x|x.eq_ignore_ascii_case(s))}
fn cache_ref(s:&str,data:&Path)->bool{
    let Some((file,_))=s.rsplit_once(',')else{return false};
    let p=Path::new(file.trim_matches('"'));
    p.is_absolute()&&p.starts_with(data.join("system-icon-cache"))
}
fn ini_ref(v:&Value)->Option<String>{
    let (_,t)=decode_ini(&v.as_ref()?.bytes)?;
    let lines=split_ini(&t);
    let (h,e)=section_bounds(&lines)?;
    for line in &lines[h+1..e]{
        if let Some((k,x))=line.split_once('='){if k.trim().eq_ignore_ascii_case("IconResource"){return Some(x.trim().to_owned())}}
    } None
}
fn legacy_value(lines:&[String],scope:Scope,k:&str,n:&str)->Result<Option<Value>,String>{
    let pre=format!("{}|{}|{}|",hive_name(scope.machine()),k,n);
    let matches=lines.iter().filter(|l|l.starts_with(&pre)).collect::<Vec<_>>();
    if matches.len()>1{return Err(format!("duplicate legacy backup {k}/{n}"))}
    let Some(line)=matches.first() else{return Ok(None)};
    let rest=&line[pre.len()..];
    if rest=="нет"{
        // Old format sometimes collapsed unknown/error to missing. Accept missing only if the parent
        // was positively recorded as absent. Otherwise refuse to invent an original.
        if backup_key_existed(lines,scope.machine(),k)==Some(false){return Ok(Some(None))}
        return Err(format!("legacy backup cannot distinguish missing value: {k}/{n}"))
    }
    let (ty,s)=rest.split_once('|').ok_or("malformed legacy registry record")?;
    let kind=match ty{"SZ"=>REG_SZ.0,"EXPAND"=>REG_EXPAND_SZ.0,_=>return Err("unknown legacy registry type".into())};
    Ok(Some(str_snap(s,kind)))
}
fn migrate(scope:Scope,data:&Path,packs:&[Pack])->Result<Vec<Entry>,String>{
    if scope==Scope::Shortcuts{
        let mut files=vec![];
        for root in shortcuts_roots(){shortcut_files(&root,0,&mut files);}
        files.sort();files.dedup();
        let mut unknowns=vec![];
        for p in files{
            let target=Target::File(p.clone());
            if !allowed(scope,&target){continue}
            if crate::icons::link_info(&p.to_string_lossy()).and_then(|(_,icon)|icon).is_some_and(|(path,idx)|cache_ref(&format!("{path},{idx}"),data)){
                let after=get(scope,&target)?;
                if after.is_some(){unknowns.push(Entry{target,before:None,after,key_new:false,unknown:true});}
            }
        }
        return Ok(unknowns)
    }
    let path=backup_path(data);
    if at_path(&path)?.is_some_and(|m|!m.is_file() || m.len()>LIMIT as u64){return Err("invalid or oversized legacy backup".into())}
    let txt=match std::fs::read_to_string(&path){Ok(t)=>t,Err(e) if e.kind()==io::ErrorKind::NotFound=>String::new(),Err(e)=>return Err(format!("legacy backup unreadable: {e}"))};
    if txt.len()>LIMIT {return Err("legacy backup too large".into())}
    let lines=txt.lines().filter(|l|!l.is_empty()&&!l.starts_with('#')).map(str::to_string).collect::<Vec<_>>();
    let refs=pack_refs(packs);
    let mut entries=vec![];
    for target in reg_targets(scope){
        let after=get(scope,&target)?;
        let Some(cur)=snap_str(&after) else{continue};
        let generated=cache_ref(&cur,data);
        if !in_refs(&cur,&refs)&&!generated{continue}
        let Target::Reg(k,n)=&target else{unreachable!()};
        if generated{
            entries.push(Entry{target,before:None,after,key_new:false,unknown:true});
            continue;
        }
        let before=match legacy_value(&lines,scope,k,n){
            Ok(Some(v))=>v,
            err=>{
                crate::log(&format!("icons: legacy original not recoverable for {k}/{n}: {:?}",err));
                entries.push(Entry{target,before:None,after,key_new:false,unknown:true});
                continue;
            }
        };
        if before!=after {
            let key_new=backup_key_existed(&lines,scope.machine(),k)==Some(false);
            entries.push(Entry{target,before,after,key_new,unknown:false});
        }
    }
    if scope==Scope::User {
        for key in USER_FOLDERS.iter().copied().chain(std::iter::once("user")){
            let Some(dir)=known_folder(key) else{continue};
            let target=Target::File(dir.join("desktop.ini"));
            let after=get(scope,&target)?;
            let Some(reference)=ini_ref(&after)else{continue};
            if cache_ref(&reference,data){
                entries.push(Entry{target,before:None,after,key_new:false,unknown:true});
                continue;
            }
            if !in_refs(&reference,&refs){continue}
            let pre=format!("INI|{key}|");
            let found=lines.iter().filter(|x|x.starts_with(&pre)).collect::<Vec<_>>();
            if found.len()!=1{return Err(format!("missing or duplicate original legacy folder {key}; preserved"))}
            let line=found[0];
            let f=line.split('|').collect::<Vec<_>>();
            if f.len()<6 || unesc(f[2])!=dir.to_string_lossy() || !matches!(f[3],"0"|"1"|"u") || !matches!(f[5],"0"|"1"){return Err(format!("invalid legacy folder path/record: {key}"))}
            let (existed,saved)=parse_ini_entry(line).ok_or("invalid legacy folder backup")?;
            if saved.items.iter().any(|(_,l)|!is_icon_key(l)){return Err("legacy backup contains non-icon lines".into())}
            let s=after.as_ref().ok_or("legacy desktop.ini disappeared")?;
            let (enc,text)=decode_ini(&s.bytes).ok_or("legacy desktop.ini encoding unknown")?;
            if enc.name()!=f[4]{return Err(format!("legacy ini encoding changed: {key}"))}
            let original=ini_restore(&text,&saved);
            let before=if !existed&&original.trim().is_empty(){None}else{Some(Snap{kind:s.kind,bytes:encode_ini(enc,&original).ok_or("cannot reconstruct legacy ini")?})};
            if before!=after{entries.push(Entry{target,before,after,key_new:false,unknown:false});}
        }
    }
    Ok(entries)
}
impl Journal {
    fn open(scope:Scope,data:&Path,packs:&[Pack])->Result<Self,String>{
        std::fs::create_dir_all(data).map_err(|e|e.to_string())?;
        if !at_path(data)?.is_some_and(|m|m.is_dir()){return Err("icon journal directory must not be redirected".into())}
        let file=data.join(format!("icons_journal_v2_{}.txt",scope.name()));
        let lock_path=data.join(format!("icons_journal_v2_{}.lock",scope.name()));
        if at_path(&lock_path)?.is_some_and(|m|!m.is_file()){return Err("invalid icon journal lock".into())}
        if at_path(&file)?.is_some_and(|m|!m.is_file()||m.len()>LIMIT as u64){return Err("invalid or oversized icon journal".into())}
        let mut lock=None;
        for _ in 0..100 {
            match std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).share_mode(0).open(&lock_path){
                Ok(f)=>{lock=Some(f);break}
                Err(e) if e.raw_os_error()==Some(32)=>std::thread::sleep(std::time::Duration::from_millis(100)),
                Err(e)=>return Err(format!("icon journal lock: {e}")),
            }
        }
        let lock=lock.ok_or("icon journal is busy; try again")?;
        let (entries,fresh)=match std::fs::read(&file){
            Ok(bytes)=>(decode(&bytes,scope)?,false),
            Err(e) if e.kind()==io::ErrorKind::NotFound=>(migrate(scope,data,packs)?,true),
            Err(e)=>return Err(format!("icon journal unreadable: {e}"))
        };
        let j=Self{file,scope,entries,_lock:lock};
        j.validate()?;
        if fresh {j.save()?;}
        Ok(j)
    }
    fn validate(&self)->Result<(),String>{
        for e in &self.entries {
            if !allowed(self.scope,&e.target){return Err(format!("journal target no longer within permitted location: {:?}",e.target))}
            if !e.unknown && e.before==e.after {return Err("invalid unchanged journal record".into())}
            if e.unknown && e.after.is_none() {return Err("invalid unresolved legacy record".into())}
        }
        Ok(())
    }
    fn save(&self)->Result<(),String>{
        let bytes=encode(&self.entries,self.scope);
        if bytes.len()>LIMIT{return Err("icon journal exceeded size limit".into())}
        crate::atomic_file::replace(&self.file,&bytes).map_err(|e|format!("persist icon journal: {e}"))
    }
    fn plan(&self,target:Target,after:Value)->Result<Option<Entry>,String>{
        if !allowed(self.scope,&target){return Err("target not allowed".into())}
        if self.entries.iter().any(|e|e.unknown&&e.target==target){return Ok(None)}
        let before=get(self.scope,&target)?;
        if before==after{return Ok(None)}
        let key_new=if let Target::Reg(k,_)=&target{reg_key_new(self.scope.machine(),k)?}else{false};
        Ok(Some(Entry{target,before,after,key_new,unknown:false}))
    }
    fn commit(&mut self, entries:Vec<Entry>)->Result<(),String>{
        if self.entries.iter().any(|e|!e.unknown){return Err("restore previous icon theme before applying next".into())}
        let start=self.entries.len();
        self.entries.extend(entries);
        self.validate()?;
        self.save()?; // durable pre-image of EVERY change before first external write
        for i in start..self.entries.len(){
            let e=&self.entries[i];
            let result=(|| {
                if get(self.scope,&e.target)?!=e.before{return Err(format!("target changed since planning: {:?}",e.target))}
                set(self.scope,&e.target,&e.after,e.key_new)?;
                if get(self.scope,&e.target)?!=e.after{return Err(format!("post-write verification failed: {:?}",e.target))}
                Ok(())
            })();
            if let Err(err)=result{
                let recover=self.restore();
                return Err(format!("{err}; rollback: {:?}",recover));
            }
        }
        Ok(())
    }
    fn restore(&mut self)->Result<(),String>{
        let mut keep=vec![];
        let mut errors=vec![];
        for e in self.entries.clone().into_iter().rev(){
            let action=(||{
                let current=get(self.scope,&e.target)?;
                match ownership(&e,&current) {
                    Ownership::Unrecoverable=>return Err(format!("unknown original legacy icon; left untouched: {:?}",e.target)),
                    Ownership::Original=>{
                        if e.key_new && current.is_none(){if let Target::Reg(k,_)=&e.target{
                            if key_empty(root_of(self.scope.machine()),k){let _=delete_key(root_of(self.scope.machine()),k);}
                        }}
                        return Ok(())
                    },
                    Ownership::Applied=>{
                        set(self.scope,&e.target,&e.before,e.key_new)?;
                        if get(self.scope,&e.target)?!=e.before{return Err(format!("restore verification failed: {:?}",e.target))}
                        return Ok(())
                    },
                    Ownership::External if e.unknown=>{
                        if let Target::File(p)=&e.target{
                            let data=self.file.parent().ok_or("missing icon journal directory")?;
                            let managed=if self.scope==Scope::Shortcuts{
                                crate::icons::link_info(&p.to_string_lossy()).and_then(|(_,i)|i).is_some_and(|(path,idx)|cache_ref(&format!("{path},{idx}"),data))
                            }else{ini_ref(&current).is_some_and(|v|cache_ref(&v,data))};
                            if managed{return Err(format!("unknown original icon still in use: {}",p.display()))}
                        }
                        return Ok(())
                    },
                    Ownership::External=>{}
                }
                // Compare exact content separately for the journalled read-only/hidden attribute transition.
                if let Target::File(p)=&e.target{
                    if let (Some(c),Some(b))=(&current,&e.before){
                        if c.bytes==b.bytes && c.kind==(b.kind&!ATTR_READONLY) && b.kind&ATTR_READONLY!=0 {
                            return attr(p,b.kind)
                        }
                    }
                    if let (Some(c),Some(a))=(&current,&e.after){
                        if c.bytes==a.bytes {
                            let old=e.before.clone().map(|mut v|{let external=c.kind^a.kind;v.kind=(v.kind&!external)|(c.kind&external);v});
                            set(self.scope,&e.target,&old,e.key_new)?;
                            if get(self.scope,&e.target)?!=old{return Err(format!("restore verification failed: {:?}",e.target))}
                            return Ok(());
                        }
                    }
                    // If the file was edited, never overwrite its new non-icon fields. A changed
                    // icon is an external edit and is preserved; if our icon remains, fail closed.
                    if self.scope==Scope::User {
                        if ini_ref(&current)==ini_ref(&e.after) && ini_ref(&current).is_some(){
                            return Err(format!("edited desktop.ini still references AquaShell: {}",p.display()))
                        }
                    } else if current.is_some() {
                        let (_,icon)=crate::icons::link_info(&p.to_string_lossy()).ok_or_else(||format!("edited shortcut cannot be read safely: {}",p.display()))?;
                        if icon.as_ref().is_some_and(|(path,_)|path.to_ascii_lowercase().contains(r"\aquashell\system-icon-cache\")){
                            return Err(format!("edited shortcut still references AquaShell: {}",p.display()))
                        }
                    }
                }
                // Registry/attributes/custom shortcut changed by owner after apply: relinquish, do not overwrite.
                crate::log(&format!("icons: preserving external change {:?}",e.target));
                Ok(())
            })();
            if let Err(err)=action{errors.push(err);keep.push(e);}
        }
        keep.reverse();
        self.entries=keep;
        self.save()?;
        if errors.is_empty(){Ok(())}else{Err(errors.join("; "))}
    }
}

fn plan_add(j:&Journal,entries:&mut Vec<Entry>,t:Target,v:Value)->Result<(),String>{
    if entries.iter().any(|e|e.target==t){return Err("duplicate planned target".into())}
    if let Some(e)=j.plan(t,v)?{
        let size=|record:&Entry|record.before.as_ref().map_or(0,|v|v.bytes.len())+record.after.as_ref().map_or(0,|v|v.bytes.len());
        let total=entries.iter().map(size).sum::<usize>()+j.entries.iter().map(size).sum::<usize>()+size(&e);
        if total>LIMIT/3{return Err("too many icon snapshots; no changes committed".into())}
        entries.push(e);
    }
    Ok(())
}
fn reg_add(j:&Journal,entries:&mut Vec<Entry>,key:&str,name:&str,p:Option<&PathBuf>)->Result<(),String>{
    if let Some(p)=p {let v=safe_icon_ref(p).ok_or("icon not a local .ico file")?;plan_add(j,entries,Target::Reg(key.into(),name.into()),str_snap(&v,REG_SZ.0))?;}
    Ok(())
}
fn apply_pack(scope:Scope,pack:&Pack,data:&Path,packs:&[Pack])->Result<(),String>{
    let mut j=Journal::open(scope,data,packs)?;
    let recovery=j.restore();
    if pack.restore || pack.system.is_empty(){return recovery}
    if recovery.is_err() && j.entries.iter().any(|e|!e.unknown){return recovery}
    // Unknown older drive icons are left untouched while all recoverable targets work normally.
    let mut out=vec![];
    match scope {
        Scope::Machine=>{
            for (name,k) in [("3","folder"),("4","folder_open"),("8","drive")] {
                reg_add(&j,&mut out,SHELL_ICONS,name,pack.system.get(k))?;
            }
            // Only mounted drives plus a generic drive icon; never overwrite a virtual Google Drive.
            for c in 'C'..='Z' {
                if c!=system_letter() && (!letter_mounted(c)||is_google_drive(c)){continue}
                let p=pack.system.get(if c==system_letter(){"drive_system"}else{"drive"});
                reg_add(&j,&mut out,&drive_tracked(c)[2],"",p)?;
            }
        }
        Scope::User=>{
            for (n,k) in [("","trash_empty"),("empty","trash_empty"),("full","trash_full")] {
                reg_add(&j,&mut out,TRASH_ICON,n,pack.system.get(k))?;
            }
            reg_add(&j,&mut out,THIS_PC_ICON,"",pack.system.get("this_pc"))?;
            for (key,clsid) in NAV_CLSIDS {
                for classes in [true,false] {
                    reg_add(&j,&mut out,&nav_tracked(classes,clsid)[1],"",pack.system.get(key))?;
                }
            }
            for key in USER_FOLDERS.iter().copied().chain(std::iter::once("user")){
                let Some(ico)=pack.system.get(key) else{continue};
                let Some(dir)=known_folder(key) else{continue};
                let Some(folder)=attrs_value(&dir)? else{continue};
                let file=dir.join("desktop.ini");
                let old=file_value(&file)?;
                let (enc,text)=match &old {
                    Some(v)=>decode_ini(&v.bytes).ok_or("unknown desktop.ini encoding; preserved")?,
                    None=>(IniEnc::Utf16Le,String::new())
                };
                let (text,_)=ini_apply(&text,&safe_icon_ref(ico).ok_or("invalid folder icon")?);
                let bytes=encode_ini(enc,&text).ok_or("path cannot be encoded in desktop.ini")?;
                let attrs=old.as_ref().map(|s|s.kind).unwrap_or(ATTR_ARCHIVE)|ATTR_HIDDEN|ATTR_SYSTEM;
                plan_add(&j,&mut out,Target::File(file),Some(Snap{kind:attrs,bytes}))?;
                if folder.kind&(ATTR_READONLY|ATTR_SYSTEM)==0{
                    plan_add(&j,&mut out,Target::Attr(dir),Some(Snap{kind:folder.kind|ATTR_READONLY,bytes:vec![]}))?;
                }
            }
            // Explorer's desktop view may ignore Shell Icons registry defaults.
            // Set the ORIGINAL pack's generic folder image on ordinary, visible,
            // direct user-created directories, with the same durable journal as
            // the standard known folders. Do not recurse or override distinct
            // user icons, and do not touch junctions.
            if let (Some(root),Some(icon))=(known_folder("desktop"),pack.system.get("folder")){
                let resource=safe_icon_ref(icon).ok_or("invalid desktop folder icon")?;
                if desktop_root_available(&root){
                    if let Ok(children)=std::fs::read_dir(&root){
                        for child in children.flatten(){
                            let dir=child.path();
                            if !allowed_desktop_dir(&dir) || folder_roots().contains(&dir){continue}
                            let Ok(Some(folder))=attrs_value(&dir)else{continue};
                            if folder.kind&(ATTR_HIDDEN|ATTR_SYSTEM)!=0{continue}
                            let file=dir.join("desktop.ini");
                            let Ok(old)=file_value(&file)else{continue};
                            let Some(bytes)=desktop_folder_ini(&old,&resource)else{continue};
                            let attrs=old.as_ref().map(|s|s.kind).unwrap_or(ATTR_ARCHIVE)|ATTR_HIDDEN|ATTR_SYSTEM;
                            plan_add(&j,&mut out,Target::File(file),Some(Snap{kind:attrs,bytes}))?;
                            if folder.kind&(ATTR_READONLY|ATTR_SYSTEM)==0{
                                plan_add(&j,&mut out,Target::Attr(dir),Some(Snap{kind:folder.kind|ATTR_READONLY,bytes:vec![]}))?;
                            }
                        }
                    }
                }
            }
        }
        Scope::Shortcuts=>return Err("wrong icon scope".into())
    }
    j.commit(out)?;
    recovery
}

fn ico_bytes(icon:&crate::icons::Icon)->Result<Vec<u8>,String>{
    if icon.w==0||icon.h==0||icon.pixels.len()!=(icon.w*icon.h*4) as usize {return Err("invalid icon raster".into())}
    let sizes=[16u32,24,32,48,64,128,256];
    let mut imgs=vec![];
    for n in sizes {
        let mut dib=vec![];
        let u32w=|o:&mut Vec<u8>,v:u32|o.extend(v.to_le_bytes());
        u32w(&mut dib,40);u32w(&mut dib,n);u32w(&mut dib,n*2);
        dib.extend(1u16.to_le_bytes());dib.extend(32u16.to_le_bytes());
        for v in [0,n*n*4,0,0,0,0]{u32w(&mut dib,v);}
        let pitch=((n+31)/32)*4;
        let mut mask=vec![0u8;(pitch*n) as usize];
        for y in (0..n).rev() {
            for x in 0..n{
                // Area-average premultiplied pixels to retain sharp transparent boundaries.
                let a0=x*icon.w/n;let a1=((x+1)*icon.w/n).max(a0+1).min(icon.w);
                let b0=y*icon.h/n;let b1=((y+1)*icon.h/n).max(b0+1).min(icon.h);
                let mut sum=[0u32;4];let mut k=0;
                for sy in b0..b1{for sx in a0..a1{
                    let i=((sy*icon.w+sx)*4) as usize;
                    for c in 0..4{sum[c]+=icon.pixels[i+c] as u32;}
                    k+=1;
                }}
                let alpha=(sum[3]/k) as u8;
                if alpha==0 {dib.extend([0,0,0,0]);mask[((n-1-y)*pitch+x/8) as usize]|=1<<(7-x%8);}
                else{
                    for c in 0..3{dib.push(((sum[c]*255+sum[3]/2)/sum[3]).min(255) as u8);}
                    dib.push(alpha);
                }
            }
        }
        dib.extend(mask);
        imgs.push(dib);
    }
    let mut out=vec![0,0,1,0,sizes.len() as u8,0];
    let mut offset=(6+16*sizes.len()) as u32;
    for (n,image) in sizes.iter().zip(&imgs){
        out.extend([*n as u8,*n as u8,0,0,1,0,32,0]);
        out.extend((image.len() as u32).to_le_bytes());out.extend(offset.to_le_bytes());
        offset+=image.len() as u32;
    }
    for img in imgs{out.extend(img);}
    Ok(out)
}
fn cache_icon(data:&Path,kind:&str,look:crate::icons::IconLook,square:bool,ic:&crate::icons::Icon)->Result<PathBuf,String>{
    use std::hash::{Hash,Hasher};
    let cache=data.join("system-icon-cache");
    std::fs::create_dir_all(&cache).map_err(|e|e.to_string())?;
    if !at_path(&cache)?.is_some_and(|m|m.is_dir()){return Err("icon cache not a normal directory".into())}
    let bytes=ico_bytes(ic)?;
    let mut hash=std::collections::hash_map::DefaultHasher::new();
    look.hash(&mut hash);square.hash(&mut hash);bytes.hash(&mut hash);
    let name=format!("{kind}-{}-{}-{:016x}.ico",look.cache_tag(),if square{"square"}else{"native"},hash.finish());
    let ico=cache.join(name);
    match at_path(&ico)?{
        None=>crate::atomic_file::replace(&ico,&bytes).map_err(|e|e.to_string())?,
        Some(m) if m.is_file() && m.len()==bytes.len() as u64 && std::fs::read(&ico).map_err(|e|e.to_string())?==bytes=>{},
        _=>return Err("icon cache hash collision or unexpected object".into())
    }
    Ok(ico)
}

fn local_exe(p:&str)->bool{
    let p=Path::new(p);
    p.is_absolute()&&!p.to_string_lossy().starts_with(r"\\")&&p.extension().and_then(|x|x.to_str()).is_some_and(|x|x.eq_ignore_ascii_case("exe"))&&p.is_file()
}
fn shortcut_files(root:&Path,depth:u32,out:&mut Vec<PathBuf>){
    if depth>8||out.len()>=500{return}
    let Ok(items)=std::fs::read_dir(root) else{return};
    for e in items.flatten(){
        if out.len()>=500{break}
        let p=e.path();
        let Ok(Some(m))=at_path(&p) else{continue};
        if m.is_dir(){shortcut_files(&p,depth+1,out);}
        else if m.is_file()&&p.extension().and_then(|x|x.to_str()).is_some_and(|x|x.eq_ignore_ascii_case("lnk")){out.push(p);}
    }
}
fn shortcut_bytes(path:&Path,ico:&Path,stage:&Path)->Result<Vec<u8>,String>{
    use windows::core::Interface;
    use windows::Win32::System::Com::{CoCreateInstance,IPersistFile,CLSCTX_INPROC_SERVER,STGM_READ};
    use windows::Win32::UI::Shell::{IShellLinkW,ShellLink};
    // Load the existing shortcut but save a candidate only to private staging, not its live path.
    unsafe{
        let sl:IShellLinkW=CoCreateInstance(&ShellLink,None,CLSCTX_INPROC_SERVER).map_err(|e|e.to_string())?;
        let pf:IPersistFile=sl.cast().map_err(|e|e.to_string())?;
        let p=wide(&path.to_string_lossy());pf.Load(PCWSTR(p.as_ptr()),STGM_READ).map_err(|e|e.to_string())?;
        let w=wide(&ico.to_string_lossy());sl.SetIconLocation(PCWSTR(w.as_ptr()),0).map_err(|e|e.to_string())?;
        let p=wide(&stage.to_string_lossy());pf.Save(PCWSTR(p.as_ptr()),false).map_err(|e|e.to_string())?;
    }
    let bytes=std::fs::read(stage).map_err(|e|e.to_string())?;
    let _=std::fs::remove_file(stage);
    Ok(bytes)
}
fn apply_shortcuts(on:bool,pack:Option<&Pack>,look:crate::icons::IconLook,square:bool,data:&Path,packs:&[Pack])->Result<(),String>{
    let mut j=Journal::open(Scope::Shortcuts,data,packs)?;
    j.restore()?;
    if !on{return Ok(())}
    let cache=data.join("system-icon-cache");
    std::fs::create_dir_all(&cache).map_err(|e|e.to_string())?;
    if !at_path(&cache)?.is_some_and(|m|m.is_dir()){return Err("icon cache not a normal directory".into())}
    let mut files=vec![];
    for root in shortcuts_roots(){shortcut_files(&root,0,&mut files);}
    files.sort();files.dedup();
    let mut entries=vec![];
    for (i,p) in files.into_iter().enumerate(){
        if !allowed(Scope::Shortcuts,&Target::File(p.clone())){continue}
        let Some((target,custom))=crate::icons::link_info(&p.to_string_lossy()) else{continue};
        if custom.as_ref().is_some_and(|(path,idx)|cache_ref(&format!("{path},{idx}"),data)){
            let target=Target::File(p.clone());
            let after=file_value(&p)?;
            if after.is_some(){j.entries.push(Entry{target,before:None,after,key_new:false,unknown:true});}
            continue;
        }
        if !local_exe(&target){continue}
        // Retain original brand artwork, including the owner's custom shortcut icon when available.
        let name=file_name_lower(&target);
        let pack_icon=pack.and_then(|pack|pack.apps.get(&name));
        if !look.active(square)&&pack_icon.is_none(){continue}
        let raster=pack_icon.and_then(|a|crate::icons::from_file_plain(&a.to_string_lossy(),256))
            .or_else(|| {
                if let Some((file,index))=custom.as_ref(){
                    let icon_path=Path::new(file);
                    if icon_path.is_absolute()&&!file.starts_with(r"\\")&&icon_path.is_file(){
                        return crate::icons::from_resource(file,*index,256)
                    }
                }
                None
            })
            .or_else(||crate::icons::for_path_original(&target,256));
        let Some(raster)=raster else{continue};
        let pixels=crate::icons::style_icon(raster,look,square);
        let ico=cache_icon(data,"app",look,square,&pixels)?;
        let stage=cache.join(format!("candidate-{}-{i}.lnk",std::process::id()));
        if at_path(&stage)?.is_some(){return Err("unexpected shortcut stage file".into())}
        let Some(old)=file_value(&p)? else{continue};
        let new=match shortcut_bytes(&p,&ico,&stage){
            Ok(bytes)=>bytes,Err(e)=>{let _=std::fs::remove_file(&stage);crate::log(&format!("icons: shortcut skipped {}: {e}",p.display()));continue;}
        };
        plan_add(&j,&mut entries,Target::File(p),Some(Snap{kind:old.kind,bytes:new}))?;
    }
    j.commit(entries)?;
    if j.entries.iter().any(|e|e.unknown){return Err("old generated shortcut icon without an original backup; kept unchanged".into())}
    Ok(())
}

pub(super) fn apply_user(pack:&Pack,data:&Path,packs:&[Pack])->Result<(),String>{apply_pack(Scope::User,pack,data,packs)}
pub(super) fn apply_machine(pack:&Pack,data:&Path,packs:&[Pack])->Result<(),String>{apply_pack(Scope::Machine,pack,data,packs)}
pub(super) fn restore_machine(data:&Path,packs:&[Pack])->Result<(),String>{Journal::open(Scope::Machine,data,packs)?.restore()}
pub(super) fn restore_user(data:&Path,packs:&[Pack])->Result<(),String>{Journal::open(Scope::User,data,packs)?.restore()}
pub(super) fn sync_shortcuts(on:bool,pack:Option<&Pack>,look:crate::icons::IconLook,square:bool,data:&Path,packs:&[Pack])->Result<(),String>{
    use windows::Win32::System::Com::{CoInitializeEx,CoUninitialize,COINIT_APARTMENTTHREADED};
    // Called from background/headless worker, not the live settings UI thread.
    unsafe{CoInitializeEx(None,COINIT_APARTMENTTHREADED).ok().map_err(|e|e.to_string())?;}
    let r=apply_shortcuts(on,pack,look,square,data,packs);
    unsafe{CoUninitialize();}
    r
}
pub(super) fn machine_needed(data:&Path)->bool{
    let p=data.join("icons_journal_v2_machine.txt");
    if at_path(&p).is_err(){return true}
    match std::fs::read(&p){Ok(b)=>decode(&b,Scope::Machine).map_or(true,|e|!e.is_empty()),Err(e) if e.kind()==io::ErrorKind::NotFound=>data.join(BACKUP_FILE).exists(),Err(_)=>true}
}

#[cfg(test)]
mod tests{
    use super::*;
    #[test]fn qa27_desktop_folder_theme_preserves_custom_icons(){
        let resource=r"C:\pack\folder.ico,0";
        let txt="[.ShellClassInfo]\r\nLocalizedResourceName=Projects\r\n";
        let old=Some(Snap{kind:ATTR_ARCHIVE,bytes:encode_ini(IniEnc::Utf16Le,txt).unwrap()});
        let (_,next)=decode_ini(&desktop_folder_ini(&old,resource).unwrap()).unwrap();
        assert!(next.contains("LocalizedResourceName=Projects"));
        assert!(next.contains(&format!("IconResource={resource}")));
        for custom in ["IconResource=C:\\custom.ico,0","IconFile=custom.ico","iconIndex=7"]{
            let original=Some(Snap{kind:ATTR_ARCHIVE,bytes:encode_ini(IniEnc::Utf16Le,&format!("[.ShellClassInfo]\r\n{custom}\r\n")).unwrap()});
            assert!(desktop_folder_ini(&original,resource).is_none());
        }
        let no_ini=desktop_folder_ini(&None,resource).unwrap();
        assert!(decode_ini(&no_ini).unwrap().1.contains(resource));
    }
    #[test]fn qa27_desktop_root_rejects_junction_or_missing(){
        let local=Path::new(r"C:\Users\example\Desktop");
        assert!(desktop_root_attrs_valid(local,Some(ATTR_DIRECTORY)));
        assert!(!desktop_root_attrs_valid(local,None));
        assert!(!desktop_root_attrs_valid(local,Some(ATTR_DIRECTORY|ATTR_REPARSE)));
        assert!(!desktop_root_attrs_valid(local,Some(ATTR_ARCHIVE)));
        assert!(!desktop_root_attrs_valid(Path::new(r"\\server\share\Desktop"),Some(ATTR_DIRECTORY)));
        assert!(!desktop_root_attrs_valid(Path::new("Desktop"),Some(ATTR_DIRECTORY)));
    }
    #[test]fn qa27_desktop_folder_targets_are_only_direct_children(){
        let root=Path::new(r"C:\Users\example\Desktop");
        assert!(desktop_child_path(root,&root.join("Projects")));
        assert!(!desktop_child_path(root,root));
        assert!(!desktop_child_path(root,&root.join("Projects").join("Private")));
        assert!(!desktop_child_path(root,&root.join("..").join("Documents")));
        assert!(!desktop_child_path(root,Path::new(r"C:\Users\Public\Desktop\Projects")));
    }
    #[test]fn journal_roundtrip_exact_types_and_binary(){
        let a=Entry{target:Target::Reg(SHELL_ICONS.into(),"3".into()),before:Some(Snap{kind:3,bytes:vec![0,1,2,255]}),after:str_snap(r"C:\a|b.ico,0",REG_SZ.0),key_new:false,unknown:false};
        let b=Entry{target:Target::Reg(drive_tracked('C')[2].clone(),"".into()),before:None,after:str_snap("новая",REG_SZ.0),key_new:true,unknown:false};
        let bytes=encode(&[a.clone(),b.clone()],Scope::Machine);
        assert_eq!(decode(&bytes,Scope::Machine).unwrap(),vec![a,b]);
        assert!(decode(&bytes,Scope::User).is_err());
        assert!(decode(&bytes[..bytes.len()-1],Scope::Machine).is_err());
    }
    #[test]fn legacy_malformed_and_ambiguous_fail_closed(){
        let k=SHELL_ICONS;
        let lines=vec![format!("HKLM|{k}|3|SZ|C:\\custom.ico,0")];
        assert_eq!(legacy_value(&lines,Scope::Machine,k,"3").unwrap(),Some(str_snap(r"C:\custom.ico,0",REG_SZ.0)));
        assert!(legacy_value(&[format!("HKLM|{k}|3|нет")],Scope::Machine,k,"3").is_err());
        assert_eq!(legacy_value(&[format!("HKLM|{k}|3|нет"),format!("KEY|HKLM|{k}|0")],Scope::Machine,k,"3").unwrap(),Some(None));
        assert!(legacy_value(&[format!("HKLM|{k}|3|garbage|x")],Scope::Machine,k,"3").is_err());
        assert!(legacy_value(&[lines[0].clone(),lines[0].clone()],Scope::Machine,k,"3").is_err());
    }
    #[test]fn ico_contains_all_seven_alpha_frames(){
        let ic=crate::icons::Icon{w:2,h:2,pixels:vec![5,7,9,255,0,0,0,0,255,0,0,255,0,0,0,0]};
        let b=ico_bytes(&ic).unwrap();assert_eq!(&b[..6],&[0,0,1,0,7,0]);
        for i in 0..7{let dir=&b[6+i*16..22+i*16];let n=u32::from_le_bytes(dir[8..12].try_into().unwrap()) as usize;let at=u32::from_le_bytes(dir[12..16].try_into().unwrap()) as usize;assert!(at+n<=b.len());assert_eq!(u32::from_le_bytes(b[at..at+4].try_into().unwrap()),40);}
    }
    #[test]fn journal_rejects_duplicate_and_unknown_tag(){
        let a=Entry{target:Target::Reg(SHELL_ICONS.into(),"3".into()),before:None,after:str_snap("a",1),key_new:false,unknown:false};
        assert!(decode(&encode(&[a.clone(),a],Scope::Machine),Scope::Machine).is_err());
        assert!(decode(b"AQUA-ICONS-JOURNAL-2|user\nQ|aa||0|-|-\n",Scope::User).is_err());
    }
    #[test]fn crash_before_write_and_after_write_or_external_edit(){
        let before=Some(Snap{kind:3,bytes:vec![0,255,1,7]});
        let after=str_snap(r"C:\AquaShell\new.ico,0",REG_SZ.0);
        let e=Entry{target:Target::Reg(SHELL_ICONS.into(),"3".into()),before:before.clone(),after:after.clone(),key_new:false,unknown:false};
        // Journal already fsynced, process may die before or after actual mutation.
        let persisted=decode(&encode(&[e],Scope::Machine),Scope::Machine).unwrap().remove(0);
        assert_eq!(ownership(&persisted,&before),Ownership::Original);
        assert_eq!(ownership(&persisted,&after),Ownership::Applied);
        assert_eq!(ownership(&persisted,&str_snap(r"D:\MyNewIcon.ico,7",REG_EXPAND_SZ.0)),Ownership::External);
        let unknown=Entry{unknown:true,before:None,..persisted};
        assert_eq!(ownership(&unknown,&after),Ownership::Unrecoverable);
        assert_eq!(ownership(&unknown,&None),Ownership::External);
        let round=decode(&encode(&[unknown.clone()],Scope::Machine),Scope::Machine).unwrap();
        assert_eq!(round,vec![unknown]);
    }
    #[test]fn shortcut_candidate_real_com_preserves_original_and_arguments(){
        use windows::core::Interface;
        use windows::Win32::System::Com::{CoCreateInstance,CoInitializeEx,CoUninitialize,IPersistFile,CLSCTX_INPROC_SERVER,COINIT_APARTMENTTHREADED,STGM_READ};
        use windows::Win32::UI::Shell::{IShellLinkW,ShellLink};
        let base=std::env::temp_dir().join(format!("aqua-icon-v2-shortcut-{}",std::process::id()));
        std::fs::create_dir(&base).unwrap();
        let link=base.join("original.lnk");
        let stage=base.join("stage.lnk");
        let ico=base.join("new.ico");
        let orig_icon=PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32").join("shell32.dll");
        let target=PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32").join("notepad.exe");
        let raster=crate::icons::Icon{w:2,h:2,pixels:vec![0,0,180,255,0,0,0,0,180,0,0,255,0,0,0,0]};
        std::fs::write(&ico,ico_bytes(&raster).unwrap()).unwrap();
        unsafe{
            CoInitializeEx(None,COINIT_APARTMENTTHREADED).ok().unwrap();
            let sl:IShellLinkW=CoCreateInstance(&ShellLink,None,CLSCTX_INPROC_SERVER).unwrap();
            sl.SetPath(PCWSTR(wide(&target.to_string_lossy()).as_ptr())).unwrap();
            sl.SetArguments(windows::core::w!("--original-args")).unwrap();
            sl.SetIconLocation(PCWSTR(wide(&orig_icon.to_string_lossy()).as_ptr()),15).unwrap();
            let pf:IPersistFile=sl.cast().unwrap();
            pf.Save(PCWSTR(wide(&link.to_string_lossy()).as_ptr()),false).unwrap();
        }
        let before=file_value(&link).unwrap();
        let candidate=shortcut_bytes(&link,&ico,&stage).unwrap();
        assert_eq!(file_value(&link).unwrap(),before);
        let after=Some(Snap{kind:before.as_ref().unwrap().kind,bytes:candidate});
        set(Scope::Shortcuts,&Target::File(link.clone()),&after,false).unwrap();
        let (_,custom)=crate::icons::link_info(&link.to_string_lossy()).unwrap();
        assert!(custom.unwrap().0.eq_ignore_ascii_case(&ico.to_string_lossy()));
        unsafe{
            let sl:IShellLinkW=CoCreateInstance(&ShellLink,None,CLSCTX_INPROC_SERVER).unwrap();
            let pf:IPersistFile=sl.cast().unwrap();
            pf.Load(PCWSTR(wide(&link.to_string_lossy()).as_ptr()),STGM_READ).unwrap();
            let mut args=[0u16;128];sl.GetArguments(&mut args).unwrap();
            assert_eq!(String::from_utf16_lossy(&args).trim_end_matches('\0'),"--original-args");
        }
        // Exact byte-for-byte original custom icon and argument restore; no real user shortcut touched.
        set(Scope::Shortcuts,&Target::File(link.clone()),&before,false).unwrap();
        assert_eq!(file_value(&link).unwrap(),before);
        // A second palette/color application starts from the identical original,
        // never treating the first generated icon as the owner's original.
        let alternate=base.join("tint.ico");
        let look=crate::icons::IconLook{mode:crate::icons::IconMode::Tinted,accent:[34,112,239]};
        let artwork=crate::icons::Icon{w:32,h:32,pixels:[12u8,120,240,255].repeat(32*32)};
        std::fs::write(&alternate,ico_bytes(&crate::icons::style_icon(artwork,look,true)).unwrap()).unwrap();
        let candidate=shortcut_bytes(&link,&alternate,&stage).unwrap();
        assert_eq!(file_value(&link).unwrap(),before);
        let after=Some(Snap{kind:before.as_ref().unwrap().kind,bytes:candidate});
        set(Scope::Shortcuts,&Target::File(link.clone()),&after,false).unwrap();
        assert!(crate::icons::link_info(&link.to_string_lossy()).unwrap().1.unwrap().0.eq_ignore_ascii_case(&alternate.to_string_lossy()));
        set(Scope::Shortcuts,&Target::File(link.clone()),&before,false).unwrap();
        assert_eq!(file_value(&link).unwrap(),before);
        std::fs::remove_file(alternate).unwrap();
        let (_,custom)=crate::icons::link_info(&link.to_string_lossy()).unwrap();
        let (original,idx)=custom.unwrap();
        assert!(original.eq_ignore_ascii_case(&orig_icon.to_string_lossy()));
        assert_eq!(idx,15);
        unsafe{CoUninitialize();}
        for p in [&link,&ico]{std::fs::remove_file(p).unwrap();}
        std::fs::remove_dir(&base).unwrap();
    }



}
