//! AquaShell's independent rounded-square appearance renderer.
//! All artwork comes from the original application/shortcut/pack icon.
//! No external artwork, binary resource patching, or process injection.
use super::{Icon, alpha_box, crop_icon, draw_centered, mask_squircle, system_squircle};
use std::collections::{VecDeque,HashMap};

#[derive(Clone,Copy,Debug,Eq,PartialEq,Hash)]
pub enum IconMode { Normal, Light, Dark, Tinted }
impl IconMode {
    pub fn parse(s:&str)->Option<Self>{match s{"normal"=>Some(Self::Normal),"light"=>Some(Self::Light),"dark"=>Some(Self::Dark),"tinted"=>Some(Self::Tinted),_=>None}}
    pub fn key(self)->&'static str{match self{Self::Normal=>"normal",Self::Light=>"light",Self::Dark=>"dark",Self::Tinted=>"tinted"}}
}
#[derive(Clone,Copy,Debug,Eq,PartialEq,Hash)]
pub struct IconLook{pub mode:IconMode,pub accent:[u8;3]}
pub const DEFAULT_ACCENT:[u8;3]=[36,114,234];
impl IconLook{
    pub const NORMAL:Self=Self{mode:IconMode::Normal,accent:DEFAULT_ACCENT};
    pub fn load()->Self{
        let mode=crate::setting("icon_appearance_mode").as_deref().and_then(IconMode::parse).unwrap_or(IconMode::Normal);
        let accent=if crate::setting("icon_accent_source").as_deref()==Some("custom"){
            crate::setting("icon_custom_color").as_deref().and_then(parse_rgb).unwrap_or(DEFAULT_ACCENT)
        }else{windows_accent()};
        Self{mode,accent}
    }
    pub fn cache_tag(self)->String{format!("{}-{:02x}{:02x}{:02x}",self.mode.key(),self.accent[0],self.accent[1],self.accent[2])}
    pub fn active(self,square:bool)->bool{square||self.mode!=IconMode::Normal}
}
pub fn parse_rgb(s:&str)->Option<[u8;3]>{
    let s=s.trim().strip_prefix('#').unwrap_or(s.trim());
    if s.len()!=6 || !s.is_ascii(){return None}
    Some([u8::from_str_radix(&s[..2],16).ok()?,u8::from_str_radix(&s[2..4],16).ok()?,u8::from_str_radix(&s[4..],16).ok()?])
}
pub fn rgb_hex(c:[u8;3])->String{format!("#{:02X}{:02X}{:02X}",c[0],c[1],c[2])}
fn windows_accent()->[u8;3]{
    use windows::core::BOOL;
    use windows::Win32::Graphics::Dwm::DwmGetColorizationColor;
    let mut color=0u32;let mut opaque=BOOL(0);
    if unsafe{DwmGetColorizationColor(&mut color,&mut opaque)}.is_ok(){
        [(color>>16) as u8,(color>>8) as u8,color as u8]
    }else{DEFAULT_ACCENT}
}

/// Documented native Windows color picker. It changes no OS preference.
pub fn choose_custom_color(owner:windows::Win32::Foundation::HWND,initial:[u8;3])->Option<[u8;3]>{
    use windows::Win32::Foundation::HWND;
    #[repr(C)]
    struct ChooseColor{
        size:u32, owner:HWND, instance:isize, result:u32, custom:*mut u32, flags:u32,
        data:isize, hook:isize, template:*const u16
    }
    #[link(name="comdlg32")]
    unsafe extern "system" { fn ChooseColorW(cc:*mut ChooseColor)->i32; }
    let to_ref=|[r,g,b]:[u8;3]|r as u32|(g as u32)<<8|(b as u32)<<16;
    let mut swatches=[0x00ffffff;16];
    swatches[0]=to_ref(initial);swatches[1]=to_ref(DEFAULT_ACCENT);
    let mut cc=ChooseColor{size:std::mem::size_of::<ChooseColor>() as u32,owner,instance:0,result:to_ref(initial),custom:swatches.as_mut_ptr(),flags:0x0001|0x0002|0x0100,data:0,hook:0,template:std::ptr::null()};
    if unsafe{ChooseColorW(&mut cc)}!=0{Some([cc.result as u8,(cc.result>>8) as u8,(cc.result>>16) as u8])}else{None}
}

