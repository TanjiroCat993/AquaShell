// UI-specific harness, not part of the production app. Creates a private,
// never activated desktop and checks dialog entry, read-only history and close outcomes.
#[path="src/update_dialog.rs"] mod details;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::*;
use std::ffi::c_void;
use std::thread;
use std::time::{Duration, Instant};

#[link(name="user32")]
unsafe extern "system" {
    fn CreateDesktopW(name: *const u16, device: *const u16, devmode: *const c_void, flags:u32, access:u32, attrs:*const c_void) -> *mut c_void;
    fn SetThreadDesktop(desktop: *mut c_void) -> i32;
    fn CloseDesktop(desktop: *mut c_void) -> i32;
}

fn test(hard: bool, action: Option<usize>, expected: details::Choice) {
    let name: Vec<u16> = format!("AquaUpdateQA_{}_{}_{}", std::process::id(), if hard{1}else{0}, action.unwrap_or(0)).encode_utf16().chain(Some(0)).collect();
    let desktop = unsafe{CreateDesktopW(name.as_ptr(),std::ptr::null(),std::ptr::null(),0,0x0001|0x0002|0x0080|0x0040,std::ptr::null())};
    assert!(!desktop.is_null(), "private desktop creation failed: {:?}", std::io::Error::last_os_error());
    let addr=desktop as usize;
    let ui=thread::spawn(move|| {
        assert_ne!(unsafe{SetThreadDesktop(addr as *mut c_void)},0);
        let r=details::show("AquaShell QA","Version 1 → 2","Version 2\r\nLine A\r\nVersion 1.5\r\nLine B","Install",hard); eprintln!("UI result: {:?}",r); r
    });
    let control=thread::spawn(move|| {
        assert_ne!(unsafe{SetThreadDesktop(addr as *mut c_void)},0);
        let until=Instant::now()+Duration::from_secs(8);
        let hwnd=loop {
            if let Ok(h)=unsafe{FindWindowW(w!("AquaShellReleaseHistoryDialog"),PCWSTR::null())}{
                if let Ok(edit)=unsafe{FindWindowExW(Some(h),None,w!("EDIT"),PCWSTR::null())}{ if unsafe{SendMessageW(edit, WM_GETTEXTLENGTH,None,None)}.0 > 0 {break h} }
            }
            assert!(Instant::now()<until,"dialog did not appear on private desktop");
            thread::sleep(Duration::from_millis(50));
        };
        let edit=unsafe{FindWindowExW(Some(hwnd),None,w!("EDIT"),PCWSTR::null())}.unwrap();
        let style=unsafe{GetWindowLongPtrW(edit,GWL_STYLE)} as u32;
        assert_ne!(style & ES_READONLY as u32,0);
        assert_ne!(style & WS_VSCROLL.0,0);
        let len=unsafe{GetWindowTextLengthW(edit)}.max(0);
        let mut text=vec![0u16;len as usize+1];
        // WM_GETTEXT from another same-process thread retrieves control contents.
        let n=unsafe{SendMessageW(edit,WM_GETTEXT,Some(WPARAM(text.len())),Some(LPARAM(text.as_mut_ptr() as isize)))}.0;
        let s=String::from_utf16_lossy(&text[..n.max(0) as usize]);
        assert!(s.contains("Version 2")&&s.contains("Version 1.5")&&s.contains("Line B"),"{s:?}");
        if let Some(id)=action{
            unsafe{PostMessageW(Some(hwnd),WM_COMMAND,WPARAM(id),LPARAM(0))}.unwrap()
        }else{
            unsafe{PostMessageW(Some(hwnd),WM_CLOSE,WPARAM(0),LPARAM(0))}.unwrap()
        }
        hwnd.0 as usize
    });
    // Controller uses only the private desktop; no foreground activation outside it.
    assert_ne!(control.join().unwrap(),0);
    let result=ui.join().unwrap().unwrap();
    assert_eq!(result,expected);
    // Desktop handles are private to the harness and closed by process exit in any case.
    for _ in 0..10 { if unsafe{CloseDesktop(desktop)} != 0 {return;} thread::sleep(Duration::from_millis(100)); }
    eprintln!("Private desktop deferred cleanup: {:?}",std::io::Error::last_os_error());
}
fn main(){
    test(false,None,details::Choice::Dismiss);
    test(false,Some(1),details::Choice::Accept);
    test(true,None,details::Choice::Quit);
    println!("3/3 isolated native dialog checks passed");
}
