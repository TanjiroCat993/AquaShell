//! Window regions are in physical client pixels, just like dock render geometry.
use windows::Win32::{Foundation::HWND, Graphics::Gdi::*};
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Shape(i32,i32,i32,i32,i32);
impl Shape {
    pub(super) fn new(l:f32,t:f32,r:f32,b:f32,rad:f32)->Self {
        Self(l.floor() as i32,t.floor() as i32,r.ceil() as i32,b.ceil() as i32,(2.*rad).round() as i32)
    }
}
#[derive(Default, Debug, PartialEq, Eq)]
pub(super) struct Frame(pub(super) Vec<Shape>);
impl Frame {
    pub(super) fn push(&mut self,l:f32,t:f32,r:f32,b:f32,rad:f32) {
        if r>l && b>t { self.0.push(Shape::new(l,t,r,b,rad)); }
    }
    unsafe fn make(&self)->Option<HRGN> {
        let all=CreateRectRgn(0,0,0,0);
        if all.is_invalid(){ return None; }
        for &Shape(l,t,r,b,d) in &self.0 {
            let one=if d>1 { CreateRoundRectRgn(l,t,r+1,b+1,d,d) } else { CreateRectRgn(l,t,r,b) };
            if one.is_invalid(){ let _=DeleteObject(all.into()); return None; }
            let ok=CombineRgn(Some(all),Some(all),Some(one),RGN_OR)!=RGN_ERROR;
            let _=DeleteObject(one.into());
            if !ok { let _=DeleteObject(all.into()); return None; }
        }
        Some(all)
    }
    pub(super) fn apply(&self,h:HWND)->bool { unsafe {
        let Some(region)=self.make() else { return false; };
        if SetWindowRgn(h,Some(region),false)==0 { let _=DeleteObject(region.into()); false } else { true }
    }}
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn exact_region_at_multiple_scales() { unsafe {
        for s in [1.,1.25,1.5,2.] {
            for lift in [0.,8.,20.] {
                let mut f=Frame::default();
                f.push(64.*s,80.*s,448.*s,136.*s,19.*s);
                f.push(170.*s,(80.-lift)*s,210.*s,120.*s,0.);
                let g=f.make().unwrap();
                for gap in [1,10,20] {
                    assert!(!PtInRegion(g,(250.*s) as i32,(80.*s) as i32-gap).as_bool());
                    assert!(!PtInRegion(g,(64.*s) as i32-gap,(110.*s) as i32).as_bool());
                    assert!(!PtInRegion(g,(448.*s) as i32-1+gap,(110.*s) as i32).as_bool());
                    assert!(!PtInRegion(g,(250.*s) as i32,(136.*s) as i32-1+gap).as_bool());
                }
                assert!(PtInRegion(g,(250.*s) as i32,(85.*s) as i32).as_bool());
                assert!(PtInRegion(g,(190.*s) as i32,((80.-lift)*s) as i32).as_bool());
                assert!(!PtInRegion(g,(64.*s) as i32,(80.*s) as i32).as_bool());
                let _=DeleteObject(g.into());
            }
        }
    }}
}

#[cfg(test)]
#[test]
#[ignore="uses two transient nonactivating synthetic HWNDs on each attached monitor"]
fn system_routes_points_on_every_monitor() { unsafe {
    use windows::core::w;
    use windows::Win32::Foundation::{POINT,COLORREF};
    use windows::Win32::UI::WindowsAndMessaging::*;
    // Use real screen coordinates, no mouse/keyboard injection, no window activation.
    use windows::Win32::UI::HiDpi::*;
    let prev=SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    struct Guard(HWND); impl Drop for Guard{fn drop(&mut self){unsafe{let _=DestroyWindow(self.0);}}}
    let mut count=0;
    for (_,m,_) in super::monitors() {
        let x=m.left+60; let y=m.top+60;
        let window=||{
           let h=CreateWindowExW(WS_EX_LAYERED|WS_EX_NOACTIVATE|WS_EX_TOOLWINDOW|WS_EX_TOPMOST,
                w!("BUTTON"),None,WS_POPUP,x,y,220,140,None,None,None,None).unwrap();
           SetLayeredWindowAttributes(h,COLORREF(0),1,LWA_ALPHA).unwrap();
           let _=ShowWindow(h,SW_SHOWNOACTIVATE);
           Guard(h)
        };
        let back=window(); let front=window();
        SetWindowPos(front.0,Some(HWND_TOPMOST),0,0,0,0,SWP_NOACTIVATE|SWP_NOMOVE|SWP_NOSIZE).unwrap();
        let check=|dx,dy,inside| { assert_eq!(WindowFromPoint(POINT{x:x+dx,y:y+dy}),if inside{front.0}else{back.0},"({dx},{dy}) mon {:?}",m); };
        for lift in [0,8,20] {
            let mut f=Frame::default(); f.push(32.,44.,188.,98.,16.); f.push(92.,(44-lift) as f32,124.,75.,0.);
            assert!(f.apply(front.0));
            for d in [1,10,20] {check(32-d,72,false);check(187+d,72,false);check(64,44-d,false);check(64,97+d,false);}
            check(90,60,true);check(96,44-lift,true);check(32,44,false);
        }
        let mut f=Frame::default(); f.push(32.,138.,188.,140.,0.);assert!(f.apply(front.0));check(90,139,true);check(90,137,false);
        assert!(Frame::default().apply(front.0));check(90,139,false); count+=1;
    }
    assert!(count>0);println!("physical monitors checked={count}, hover/click routing: 1,10,20px outside");
    if !prev.0.is_null(){SetThreadDpiAwarenessContext(prev);}
}}