fn blend(a:[u8;3],b:[u8;3],t:f32)->[u8;3]{
    let t=t.clamp(0.0,1.0); std::array::from_fn(|i|(a[i] as f32+(b[i] as f32-a[i] as f32)*t).round() as u8)
}
fn lum(c:[u8;3])->f32{
    let linear=|x:u8|{let v=x as f32/255.0;if v<=0.04045 {v/12.92}else{((v+0.055)/1.055).powf(2.4)}};
    0.2126*linear(c[0])+0.7152*linear(c[1])+0.0722*linear(c[2])
}
fn contrast(a:[u8;3],b:[u8;3])->f32{let (a,b)=(lum(a),lum(b));(a.max(b)+0.05)/(a.min(b)+0.05)}
fn sat(c:[u8;3])->u8{c.into_iter().max().unwrap_or(0)-c.into_iter().min().unwrap_or(0)}
fn straight(p:&[u8])->[u8;3]{
    let a=p[3] as u32;if a==0{return [0;3]}
    [p[2],p[1],p[0]].map(|x|((x as u32*255+a/2)/a).min(255) as u8)
}
fn color_set(p:&mut [u8],c:[u8;3]){let a=p[3] as u32;for (i,v) in [c[2],c[1],c[0]].into_iter().enumerate(){p[i]=((v as u32*a+127)/255) as u8}}
fn distance(a:[u8;3],b:[u8;3])->u32{a.into_iter().zip(b).map(|(x,y)|x.abs_diff(y) as u32).sum()}

