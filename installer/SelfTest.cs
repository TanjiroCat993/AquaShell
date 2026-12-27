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
