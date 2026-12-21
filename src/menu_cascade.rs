//! Glass menu cascade. Only the root HWND owns keyboard focus and mouse capture.
//! A branch shows another non-activating panel; leaves alone reach WM_APP_MENU.
use super::*;

const HOVER_TIMER: usize = 0x232;
const HOVER_MS: u32 = 210;
const MAX_DEPTH: usize = 20;
#[derive(Clone, Copy, PartialEq, Eq)]
struct Row { depth: usize, id: u32 }
pub(super) struct Child {
    pub opts: Opts, pub keyboard: bool, pub left: i32, pub right: i32,
    row: Row, root: HWND,
}
struct Pane { from: Row, menu: Menu }
#[derive(Default)]
struct State {
    panes: Vec<Pane>, pending: Option<(Row, Instant)>,
    down: Option<Row>, mouse: Option<(i32,i32)>,
}
thread_local! { static STATE:RefCell<State> = RefCell::new(State::default()); }

pub(super) fn side(left:i32, right:i32, width:i32, min:i32, max:i32)->i32 {
    if right + width <= max || (left - width < min && max-right >= left-min) {right} else {left-width}
}

fn root()->Option<(HWND,HWND)> {
    MENU.with(|m| { let b=m.try_borrow().ok()?; let m=b.as_ref().filter(|m|m.bar_tree && !m.closing)?; Some((m.hwnd,m.owner)) })
}
fn pane<R>(d: usize, f:impl FnOnce(&mut Menu)->R)->Option<R> {
    if d == 0 { MENU.with(|v| {let mut m=v.try_borrow_mut().ok()?; Some(f(m.as_mut()?))}) }
    else { STATE.with(|v| {let mut st=v.try_borrow_mut().ok()?; Some(f(&mut st.panes.get_mut(d-1)?.menu))}) }
}
fn count()->usize {STATE.with(|s|s.try_borrow().map(|s|s.panes.len()).unwrap_or(0))}
fn truncate(n:usize) {
    let retired=STATE.with(|s| {let Ok(mut s)=s.try_borrow_mut() else { return vec![] };
        let n=n.min(s.panes.len()); s.panes.split_off(n)});
    for p in retired.into_iter().rev() {p.menu.retire();}
}
pub(super) fn clear(){
    STATE.with(|s| if let Ok(mut s)=s.try_borrow_mut(){s.pending=None;s.mouse=None;s.down=None;});
    truncate(0);
}
pub(super) fn attach(c:Child, menu:Menu)->bool {
    if root().map(|r|r.0)!=Some(c.root) {return false}
    STATE.with(|s|{let Ok(mut s)=s.try_borrow_mut() else{return false};
        if s.panes.len()!=c.row.depth {return false}
        s.panes.push(Pane{from:c.row,menu});true})
}
fn hover_same(r:Row)->bool {
    pane(r.depth, |m| m.hover.and_then(|i|m.items.get(i)).is_some_and(|it| it.id==r.id)).unwrap_or(false)
}
fn cancel(h:HWND){
    STATE.with(|s|if let Ok(mut s)=s.try_borrow_mut(){s.pending=None});
    unsafe { let _=KillTimer(Some(h),HOVER_TIMER); }
}
fn shown(row:Row)->bool {
    STATE.with(|s|s.try_borrow().ok().is_some_and(|s|s.panes.get(row.depth).is_some_and(|p|p.from==row)))
}
fn arm(h:HWND, r:Row){
    if shown(r) { cancel(h);return }
    let already=STATE.with(|s|s.borrow().pending.is_some_and(|p|p.0==r));
    if already {return}
    STATE.with(|s|s.borrow_mut().pending=Some((r,Instant::now())));
    unsafe {SetTimer(Some(h),HOVER_TIMER,HOVER_MS,None);}
}
fn is_branch(r:Row)->bool {
    pane(r.depth,|m|m.hover.is_some_and(|i|m.selectable(i) && m.items[i].id==r.id && m.extras[i].submenu)).unwrap_or(false)
}
fn open(h:HWND,owner:HWND,r:Row,key:bool){
    cancel(h);
    if r.depth>=MAX_DEPTH || !hover_same(r) || !is_branch(r) {return}
    if shown(r) {
        if key {pane(r.depth+1,|m|if m.hover.is_none(){m.step_sel(1)});}
        return;
    }
    let Some((l,rt,y,s))=pane(r.depth,|m| -> Option<_>{
        let mut pt=POINT::default();
        if !unsafe{ClientToScreen(m.hwnd,&mut pt)}.as_bool(){return None}
        let (top,_)=m.rows[*m.hover.as_ref()?];
        Some((pt.x+m.panel.left.round() as i32,pt.x+m.panel.right.round() as i32,
            pt.y+(m.panel.top+top-PAD*m.s).round() as i32,m.s))}).flatten() else{return};
    truncate(r.depth);
    let Some((items,opts))=crate::menubar::cascade_rows(owner,r.id) else{return};
    // App code in WM_INITMENUPOPUP can pump messages. Recheck session and selection.
    if root()!=Some((h,owner)) || !hover_same(r){return}
    let child=Child{left:l,right:rt,opts,keyboard:key,row:r,root:h};
    if let Err(e)=show_inner(owner,rt-1,y,items,s,None,Some(child),true){crate::log(&format!("меню: ошибка показа подменю: {e}"));}
}
// Translate the root's captured cursor into the topmost *panel* under it.
// Shadows and rounded margins must not steal events from neighboring levels.
fn hit(x:i32,y:i32)->Option<(usize,Option<usize>)>{
    for d in (0..=count()).rev(){
        let found=pane(d,|m|{
            let mut p=POINT{x,y};
            if !unsafe{ScreenToClient(m.hwnd,&mut p)}.as_bool(){return None}
            m.inside_panel(p.x as f32,p.y as f32).then(||(d,m.hit(p.x as f32,p.y as f32)))
        }).flatten();
        if found.is_some(){return found}
    }
    None
}
fn selected(d:usize)->Option<Row>{pane(d,|m|m.hover.map(|i|Row{depth:d,id:m.items[i].id})).flatten()}
fn point(h:HWND,lp:LPARAM)->Option<(i32,i32)>{
    let mut p=POINT{x:(lp.0 as u16 as i16)as i32,y:((lp.0>>16)as u16 as i16)as i32};
    unsafe{ClientToScreen(h,&mut p)}.as_bool().then_some((p.x,p.y))
}
fn choose(h:HWND,owner:HWND,row:Row,key:bool,right:bool){
    if !hover_same(row){return}
    if is_branch(row){open(h,owner,row,key);return}
    let mut post=Post::default();
    pane(0,|m|m.close(&mut post,true));
    apply(h,post);
    // Synchronous delivery follows the input which selected the item, before any stale
    // "popup closed" timer/result can replace the current action map.
    unsafe{SendMessageW(owner,WM_APP_MENU,Some(WPARAM(row.id as usize)),Some(LPARAM(right as isize)));}
}
fn key_event(h:HWND,owner:HWND,v:u16)->bool{
    cancel(h);
    let d=count();
    if v==VK_ESCAPE.0 || v==VK_LEFT.0 {
        if d>0 {truncate(d-1); return true}
        return v==VK_LEFT.0;
    }
    if v==VK_RETURN.0 || v==VK_SPACE.0 || v==VK_RIGHT.0 {
        if let Some(row)=selected(d){
            if v!=VK_RIGHT.0 || is_branch(row) {choose(h,owner,row,true,false);}
        }
    } else if [VK_UP.0,VK_DOWN.0,VK_HOME.0,VK_END.0].contains(&v){
        pane(d,|m|{
            if v==VK_HOME.0 || v==VK_END.0 {m.hover=None;}
            m.step_sel(if v==VK_UP.0 || v==VK_END.0 {-1}else{1});
        });
    } else{return false}
    true
}
pub(super) fn message(h:HWND,msg:u32,wp:WPARAM,lp:LPARAM)->Option<LRESULT>{
    let d=STATE.with(|s|s.try_borrow().ok()?.panes.iter().position(|p|p.menu.hwnd==h));
    if let Some(i)=d {
        // Children have their own animation/backdrop surface, but never move focus/capture.
        if msg==WM_DESTROY { let dropped=STATE.with(|s|s.borrow_mut().panes.split_off(i)); for p in dropped.into_iter().skip(1).rev(){p.menu.retire();}return None; }
        if msg==WM_MOUSEACTIVATE {return Some(LRESULT(MA_NOACTIVATE as isize))}
        if matches!(msg, WM_TIMER|WM_APP_BACKDROP|WM_PAINT|WM_ERASEBKGND|WM_DPICHANGED|WM_MENU_KILL) {
            let mut post=Post::default();
            let handled=pane(i+1,|m|m.on_message(msg,wp,lp,&mut post)).flatten();
            if post.destroy {truncate(i);}
            return handled;
        }
        return None;
    }
    let (active,owner)=root()?;
    if h!=active {return None}
    if msg==WM_TIMER && wp.0==HOVER_TIMER {
        let pending=STATE.with(|s|s.borrow().pending);
        if let Some((r,t))=pending {
            if t.elapsed().as_millis()<HOVER_MS as u128 {return Some(LRESULT(0))}
            cancel(h);
            // All pointer movement is captured by the root; keyboard navigation cancels
            // this timer. Use captured input, not a second unsynchronised global cursor read.
            let point = STATE.with(|s|s.borrow().mouse);
            if point.and_then(|(x,y)|hit(x,y)).and_then(|(d,i)|i.and_then(|n|pane(d,|m|Row{depth:d,id:m.items[n].id})))==Some(r)
                && hover_same(r){
                if is_branch(r){open(h,owner,r,false)}else{truncate(r.depth)}
            }
        } else {cancel(h)}
        return Some(LRESULT(0));
    }
    if matches!(msg,WM_KEYDOWN|WM_SYSKEYDOWN) && key_event(h,owner,wp.0 as u16){return Some(LRESULT(0))}
    let move_=msg==WM_MOUSEMOVE;
    let down=matches!(msg,WM_LBUTTONDOWN|WM_RBUTTONDOWN|WM_LBUTTONDBLCLK|WM_RBUTTONDBLCLK);
    let up=matches!(msg,WM_LBUTTONUP|WM_RBUTTONUP);
    if !(move_||down||up) {return None}
    let (x,y)=point(h,lp)?;
    if move_ && STATE.with(|st| {let mut s=st.borrow_mut();let old=s.mouse;s.mouse=Some((x,y));old==s.mouse}){return Some(LRESULT(0))}
    let Some((depth,idx))=hit(x,y) else {
        cancel(h);STATE.with(|s|s.borrow_mut().down=None);
        // Keep the entire chain while crossing a margin. Outside press cancels normally.
        return if move_||up{Some(LRESULT(0))}else{None}
    };
    let row=pane(depth,|m|{m.set_hover(idx);idx.map(|i|Row{depth,id:m.items[i].id})}).flatten();
    if move_ {
        if let Some(row)=row{
            if is_branch(row) || count()>depth {arm(h,row)} else {cancel(h)}
        }else{cancel(h)}
    }else if down{
        cancel(h);STATE.with(|s|s.borrow_mut().down=row);
    }else{
        let pressed=STATE.with(|s|s.borrow_mut().down.take());
        if let Some(row)=row.filter(|r|Some(*r)==pressed){choose(h,owner,row,false,msg==WM_RBUTTONUP)}
    }
    Some(LRESULT(0))
}