#[derive(Clone)]
struct Artwork{icon:Icon,backdrop:Option<[u8;3]>}
/// If a dominant flat tile/disk is present, extract only the border-connected
/// background. Keep complex brand artwork whole; do not strip one arbitrary
/// color segment from a multicolored mark.
fn extract_glyph(ic:&Icon)->Artwork{
    let w=ic.w as usize;let h=ic.h as usize;
    let mut fallback=Artwork{icon:ic.clone(),backdrop:None};
    if w<16||h<16{return fallback}
    let mut boundary=Vec::new();let mut bins:HashMap<u16,(u32,[u64;3])>=HashMap::new();let mut opaque=0usize;
    let alpha=|x:usize,y:usize|ic.pixels[(y*w+x)*4+3];
    for y in 0..h {for x in 0..w{
        let a=alpha(x,y);if a>40{opaque+=1}
        if a<150{continue}
        let near=x==0||y==0||x+1==w||y+1==h||alpha(x.saturating_sub(1),y)<150||alpha((x+1).min(w-1),y)<150||alpha(x,y.saturating_sub(1))<150||alpha(x,(y+1).min(h-1))<150;
        if near{
            let i=y*w+x;boundary.push(i);
            let c=straight(&ic.pixels[i*4..i*4+4]);
            let k=((c[0] as u16>>5)<<6)|((c[1] as u16>>5)<<3)|(c[2] as u16>>5);
            let e=bins.entry(k).or_insert((0,[0;3]));e.0+=1;for j in 0..3{e.1[j]+=c[j] as u64;}
        }
    }}
    let Some((count,sum))=bins.iter().max_by_key(|(k,x)|(x.0,**k)).map(|(_,x)|*x) else{return fallback};
    if count<12||count as f32/(boundary.len() as f32)<0.42{return fallback}
    let bg=sum.map(|v|(v/count as u64) as u8);
    let near_bg=|i:usize|{
        let p=&ic.pixels[i*4..i*4+4];
        if p[3]<12{return false}
        let c=straight(p);distance(c,bg)<100
    };
    let mut removed=vec![false;w*h];let mut q=VecDeque::new();
    for &i in &boundary{if near_bg(i)&&!removed[i]{removed[i]=true;q.push_back(i);}}
    while let Some(i)=q.pop_front(){
        let x=i%w;let y=i/w;
        for j in [if x>0{Some(i-1)}else{None},if x+1<w{Some(i+1)}else{None},if y>0{Some(i-w)}else{None},if y+1<h{Some(i+w)}else{None}].into_iter().flatten(){
            if !removed[j]&&near_bg(j){removed[j]=true;q.push_back(j);}
        }
    }
    let n=removed.iter().filter(|&&b|b).count();
    // Require majority of opaque area and a fairly substantial remaining glyph.
    // Avoid extracting irregular photos or arbitrary multicolor shapes.
    if opaque==0||n*100<opaque*62||n*100>opaque*92{return fallback}
    let mut art=ic.clone();
    // A flat backdrop can also occur in enclosed negative space (e.g. the
    // inside of a ring glyph). Remove that same color after the dominant-tile
    // check, instead of turning holes into opaque solid discs.
    for (i,p) in art.pixels.chunks_exact_mut(4).enumerate(){if removed[i]||near_bg(i){p.fill(0);}}
    let Some((l,t,r,b))=alpha_box(&art,24)else{return fallback};
    if (r-l)<ic.w/7||(b-t)<ic.h/7{return fallback}
    fallback.icon=art;fallback.backdrop=Some(bg);fallback
}
fn palette(look:IconLook)->([u8;3],[u8;3],[u8;3]){
    match look.mode{
        IconMode::Dark=>([42,46,54],[21,23,29],[235,241,248]),
        IconMode::Light=>([255,255,255],[226,233,241],[25,31,43]),
        IconMode::Tinted=>{
            let mut top=blend(look.accent,[255,255,255],0.07);
            let mut bot=blend(look.accent,[0,0,0],0.20);
            let mut ink=blend(look.accent,[255,255,255],0.90);
            let min_light=contrast(ink,top).min(contrast(ink,bot));
            let dark=blend(look.accent,[0,0,0],0.91);
            let min_dark=contrast(dark,top).min(contrast(dark,bot));
            if min_dark>min_light {ink=dark;}
            // Darken/lighten only enough that even extreme user-selected colors
            // retain clean glyph contrast over both ends of a subtle gradient.
            for _ in 0..18 {
                if contrast(ink,top).min(contrast(ink,bot))>=4.5{break}
                let toward=if lum(ink)>0.5{[0,0,0]}else{[255,255,255]};
                top=blend(top,toward,0.06);bot=blend(bot,toward,0.06);
            }
            (top,bot,ink)
        }
        IconMode::Normal=>([0,0,0],[0,0,0],[255,255,255])
    }
}

