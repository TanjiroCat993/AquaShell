#if QA
using System;
using System.Collections.Generic;
using System.Drawing;
using System.Drawing.Imaging;
using System.IO;
using System.Linq;
using System.Text;
using System.Windows.Forms;
namespace AquaInstaller {
internal sealed class FakeHost:IHost {
    public bool AutoStart {get;set;}
    public bool Registered,Link,Restored,Closed,Launched,FailMeta,FailClear,FailRestore,OtherRun;
    public void Validate(Layout l,bool installing,bool auto){l.Validate();}
    public object Save(Layout l){return new[]{AutoStart,Registered,Link,OtherRun};}
    public void Rollback(Layout l,object s){var v=(bool[])s;AutoStart=v[0];Registered=v[1];Link=v[2];OtherRun=v[3];}
    public void CloseShell(Layout l){Closed=true;}
    public void RestoreIntegration(Layout l,bool claude){if(!Closed)throw new Exception("restore before exit");if(FailRestore)throw new IOException("restore failed 4");Restored=true;}
    public void SetMetadata(Layout l,string version,bool auto,long bytes){Registered=true;AutoStart=auto;Link=true;if(FailMeta)throw new IOException("metadata failure");}
    public void ClearMetadata(Layout l){if(!Restored)throw new Exception("removal before restore");Registered=false;Link=false;if(!OtherRun)AutoStart=false;if(FailClear)throw new IOException("cleanup failed");}
    public void Launch(Layout l){Launched=true;}
}
internal static class SelfTest {
    static int passes;
    static List<string> results=new List<string>();
    static void Check(bool b,string text){if(!b)throw new Exception("FAIL "+text);passes++;results.Add("PASS "+text);}
    static void Expect(Action a,string text){bool stopped=false;try{a();}catch(IOException){stopped=true;}catch(InvalidDataException){stopped=true;}Check(stopped,text);}
    static Layout NewLayout(string basePath,string n) {string b=Path.Combine(basePath,n);return new Layout(Path.Combine(b,"Local Data"),Path.Combine(b,"Start Menu"));}
    static Dictionary<string,byte[]> Bytes(string seed){return Spec.Names.ToDictionary(n=>n,n=>Encoding.UTF8.GetBytes(seed+n),StringComparer.Ordinal);}
    static Action<int,string> Quiet=(p,s)=>{};
    public static int Run(string reportDir){
        Layout.SafePath(reportDir);
        Directory.CreateDirectory(reportDir);
        string area=Path.Combine(reportDir,"test-"+Guid.NewGuid().ToString("N"));
        Layout.SafePath(area);Directory.CreateDirectory(area);
        try{
#if !UNINSTALLER
            var resources=Payload.Load();Check(resources.Count==5&&resources["aqua_shell.exe"].Length>1000,"embedded payload SHA+PE validated");
#endif
            Layout l=NewLayout(area,"основная проверка");FakeHost h=new FakeHost();var eng=new Engine(l,h);
            var personal=Path.Combine(Path.GetDirectoryName(l.Programs),"AquaShell");Directory.CreateDirectory(personal);var settings=Path.Combine(personal,"settings.txt");File.WriteAllText(settings,"custom-icons=true");
            var portable=Path.Combine(area,"portable.exe");File.WriteAllText(portable,"portable-original");
            eng.Install(Bytes("v1"),"0.9.1",true,Quiet);
            Check(h.Closed&&h.AutoStart&&h.Registered&&h.Link,"install closes shell and registers startup, ARP and shortcut");
            Check(File.Exists(l.App)&&Ownership.Parse(l,false).Version=="0.9.1","manifest and install files verified");
            Check(File.ReadAllText(settings)=="custom-icons=true"&&File.ReadAllText(portable)=="portable-original","personal settings and portable untouched");
            eng.Launch();Check(h.Launched,"launch through host");
            var oldHash=Spec.Hash(l.App);
            h.FailMeta=true;Expect(()=>eng.Install(Bytes("broken"),"0.9.2",false,Quiet),"failed upgrade rolls back");
            Check(Spec.Hash(l.App)==oldHash&&Ownership.Parse(l,false).Version=="0.9.1"&&h.AutoStart&&h.Registered&&h.Link,"version, bytes and metadata rolled back");
            h.FailMeta=false;
            var extra=Path.Combine(l.Root,"user-own.txt");File.WriteAllText(extra,"preserve");
            eng.Install(Bytes("v2"),"0.9.2",false,Quiet);
            Check(Spec.Hash(l.App)!=oldHash&&Ownership.Parse(l,false).Version=="0.9.2"&&!h.AutoStart,"upgrade replaces owned files only");
            Check(File.ReadAllText(extra)=="preserve","unknown file preserved on upgrade");
            h.FailRestore=true;
            Expect(()=>eng.Uninstall(true,Quiet),"uninstall stops on failed icon restore");
            Check(File.Exists(l.App)&&h.Registered&&File.Exists(l.FileAt(Spec.Manifest)),"failed restore keeps program and ARP");
            h.FailRestore=false;h.FailClear=true;
            Expect(()=>eng.Uninstall(true,Quiet),"cleanup failure rolls back");
            Check(Ownership.Parse(l,false).Version=="0.9.2"&&h.Registered&&h.Restored,"files restored after cleanup failure");
            h.FailClear=false;h.OtherRun=true;h.AutoStart=true;
            eng.Uninstall(true,Quiet);
            Check(!File.Exists(l.App)&&!File.Exists(l.FileAt(Spec.Manifest))&&!h.Registered&&!h.Link,"successful uninstall removes only owned files");
            Check(h.AutoStart&&h.OtherRun&&File.ReadAllText(extra)=="preserve"&&File.ReadAllText(settings)=="custom-icons=true"&&File.ReadAllText(portable)=="portable-original","uninstall preserves extra files, custom profile and unrelated startup");
            var l2=NewLayout(area,"unknown");Directory.CreateDirectory(l2.Root);File.WriteAllText(l2.App,"not-owned");
            Expect(()=>new Engine(l2,new FakeHost()).Install(Bytes("x"),"0.9.1",true,Quiet),"unowned destination refused");
            Check(File.ReadAllText(l2.App)=="not-owned","unowned binary unchanged");
            var l3=NewLayout(area,"tamper");var e3=new Engine(l3,new FakeHost());e3.Install(Bytes("orig"),"0.9.1",true,Quiet);File.WriteAllText(l3.App,"modified");
            Expect(()=>e3.Uninstall(false,Quiet),"modified owned file refused, not deleted");
            Check(File.ReadAllText(l3.App)=="modified","modified file unchanged");
            var l4=NewLayout(area,"empty");
            var e4=new Engine(l4,new FakeHost());e4.Install(Bytes("q"),"0.9.1",false,Quiet);e4.Uninstall(false,Quiet);
            Check(!Directory.Exists(l4.Root),"empty directory removed non-recursively");
            Check(Path.GetFullPath(l.Shortcut).StartsWith(Path.GetFullPath(area)+Path.DirectorySeparatorChar,StringComparison.OrdinalIgnoreCase),
                "real link is confined to the synthetic QA area");
            Layout.SafePath(l.Shortcut);
            WindowsHost.CreateLink(l);Check(Spec.Eq(WindowsHost.ReadLink(l.Shortcut),l.App),"real WScript link target verified in isolated test directory");
            var metadata=WindowsHost.BuildArpData(l,"0.9.2",3210);
            Check((string)metadata["UninstallString"]==Spec.Quote(l.Uninstaller)+" --uninstall"&&(string)metadata["DisplayIcon"]==Spec.Quote(l.FileAt("AquaShell.ico"))+",0","quoted Unicode uninstall/display icon");
            Check((string)metadata["DisplayName"]=="AquaShell"&&(string)metadata["DisplayVersion"]=="0.9.2"&&(int)metadata["EstimatedSize"]==4&&(int)metadata["NoModify"]==1&&(int)metadata["NoRepair"]==1,"Windows ARP entries and size correct");
            Check(Spec.Eq(Spec.ParseRun(Spec.Quote(l.App)),l.App)&&Spec.Eq(Spec.ParseRun(Spec.Quote(l.App)+" --startup"),l.App)&&Spec.ParseRun(Spec.Quote(l.App)+" --startup --extra")==null&&Spec.ParseRun("not-AquaShell") ==null&&Spec.ParseRun(Spec.Quote(l.App)+" --extra")==null,"startup parsing refuses foreign commands");
            Check(!results.Any(s=>s.StartsWith("FAIL")),"no registry or live process invoked in fake-host suite");
            results.Add("TOTAL "+passes+" passed");
            File.WriteAllLines(Path.Combine(reportDir,"self-test.txt"),results,Spec.Utf8);
            return 0;
        }catch(Exception ex){results.Add(ex.ToString());File.WriteAllLines(Path.Combine(reportDir,"self-test.txt"),results,Spec.Utf8);return 1;}
    }
    static IEnumerable<Control> Descendants(Control parent) {
        foreach(Control child in parent.Controls) {
            yield return child;
            foreach(Control item in Descendants(child))yield return item;
        }
    }
    static bool HasVariedPixels(Bitmap image) {
        var colors=new HashSet<int>();
        for(int y=0;y<image.Height;y+=Math.Max(1,image.Height/30))
            for(int x=0;x<image.Width;x+=Math.Max(1,image.Width/30))
                colors.Add(image.GetPixel(x,y).ToArgb());
        return colors.Count>=12;
    }
    static void CheckPreview(bool condition,string name,List<string> report) {
        report.Add((condition?"PASS ":"FAIL ")+name);
        if(!condition)throw new InvalidOperationException(name);
    }
    // These Win32 calls receive ONLY HWNDs belonging to the private QA form.
    // No desktop/screen DC, screen capture, pointer movement, or global input.
    [System.Runtime.InteropServices.DllImport("user32.dll",SetLastError=true)]
    static extern bool PrintWindow(IntPtr hwnd,IntPtr hdc,uint flags);
    [System.Runtime.InteropServices.DllImport("user32.dll",CharSet=System.Runtime.InteropServices.CharSet.Unicode)]
    static extern IntPtr SendMessage(IntPtr hwnd,uint msg,IntPtr wp,IntPtr lp);
    const uint WM_PRINTCLIENT=0x0318, WM_MOUSEMOVE=0x0200, WM_MOUSELEAVE=0x02A3;
    const int PRF_CLIENT=0x4, PRF_ERASEBKGND=0x8, PRF_CHILDREN=0x10;
    static void PaintPump() {
        for(int i=0;i<3;i++){Application.DoEvents();System.Threading.Thread.Sleep(10);}
    }
    static Bitmap PrintQaControl(Control c,bool wholeWindow) {
        if(!QaDesktop.IsAttached||!c.IsHandleCreated||!c.Visible)throw new InvalidOperationException("QA HWND required");
        var b=new Bitmap(c.ClientSize.Width,c.ClientSize.Height,PixelFormat.Format32bppRgb);
        bool success=true;
        using(var g=Graphics.FromImage(b)) {
            g.Clear(Color.Magenta);
            IntPtr dc=g.GetHdc();
            try {
                if(wholeWindow)success=PrintWindow(c.Handle,dc,1);
                else SendMessage(c.Handle,WM_PRINTCLIENT,dc,(IntPtr)(PRF_CLIENT|PRF_ERASEBKGND|PRF_CHILDREN));
            }finally{g.ReleaseHdc(dc);}
        }
        if(!success){b.Dispose();throw new InvalidOperationException("PrintWindow failed on isolated QA HWND");}
        return b;
    }
    static Rectangle QaRegion(Form form,Control c) {
        // Screen coordinates are used only for the mapping of known QA HWNDs,
        // never as a capture location or external pointer position.
        var p=form.PointToClient(c.PointToScreen(Point.Empty));
        var r=new Rectangle(p,c.ClientSize);r.Inflate(-3,-3);
        return Rectangle.Intersect(form.ClientRectangle,r);
    }
    static double ChangedRatio(Bitmap a,Bitmap b,Rectangle r) {
        r=Rectangle.Intersect(r,new Rectangle(Point.Empty,a.Size));
        r=Rectangle.Intersect(r,new Rectangle(Point.Empty,b.Size));
        if(r.Width<4||r.Height<4)throw new InvalidOperationException("Empty comparison region");
        int total=0,changed=0;
        for(int y=r.Top;y<r.Bottom;y+=3)for(int x=r.Left;x<r.Right;x+=3){
            var p=a.GetPixel(x,y);var q=b.GetPixel(x,y);total++;
            if(Math.Abs(p.R-q.R)+Math.Abs(p.G-q.G)+Math.Abs(p.B-q.B)>12)changed++;
        }
        return changed/(double)Math.Max(1,total);
    }
    static bool HasContent(Bitmap b,Rectangle r) {
        var colors=new HashSet<int>();int samples=0,missing=0;
        r=Rectangle.Intersect(r,new Rectangle(Point.Empty,b.Size));
        for(int y=r.Top;y<r.Bottom;y+=3)for(int x=r.Left;x<r.Right;x+=3){
            int color=b.GetPixel(x,y).ToArgb();colors.Add(color);samples++;
            if(color==Color.Magenta.ToArgb())missing++;
        }
        return samples>0&&missing==0&&colors.Count>=5;
    }
    static double FooterAccentLeak(Bitmap b,Rectangle row,Rectangle button) {
        // Sample an accent area away from the button text/corner and examine
        // the checkbox's text/background area, excluding the actual tick box.
        Color accent=b.GetPixel(button.Left+button.Width/6,button.Top+button.Height/3);
        int start=row.Left+Math.Max(25,row.Height*2),count=0,near=0;
        for(int y=row.Top;y<row.Bottom;y+=3)for(int x=start;x<row.Right;x+=3){
            var c=b.GetPixel(x,y);count++;
            if(Math.Abs(c.R-accent.R)+Math.Abs(c.G-accent.G)+Math.Abs(c.B-accent.B)<38)near++;
        }
        return near/(double)Math.Max(1,count);
    }
    static void CheckOpaqueOwners(Wizard w,string name,List<string> report) {
        // This deterministic source/runtime invariant deliberately fails the
        // released transparent custom controls even if PrintWindow's full
        // synchronous painting cannot reproduce the live invalidation bug.
        var owners=Descendants(w).Where(c=>c is Button||c is CheckBox||c is Label||
            c.GetType().Name=="GlassCard"||c.GetType().Name=="BrandBadge"||c.GetType().Name=="GlassProgressBar").ToList();
        string[] transparent=owners.Where(c=>c.BackColor.A!=255).Select(c=>c.GetType().Name+":"+c.Text).ToArray();
        CheckPreview(owners.Count>=6&&transparent.Length==0,name+" opaque local backgrounds: "+String.Join("; ",transparent),report);
    }
    static void InvalidateEach(Wizard w) {
        var controls=Descendants(w).Where(c=>c.Visible&&c.IsHandleCreated).ToList();
        foreach(var c in controls.AsEnumerable().Reverse()){
            c.Invalidate();c.Update();PaintPump();
        }
        foreach(var c in controls.Where(c=>c.Controls.Count>0)){c.Invalidate(false);c.Update();}
        w.Invalidate(false);w.Update();PaintPump();
    }
    static void RecordInvariant(Bitmap before,Bitmap after,Rectangle region,string name,List<string> report) {
        double changed=ChangedRatio(before,after,region);
        report.Add("INFO "+name+" changed="+changed.ToString("P2",System.Globalization.CultureInfo.InvariantCulture));
        CheckPreview(changed<0.015,name+" invariant",report);
    }
    static void StressFixture(string dir,string mode,int dpi,List<string> report) {
        var l=NewLayout(dir,"paint-fixture-"+mode+"-"+dpi+"-"+Guid.NewGuid().ToString("N"));
        var h=new FakeHost{AutoStart=true};
        var engine=new Engine(l,h);
        bool remove=mode=="uninstall";
        // An upgrade/uninstall fixture uses synthetic bytes in the QA tree and
        // FakeHost only, never a real installer payload or WindowsHost.
        if(mode!="setup")engine.Install(Bytes("synthetic-paint-fixture"),"0.9.0",true,Quiet);
        using(var w=new Wizard(engine,remove,true)) {
            using(Bitmap bootstrap=w.RenderStagePreview("initial",dpi)){}
            if(!QaDesktop.IsAttached||!w.IsHandleCreated||!w.Visible)throw new InvalidOperationException("Isolated visible QA HWND required");
            string name=mode+"-"+dpi;
            var rows=Descendants(w).OfType<CheckBox>().Where(c=>c.Visible).ToList();
            var primary=w.AcceptButton as Control;
            CheckPreview(primary!=null&&rows.Count>0,name+" real interactive HWNDs",report);
            CheckPreview(mode!="upgrade"||primary.Text=="Обновить",name+" update button exercised",report);
            CheckOpaqueOwners(w,name,report);
            // Capture the HWND after WM_PAINT, not the DrawToBitmap preview.
            InvalidateEach(w);
            var buttonRect=QaRegion(w,primary);
            using(Bitmap baseline=PrintQaControl(w,true)) {
                baseline.Save(Path.Combine(dir,"paint-"+name+"-baseline.png"),ImageFormat.Png);
                CheckPreview(HasVariedPixels(baseline)&&rows.All(c=>HasContent(baseline,QaRegion(w,c))),name+" parent HWND captures actual row content",report);
                foreach(var row in rows) {
                    var r=QaRegion(w,row);
                    CheckPreview(FooterAccentLeak(baseline,r,buttonRect)<0.08,name+" no blue footer fill across "+row.Text,report);
                    using(Bitmap child=PrintQaControl(row,false)){
                        CheckPreview(HasContent(child,new Rectangle(Point.Empty,child.Size)),name+" independent checkbox WM_PRINTCLIENT",report);
                    }
                }
                // Independent state changes on footer HWND only. There is NO click,
                // no Enter/Space key, no trigger of AcceptButton/Run().
                for(int pass=0;pass<4;pass++) {
                    primary.Enabled=(pass%2)==0;
                    SendMessage(primary.Handle,WM_MOUSEMOVE,IntPtr.Zero,(IntPtr)((8<<16)|8));
                    primary.Invalidate();primary.Update();PaintPump();
                    using(Bitmap frame=PrintQaControl(w,true)){
                        foreach(var row in rows)RecordInvariant(baseline,frame,QaRegion(w,row),name+" footer invalidate "+pass+" / "+row.Text,report);
                        if(pass==1)frame.Save(Path.Combine(dir,"paint-"+name+"-footer-stress.png"),ImageFormat.Png);
                    }
                    SendMessage(primary.Handle,WM_MOUSELEAVE,IntPtr.Zero,IntPtr.Zero);
                    primary.Invalidate();primary.Update();PaintPump();
                }
                primary.Enabled=true;primary.Focus();primary.Invalidate();primary.Update();PaintPump();
                // Compare other siblings when one checkbox is changed programmatically.
                // This exercises checked/enabled without sending a click or keys.
                foreach(var row in rows){
                    bool checkedBefore=row.Checked,enabledBefore=row.Enabled;
                    using(Bitmap before=PrintQaControl(w,true)){
                        row.Checked=!checkedBefore;row.Enabled=false;row.Invalidate();row.Update();PaintPump();
                        using(Bitmap after=PrintQaControl(w,true)){
                            RecordInvariant(before,after,QaRegion(w,primary),name+" checkbox change / footer",report);
                            foreach(var other in rows.Where(c=>c!=row))RecordInvariant(before,after,QaRegion(w,other),name+" checkbox change / sibling",report);
                        }
                        row.Checked=checkedBefore;row.Enabled=enabledBefore;row.Invalidate();row.Update();PaintPump();
                    }
                }
                // Cover/uncover with another form on THIS private QA desktop.
                // Never activate or bring forward a live user's window.
                using(var cover=new Form{StartPosition=FormStartPosition.Manual,FormBorderStyle=FormBorderStyle.None,ShowInTaskbar=false,BackColor=Color.DimGray}){
                    var origin=w.PointToScreen(new Point(w.ClientSize.Width/6,w.ClientSize.Height/3));
                    cover.Bounds=new Rectangle(origin,new Size(w.ClientSize.Width/2,w.ClientSize.Height/2));
                    cover.Show(w);PaintPump();cover.Hide();PaintPump();
                }
                Point pos=w.Location;
                w.Location=new Point(pos.X+17,pos.Y+11);PaintPump();w.Location=pos;PaintPump();
                Size size=w.ClientSize;
                w.ClientSize=new Size(size.Width+4,size.Height+4);PaintPump();w.ClientSize=size;PaintPump();
                InvalidateEach(w);
                using(Bitmap final=PrintQaControl(w,true)){
                    final.Save(Path.Combine(dir,"paint-"+name+"-final.png"),ImageFormat.Png);
                    foreach(var row in rows){
                        CheckPreview(HasContent(final,QaRegion(w,row)),name+" after cover/move/resize row content",report);
                        RecordInvariant(baseline,final,QaRegion(w,row),name+" after cover/move/resize",report);
                    }
                }
            }
            // Progress state shown by pure preview path, not by Engine operation.
            using(Bitmap progress=w.RenderStagePreview("progress",dpi)){}
            InvalidateEach(w);
            using(Bitmap before=PrintQaControl(w,true)){
                primary.Invalidate();primary.Update();PaintPump();
                using(Bitmap after=PrintQaControl(w,true)){
                    foreach(var row in rows.Where(c=>c.Visible))RecordInvariant(before,after,QaRegion(w,row),name+" progress row / footer repaint",report);
                    after.Save(Path.Combine(dir,"paint-"+name+"-progress.png"),ImageFormat.Png);
                }
            }
        }
    }
    public static int PaintStress(string dir) {
        var report=new List<string>();
        bool safe=false;
        try{
            if(!QaDesktop.IsAttached)throw new InvalidOperationException("Paint stress requires an isolated QA desktop.");
            Layout.SafePath(dir);Directory.CreateDirectory(dir);Layout.SafePath(dir);safe=true;
            report.Add("QA isolated desktop, synthetic FakeHost only; PrintWindow client HWND and WM_PRINTCLIENT child HWND; no desktop capture.");
            report.Add("DPI 96/120/144 simulated geometry; real WinForms HWND invalidation, focus, cover/move/resize and message loop.");
            foreach(string mode in new[]{"setup","upgrade","uninstall"})foreach(int dpi in new[]{96,120,144})StressFixture(dir,mode,dpi,report);
            File.WriteAllLines(Path.Combine(dir,"paint-stress-report.txt"),report,Spec.Utf8);
            return 0;
        }catch(Exception e){
            report.Add(e.ToString());
            if(safe)File.WriteAllLines(Path.Combine(dir,"paint-stress-report.txt"),report,Spec.Utf8);
            return 1;
        }
    }
    public static int Preview(string dir) {
        var report=new List<string>();
        bool safeReport=false;
        try {
            Layout.SafePath(dir);Directory.CreateDirectory(dir);Layout.SafePath(dir);safeReport=true;
            var l=NewLayout(dir,"preview-only");
            report.Add("QA: requested 96/120/144 DPI simulated on isolated desktop; no OS display changes.");
            report.Add("QA: fresh preview-only Wizard and FakeHost for each stage; no Engine.Run/install/uninstall.");
            foreach(bool remove in new[]{false,true}) foreach(string stage in new[]{"initial","progress","complete"}) {
                Size baseline=Size.Empty;
                foreach(int dpi in new[]{96,120,144}) {
                    string mode=remove?"uninstall":"setup";
                    string stem=mode+(stage=="initial"?"":"-"+stage);
                    string name=stem+"-"+dpi;
                    // Never move between states on an already-open form: each
                    // screenshot uses an independently created inert QA form.
                    using(var w=new Wizard(new Engine(l,new FakeHost{AutoStart=!remove}),remove,true))
                    using(Bitmap b=w.RenderStagePreview(stage,dpi)) {
                        b.Save(Path.Combine(dir,name+".png"),ImageFormat.Png);
                        if(dpi==96) {
                            baseline=b.Size;
                            b.Save(Path.Combine(dir,stem+".png"),ImageFormat.Png);
                        }
                        CheckPreview(b.Width>200&&b.Height>200&&HasVariedPixels(b),name+": non-empty preview",report);
                        CheckPreview(Math.Abs(b.Width-baseline.Width*dpi/96.0)<=14 &&
                            Math.Abs(b.Height-baseline.Height*dpi/96.0)<=14,name+": dimensions follow simulated DPI",report);
                        report.Add("INFO "+name+": "+b.Width+"x"+b.Height);
                        string[] errors=w.ValidatePreviewLayout(dpi);
                        CheckPreview(errors!=null&&errors.Length==0,name+": layout/text bounds"+
                            (errors==null?" (no validation)":errors.Length==0?"":": "+String.Join("; ",errors)),report);
                        var interactive=Descendants(w).Where(c=>c is Button||c is CheckBox).ToList();
                        CheckPreview(interactive.Count>=2&&interactive.All(c=>!String.IsNullOrWhiteSpace(c.AccessibleName)&&
                            !String.IsNullOrWhiteSpace(c.Text)),name+": named accessible native controls",report);
                        if(stage=="initial")
                            CheckPreview(interactive.Where(c=>c.Enabled).All(c=>c.TabStop),name+": keyboard tab order enabled",report);
                    }
                }
            }
            File.WriteAllLines(Path.Combine(dir,"preview-report.txt"),report,Spec.Utf8);
            return 0;
        }catch(Exception e){
            report.Add(e.ToString());
            if(safeReport){
                File.WriteAllLines(Path.Combine(dir,"preview-report.txt"),report,Spec.Utf8);
                File.WriteAllText(Path.Combine(dir,"preview-error.txt"),e.ToString(),Spec.Utf8);
            }
            return 1;
        }
    }
}
}
#endif