#[cfg(test)]
pub(crate) fn cascade_fixture_input() {
    let(h,_)=root().expect("overflow popup");
    let send=|msg,wp,lp|unsafe{SendMessageW(h,msg,Some(WPARAM(wp)),Some(LPARAM(lp)))};
    let xy=|depth,row:usize|pane(depth,|m| {
        let mut pt=POINT{x:(m.panel.left+22.) as i32,y:(m.panel.top+m.rows[row].0+m.rows[row].1*0.5) as i32};
        unsafe{assert!(ClientToScreen(m.hwnd,&mut pt).as_bool());assert!(ScreenToClient(h,&mut pt).as_bool());}
        ((pt.y as u16 as usize)<<16 | pt.x as u16 as usize) as isize
    }).unwrap();
    // Move off the parent inside the delay: a pending hover cannot open the abandoned row.
    send(WM_MOUSEMOVE,0,xy(0,0));send(WM_MOUSEMOVE,0,xy(0,1));
    std::thread::sleep(Duration::from_millis(HOVER_MS as u64+15));send(WM_TIMER,HOVER_TIMER,0);
    assert_eq!(count(),0);
    send(WM_MOUSEMOVE,0,xy(0,0));std::thread::sleep(Duration::from_millis(HOVER_MS as u64+15));send(WM_TIMER,HOVER_TIMER,0);
    assert_eq!(count(),1);assert_eq!(pane(1,|m|m.items[0].text.clone()).unwrap(),"Наборы символов");
    let p=xy(1,0);send(WM_LBUTTONDOWN,0,p);send(WM_LBUTTONUP,0,p);assert_eq!(count(),2);
    assert_eq!(pane(2,|m|m.items[1].text.clone()).unwrap(),"Western");
    send(WM_KEYDOWN,VK_LEFT.0 as usize,0);assert_eq!(count(),1);
    send(WM_KEYDOWN,VK_RIGHT.0 as usize,0);assert_eq!(count(),2);
    send(WM_KEYDOWN,VK_ESCAPE.0 as usize,0);assert_eq!(count(),1);
    send(WM_KEYDOWN,VK_RIGHT.0 as usize,0);send(WM_KEYDOWN,VK_RETURN.0 as usize,0);
    assert!(!is_open());assert_eq!(count(),0);
}