fn fit_art(icon:Icon,side:u32)->Option<Icon>{
    if icon.w==0||icon.h==0||side==0{return None}
    if icon.w==side&&icon.h==side{return Some(icon)}
    // The palette itself is independent of COM/WIC. Area averaging for shrinking
    // and bilinear interpolation for enlargement preserve premultiplied edges.
    let scale=side as f32/icon.w.max(icon.h) as f32;
    let nw=((icon.w as f32*scale).round() as u32).clamp(1,side);
    let nh=((icon.h as f32*scale).round() as u32).clamp(1,side);
    let mut out=Icon{w:side,h:side,pixels:vec![0;side as usize*side as usize*4]};
    let ox=(side-nw)/2;let oy=(side-nh)/2;
    for y in 0..nh{for x in 0..nw{
        let pos=(((y+oy)*side+x+ox)*4) as usize;
        if nw<=icon.w&&nh<=icon.h{
            let l=x as f32*icon.w as f32/nw as f32;
            let r=(x+1) as f32*icon.w as f32/nw as f32;
            let t=y as f32*icon.h as f32/nh as f32;
            let b=(y+1) as f32*icon.h as f32/nh as f32;
            let mut sum=[0.0f32;4];let mut weights=0.0f32;
            for sy in t.floor() as u32..(b.ceil() as u32).min(icon.h){
                let dy=(b.min(sy as f32+1.0)-t.max(sy as f32)).max(0.0);
                for sx in l.floor() as u32..(r.ceil() as u32).min(icon.w){
                    let dx=(r.min(sx as f32+1.0)-l.max(sx as f32)).max(0.0);
                    let weight=dx*dy;let i=((sy*icon.w+sx)*4) as usize;
                    for c in 0..4{sum[c]+=icon.pixels[i+c] as f32*weight;}
                    weights+=weight;
                }
            }
            if weights>0.0 {for c in 0..4{out.pixels[pos+c]=(sum[c]/weights).round() as u8;}}
            let alpha=out.pixels[pos+3];
            for v in &mut out.pixels[pos..pos+3]{*v=(*v).min(alpha);}
            continue;
        }
        let sy=(((y as f32+0.5)*icon.h as f32/nh as f32)-0.5).clamp(0.0,(icon.h-1) as f32);
        let sx=(((x as f32+0.5)*icon.w as f32/nw as f32)-0.5).clamp(0.0,(icon.w-1) as f32);
        let y0=sy.floor() as u32;let y1=(y0+1).min(icon.h-1);let x0=sx.floor() as u32;let x1=(x0+1).min(icon.w-1);
        let fy=sy-y0 as f32;let fx=sx-x0 as f32;
        for c in 0..4{
            let at=|xx:u32,yy:u32|icon.pixels[((yy*icon.w+xx)*4) as usize+c] as f32;
            let a=at(x0,y0)*(1.0-fx)+at(x1,y0)*fx;
            let b=at(x0,y1)*(1.0-fx)+at(x1,y1)*fx;
            out.pixels[pos+c]=(a*(1.0-fy)+b*fy).round() as u8;
        }
        let alpha=out.pixels[pos+3];
        for v in &mut out.pixels[pos..pos+3]{*v=(*v).min(alpha);}
    }}
    Some(out)
}
/// Render a single premultiplied BGRA source. Output dimensions are unchanged
/// for square icons, and otherwise normalized to the largest side.
pub fn render(icon:Icon,look:IconLook,square:bool)->Icon{
    if look.mode==IconMode::Normal{return if square{system_squircle(icon)}else{icon}}
    if icon.w==0||icon.h==0||icon.w.max(icon.h)>2048||icon.pixels.len()!=(icon.w as usize*icon.h as usize*4){return icon}
    let side=icon.w.max(icon.h);
    if side<16{return icon}
    let base=fit_art(icon.clone(),side).unwrap_or(icon);
    let artwork=extract_glyph(&base);
    let (top,bot,ink)=palette(look);
    let bg=blend(top,bot,0.5);
    let Some(bounds)=alpha_box(&artwork.icon,12)else{return base};
    let mut glyph=crop_icon(&artwork.icon,bounds);
    let complex=artwork.backdrop.is_none();
    let mut lo=1.0f32;let mut hi=0.0f32;
    for p in glyph.pixels.chunks_exact(4).filter(|p|p[3]>160){
        let l=lum(straight(p));lo=lo.min(l);hi=hi.max(l);
    }
    for p in glyph.pixels.chunks_exact_mut(4){
        if p[3]==0{continue}
        let old=straight(p);
        let c=match look.mode{
            IconMode::Tinted=>{
                // Monochrome tint, with gentle original luminance distinctions
                // for multicolored fallback symbols (e.g. a three-part circle).
                let t=if complex&&hi-lo>0.15{(1.0-(lum(old)-lo)/(hi-lo)).clamp(0.0,1.0)*0.38+0.02}
                      else if complex{0.10}else{(1.0-lum(old))*0.07};
                let mut c=blend(ink,bg,t);
                for _ in 0..8{if contrast(c,bg)>=3.2{break}c=blend(c,ink,0.25);}
                c
            }
            IconMode::Dark|IconMode::Light=>{
                let mut color=old;
                if let Some(backdrop)=artwork.backdrop{
                    if sat(old)<34&&sat(backdrop)>46{color=backdrop;}
                }
                // Restore readability for white-on-light / dark-on-dark glyphs.
                // Keep chroma and shape; contrast adjustment is only as much as needed.
                for _ in 0..8 {
                    if contrast(color,bg)>=(if complex{1.8}else{3.2}){break}
                    color=blend(color,ink,0.12);
                }
                color
            }
            IconMode::Normal=>old,
        };
        color_set(p,c);
    }
    let inner=((side as f32)*(if artwork.backdrop.is_some(){0.64}else{0.72})).round().max(8.0) as u32;
    let Some(glyph)=fit_art(glyph,inner)else{return base};
    let mut out=Icon{w:side,h:side,pixels:vec![0;side as usize*side as usize*4]};
    draw_centered(&mut out,&glyph,|y|{
        let [r,g,b]=blend(top,bot,y as f32/(side-1) as f32);[b,g,r]
    });
    // Small inner highlight makes flat tiles feel finished, without painting
    // borders into transparent corners or interfering with the glyph.
    for y in 1..side.min(5){for x in (side/5)..(side-side/5){
        let i=((y*side+x)*4) as usize;
        let p=&mut out.pixels[i..i+4];
        for c in 0..3 {p[c]=p[c].saturating_add(if look.mode==IconMode::Dark{5}else{3});}
    }}
    mask_squircle(&mut out);
    out
}

#[cfg(test)]
mod tests{
    use super::*;
    fn sample(n:u32,kind:u32)->Icon{
        let mut pixels=vec![0u8;(n*n*4) as usize];
        for y in 0..n{for x in 0..n{
            let u=x as f32/n as f32;let v=y as f32/n as f32;
            let (r,g,b,a)=match kind{
                0=>{let disk=(u-0.5).powi(2)+(v-0.5).powi(2)<0.205;let glyph=(u>0.27&&u<0.73&&v>0.46&&v<0.55)||(u>0.48&&u<0.56&&v>0.28&&v<0.73);if disk&&(glyph){(250,251,254,255)}else if disk{(27,136,224,255)}else{(0,0,0,0)}}
                1=>{let tile=u>0.03&&u<0.97&&v>0.03&&v<0.97;let ring=((u-0.5).powi(2)+(v-0.5).powi(2)).sqrt();if tile&&ring>0.21&&ring<0.30{(250,250,250,255)}else if tile{(222,60,101,255)}else{(0,0,0,0)}}
                2=>{let d=(u-0.5).hypot(v-0.5);if d<0.14{(44,118,232,255)}else if d<0.42&&v<0.50{(245,179,42,255)}else if d<0.42&&u<0.50{(39,194,107,255)}else if d<0.42{(228,67,61,255)}else{(0,0,0,0)}}
                _=>{if u>0.27&&u<0.73&&v>0.25&&v<0.75&&(u+v>0.73)&&(u+v<1.28){(130,87,244,255)}else{(0,0,0,0)}}
            };
            let i=((y*n+x)*4) as usize;pixels[i..i+4].copy_from_slice(&[b,g,r,a]);
        }}
        Icon{w:n,h:n,pixels}
    }
    #[test]fn parse_and_cache_key_are_mode_color_specific(){
        assert_eq!(parse_rgb("#34A3ff"),Some([52,163,255]));
        assert!(parse_rgb("#123").is_none());assert!(parse_rgb("ж12345").is_none());
        let a=IconLook{mode:IconMode::Tinted,accent:[10,99,240]};
        assert_ne!(a.cache_tag(),IconLook{accent:[9,99,240],..a}.cache_tag());
        assert_ne!(a.cache_tag(),IconLook{mode:IconMode::Dark,..a}.cache_tag());
    }
    #[test]fn uniform_background_extraction_preserves_complex_mark(){
        let flat=extract_glyph(&sample(96,0));assert!(flat.backdrop.is_some());
        let complex=extract_glyph(&sample(96,2));assert!(complex.backdrop.is_none());
    }
    #[test]fn flat_background_removal_preserves_ring_negative_space(){
        let art=extract_glyph(&sample(96,1));
        assert!(art.backdrop.is_some());
        assert_eq!(art.icon.pixels[((48*96+48)*4+3) as usize],0);
    }
    #[test]fn transparent_corners_and_premultiplied_pixel_contract(){
        for mode in [IconMode::Light,IconMode::Dark,IconMode::Tinted]{
            let ic=render(sample(96,0),IconLook{mode,accent:[41,127,240]},false);
            assert_eq!(ic.w,96);assert_eq!(&ic.pixels[..4],&[0,0,0,0]);
            assert!(ic.pixels.chunks_exact(4).all(|p|p[..3].iter().all(|&c|c<=p[3])));
            assert_eq!(ic.pixels[((48*96+48)*4+3) as usize],255);
        }
    }
    #[test]fn tinted_palette_handles_extreme_custom_rgb(){
        for color in [[0,0,0],[255,255,255],[0,0,255],[255,255,0],[255,0,0],[42,118,233],[22,177,70]]{
            let (top,bot,glyph)=palette(IconLook{mode:IconMode::Tinted,accent:color});
            assert!(contrast(glyph,top)>=4.5&&contrast(glyph,bot)>=4.5,"contrast failed {color:?}");
        }
    }

    #[test]fn normal_off_is_unchanged_and_modes_differ(){
        let a=sample(96,1);assert_eq!(render(a.clone(),IconLook::NORMAL,false).pixels,a.pixels);
        let dark=render(a.clone(),IconLook{mode:IconMode::Dark,accent:DEFAULT_ACCENT},false);
        let light=render(a.clone(),IconLook{mode:IconMode::Light,accent:DEFAULT_ACCENT},false);
        let tint=render(a,IconLook{mode:IconMode::Tinted,accent:DEFAULT_ACCENT},false);
        assert!(light.pixels!=dark.pixels,"light must differ from dark");assert!(tint.pixels!=dark.pixels,"tint must differ from dark");
    }
    #[test]fn render_preview_sheet(){
        use windows::Win32::System::Com::{CoInitializeEx,CoUninitialize,COINIT_APARTMENTTHREADED};
        unsafe{CoInitializeEx(None,COINIT_APARTMENTTHREADED).ok().unwrap();}
        let dir=std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("preview-tint");
        std::fs::create_dir_all(&dir).unwrap();
        let size=144;let (w,h)=(size*5,size*4);
        let looks=[
            IconLook::NORMAL,
            IconLook{mode:IconMode::Light,accent:DEFAULT_ACCENT},
            IconLook{mode:IconMode::Dark,accent:DEFAULT_ACCENT},
            IconLook{mode:IconMode::Tinted,accent:[34,112,239]},
            IconLook{mode:IconMode::Tinted,accent:[206,70,139]},
        ];
        let compose=|sources:Vec<Icon>,name:&str|{
            let mut sheet=Icon{w,h,pixels:vec![0;(w*h*4) as usize]};
            for (row,original) in sources.into_iter().enumerate(){
                for (col,look) in looks.into_iter().enumerate(){
                    let source=fit_art(original.clone(),size).unwrap();
                    let ic=render(source,look,true);
                    for y in 0..size{
                        let dst=((row as u32*size+y)*w+col as u32*size) as usize*4;
                        let a=(y*size*4) as usize;
                        sheet.pixels[dst..dst+size as usize*4].copy_from_slice(&ic.pixels[a..a+size as usize*4]);
                    }
                }
            }
            assert!(super::super::save_png(&sheet,&dir.join(name).to_string_lossy()));
        };
        compose((0..4).map(|row|sample(size,row)).collect(),"palette-fixtures.png");
        unsafe{CoUninitialize();}
    }

}
