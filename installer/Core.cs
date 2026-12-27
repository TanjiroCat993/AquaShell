using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Globalization;
using System.IO;
using System.Linq;
using System.Reflection;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text;
using System.Threading;
using Microsoft.Win32;

namespace AquaInstaller {
internal static class Spec {
    public const string Owner = "AquaShell.TanjiroCat.2026.Setup.v1";
    public const string Manifest = ".aquashell-install-v1";
    public const string RunKey = @"Software\Microsoft\Windows\CurrentVersion\Run";
    public const string ArpKey = @"Software\Microsoft\Windows\CurrentVersion\Uninstall\AquaShell";
    public static readonly string[] Names = { "aqua_shell.exe", "uninstall.exe", "README.md", "AquaShell.ico", "AGENT_STATUS.md" };
    public static readonly string[] AllNames = Names.Concat(new[]{Manifest}).ToArray();
    public static readonly string[] ArpNames = {"AquaShellInstallerOwner","DisplayName","DisplayVersion","Publisher","DisplayIcon","InstallLocation","InstallDate","UninstallString","NoModify","NoRepair","EstimatedSize","URLInfoAbout"};
    public static readonly UTF8Encoding Utf8 = new UTF8Encoding(false, true);
    public static string Quote(string s) { return "\""+s+"\""; }
    public static string Hex(byte[] b) { return BitConverter.ToString(b).Replace("-",""); }
    public static string Hash(byte[] bytes) { using(var h=SHA256.Create()) return Hex(h.ComputeHash(bytes)); }
    public static string Hash(string path) { using(var h=SHA256.Create()) using(var f=new FileStream(path,FileMode.Open,FileAccess.Read,FileShare.Read)) return Hex(h.ComputeHash(f)); }
    public static bool Eq(string a,string b) { return String.Equals(a,b,StringComparison.OrdinalIgnoreCase); }
    public static string ParseRun(object v) {
        string s=v as string; if(String.IsNullOrWhiteSpace(s)) return null;
        s=s.Trim();
        const string startup=" --startup";
        if(s.EndsWith(startup,StringComparison.Ordinal)) {
            s=s.Substring(0,s.Length-startup.Length);
            if(!s.StartsWith("\"")||!s.EndsWith("\""))return null;
        }
        if(s.StartsWith("\"")) { if(s.Length<2||!s.EndsWith("\"")||s.Substring(1,s.Length-2).Contains("\"")) return null; s=s.Substring(1,s.Length-2); }
        if(!Path.IsPathRooted(s)||!Eq(Path.GetFileName(s),"aqua_shell.exe")) return null;
        try { return Path.GetFullPath(s); } catch { return null; }
    }
}
internal sealed class Layout {
    public readonly string Root, Programs, Shortcut;
    public Layout(string local,string menu) {
        if(!Path.IsPathRooted(local)||!Path.IsPathRooted(menu)) throw new InvalidOperationException("Не удалось определить папки пользователя.");
        Programs=Path.GetFullPath(Path.Combine(local,"Programs"));
        Root=Path.GetFullPath(Path.Combine(Programs,"AquaShell"));
        if(!Spec.Eq(Path.GetDirectoryName(Root),Programs)) throw new InvalidOperationException("Неверный путь установки.");
        Shortcut=Path.GetFullPath(Path.Combine(menu,"AquaShell.lnk"));
    }
    public static Layout Real() { return new Layout(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), Environment.GetFolderPath(Environment.SpecialFolder.Programs)); }
    public string FileAt(string name) {
        if(!Spec.AllNames.Contains(name,StringComparer.Ordinal)) throw new InvalidOperationException("Неизвестный файл AquaShell.");
        string result=Path.GetFullPath(Path.Combine(Root,name)); if(!Spec.Eq(Path.GetDirectoryName(result),Root)) throw new InvalidOperationException("Неверный путь файла."); return result;
    }
    public string App { get {return FileAt("aqua_shell.exe");} }
    public string Uninstaller { get {return FileAt("uninstall.exe");} }
    public static void SafePath(string path) {
        string p=Path.GetFullPath(path);
        while(!String.IsNullOrEmpty(p)) {
            try {
                var attrs=File.GetAttributes(p);
                if((attrs&FileAttributes.ReparsePoint)!=0) throw new InvalidOperationException("Ссылка или точка перенаправления в пути: "+p);
            } catch(FileNotFoundException){} catch(DirectoryNotFoundException){}
            string parent=Path.GetDirectoryName(p);
            if(parent==null||Spec.Eq(parent,p))break;
            p=parent;
        }
    }
    public void Validate() {
        SafePath(Root);
        if(File.Exists(Root))throw new IOException("Путь установки занят файлом.");
        foreach(string name in Spec.AllNames) {string path=FileAt(name);SafePath(path); if(Directory.Exists(path))throw new IOException("Путь файла занят папкой: "+name);}
        SafePath(Shortcut);
    }
}
internal sealed class Ownership {
    public string Version;
    public readonly Dictionary<string,string> Hashes=new Dictionary<string,string>(StringComparer.Ordinal);
    public static Ownership Parse(Layout l, bool allowMissing) {
        l.Validate();
        var result=new Ownership();
        string[] lines=File.ReadAllLines(l.FileAt(Spec.Manifest),Spec.Utf8);
        if(lines.Length!=2+Spec.Names.Length || lines[0]!=Spec.Owner || !lines[1].StartsWith("version=") || lines[1].Length>80) throw new InvalidDataException("Некорректная запись о принадлежности установки.");
        result.Version=lines[1].Substring(8);
        System.Version ignored; if(!System.Version.TryParse(result.Version,out ignored))throw new InvalidDataException("Некорректная версия установки.");
        for(int i=2;i<lines.Length;i++) {
            var fields=lines[i].Split('|');
            if(fields.Length!=2||!Spec.Names.Contains(fields[0],StringComparer.Ordinal)||result.Hashes.ContainsKey(fields[0])||fields[1].Length!=64||fields[1].Any(c=>!Uri.IsHexDigit(c)))throw new InvalidDataException("Некорректный список файлов AquaShell.");
            result.Hashes.Add(fields[0],fields[1]);
        }
        foreach(string name in Spec.Names) {
            var path=l.FileAt(name);
            if(!File.Exists(path)) { if(!allowMissing)throw new IOException("Не найден файл "+name+"."); continue;}
            if(!Spec.Eq(result.Hashes[name],Spec.Hash(path)))throw new IOException("Файл "+name+" был изменён. Установщик не станет его перезаписывать или удалять.");
        }
        return result;
    }
    public static byte[] ForPayload(Dictionary<string,byte[]> assets,string version) {
        return Spec.Utf8.GetBytes(Spec.Owner+"\r\nversion="+version+"\r\n"+String.Join("\r\n",Spec.Names.Select(n=>n+"|"+Spec.Hash(assets[n])))+"\r\n");
    }
}
internal static class Payload {
    public static Dictionary<string,byte[]> Load() {
        var result=new Dictionary<string,byte[]>(StringComparer.Ordinal);
        foreach(string name in Spec.Names) {
            using(var s=Assembly.GetExecutingAssembly().GetManifestResourceStream("Payload."+name)) {
                if(s==null)throw new IOException("Этот файл не является комплектным установщиком.");
                using(var m=new MemoryStream()) {s.CopyTo(m);result[name]=m.ToArray();}
            }
        }
        for(int i=0;i<Spec.Names.Length;i++){string name=Spec.Names[i];if(!Spec.Eq(Spec.Hash(result[name]),ReleaseInfo.Hashes[i]))throw new IOException("Контрольная сумма компонента не совпала: "+name);}
        foreach(var name in new[]{"aqua_shell.exe","uninstall.exe"})if(result[name].Length<2||result[name][0]!='M'||result[name][1]!='Z')throw new InvalidDataException("Неверный исполняемый файл: "+name);
        return result;
    }
}
internal sealed class FileTxn {
    readonly Layout land;
    readonly bool existed;
    readonly Dictionary<string,byte[]> before=new Dictionary<string,byte[]>(StringComparer.Ordinal);
    public FileTxn(Layout l) {
        land=l;l.Validate();existed=Directory.Exists(l.Root);
        foreach(string n in Spec.AllNames)before[n]=File.Exists(l.FileAt(n))?File.ReadAllBytes(l.FileAt(n)):null;
    }
    public static void AtomicWrite(string path,byte[] content) {
        Layout.SafePath(path);
        string dir=Path.GetDirectoryName(path); Directory.CreateDirectory(dir);Layout.SafePath(dir);
        string tmp=Path.Combine(dir,".aqua-"+Guid.NewGuid().ToString("N")+".tmp");
        try {
            using(var f=new FileStream(tmp,FileMode.CreateNew,FileAccess.Write,FileShare.None)) {f.Write(content,0,content.Length);f.Flush(true);}
            if(File.Exists(path))File.Replace(tmp,path,null,true);else File.Move(tmp,path);
        } finally {if(File.Exists(tmp))File.Delete(tmp);}
    }
    public void Put(string name,byte[] content) {land.Validate();AtomicWrite(land.FileAt(name),content);}
    public void Remove(string name) {land.Validate();var p=land.FileAt(name);if(File.Exists(p))File.Delete(p);}
    public void Rollback() {
        land.Validate();
        foreach(string n in Spec.AllNames) {
            var p=land.FileAt(n); if(before[n]==null){if(File.Exists(p))File.Delete(p);}else AtomicWrite(p,before[n]);
        }
        if(!existed)DeleteEmpty(land.Root);
    }
    public static void DeleteEmpty(string p) {
        Layout.SafePath(p); if(Directory.Exists(p)&&!Directory.EnumerateFileSystemEntries(p).Any())Directory.Delete(p,false);
    }
}
internal interface IHost {
    bool AutoStart {get;}
    void Validate(Layout l,bool installing,bool auto);
    object Save(Layout l);
    void Rollback(Layout l,object snapshot);
    void CloseShell(Layout l);
    void RestoreIntegration(Layout l,bool claude);
    void SetMetadata(Layout l,string version,bool auto,long bytes);
    void ClearMetadata(Layout l);
    void Launch(Layout l);
}
internal sealed class Engine {
    public readonly Layout L;
    readonly IHost H;
    public Engine(Layout l,IHost h) { L=l; H=h; }
    public bool AutoStart {get{return H.AutoStart;}}
    public bool IsUpgrade {get{return File.Exists(L.FileAt(Spec.Manifest));}}
    public void Install(Dictionary<string,byte[]> payload,string version,bool auto,Action<int,string> progress) {
        progress(10,"Проверяем расположение и комплектность...");
        L.Validate();
        if(Directory.Exists(L.Root)&&Directory.EnumerateFileSystemEntries(L.Root).Any()) Ownership.Parse(L,false);
        H.Validate(L,true,auto);
        progress(25,"Корректно закрываем открытую AquaShell...");
        H.CloseShell(L);
        L.Validate();if(Directory.Exists(L.Root)&&Directory.EnumerateFileSystemEntries(L.Root).Any())Ownership.Parse(L,false);
        var tx=new FileTxn(L);object snapshot=H.Save(L);
        try {
            int n=0; foreach(string name in Spec.Names) {
                progress(35+(n++)*10,"Устанавливаем "+name+"...");
                tx.Put(name,payload[name]);
                if(!Spec.Eq(Spec.Hash(L.FileAt(name)),Spec.Hash(payload[name])))throw new IOException("Проверка скопированного файла не прошла.");
            }
            tx.Put(Spec.Manifest,Ownership.ForPayload(payload,version));Ownership.Parse(L,false);
            progress(80,"Добавляем ярлык и запись в Windows...");
            H.SetMetadata(L,version,auto,payload.Values.Sum(b=>(long)b.Length));
            progress(100,"AquaShell установлена.");
        } catch(Exception failure) {
            try {RollbackBoth(tx,snapshot); }
            catch(Exception undo){throw new IOException("Установка остановлена. Ошибка отката: "+undo.Message+"; исходная ошибка: "+failure.Message, failure);}
            throw;
        }
    }
    public void Uninstall(bool claude, Action<int,string> progress) {
        progress(10,"Проверяем принадлежность файлов...");
        L.Validate();Ownership.Parse(L,true);
        if(!File.Exists(L.App))throw new IOException("Исполняемый файл отсутствует. Сначала восстановите программу: он нужен для безопасного возврата иконок.");
        H.Validate(L,false,false);
        progress(25,"Корректно закрываем AquaShell...");
        H.CloseShell(L);
        progress(42,"Возвращаем прежние иконки и системные настройки...");
        H.RestoreIntegration(L,claude); // Must finish successfully BEFORE file/registration cleanup.
        Ownership.Parse(L,true);
        var tx=new FileTxn(L);object snapshot=H.Save(L);
        try {
            progress(66,"Убираем установленные файлы...");
            foreach(string name in Spec.Names)tx.Remove(name);
            progress(82,"Удаляем ярлык и запись Windows...");
            H.ClearMetadata(L);tx.Remove(Spec.Manifest);
            FileTxn.DeleteEmpty(L.Root);
            progress(100,"Программа удалена. Ваши настройки сохранены.");
        } catch(Exception failure) {
            try{RollbackBoth(tx,snapshot);}
            catch(Exception undo){throw new IOException("Удаление остановлено. Ошибка отката: "+undo.Message+"; исходная ошибка: "+failure.Message,failure);}
            throw;
        }
    }
    void RollbackBoth(FileTxn tx,object snapshot) { Exception error=null;try{tx.Rollback();}catch(Exception e){error=e;}try{H.Rollback(L,snapshot);}catch(Exception e){if(error==null)error=e;else error=new AggregateException(error,e);}if(error!=null)throw error; }
    public void Launch(){H.Launch(L);}
}
internal sealed class ValueSnap {
    public bool Exists; public object Value; public RegistryValueKind Kind;
}
internal sealed class RegistrySnap {
    public readonly Dictionary<string,ValueSnap> Run=new Dictionary<string,ValueSnap>();
    public readonly Dictionary<string,ValueSnap> Arp=new Dictionary<string,ValueSnap>();
    public byte[] Link;
}
internal sealed class WindowsHost : IHost {
    [DllImport("user32.dll",CharSet=CharSet.Unicode)]static extern IntPtr FindWindow(string cls,string title);
    [DllImport("user32.dll")]static extern uint GetWindowThreadProcessId(IntPtr hwnd,out uint pid);
    [DllImport("user32.dll",SetLastError=true)]static extern bool PostMessage(IntPtr hwnd,uint msg,IntPtr wp,IntPtr lp);
    static object Read(string key,string name) {using(var k=Registry.CurrentUser.OpenSubKey(key))return k==null?null:k.GetValue(name,null,RegistryValueOptions.DoNotExpandEnvironmentNames);}
    static ValueSnap GetSnap(string key,string name) { using(var k=Registry.CurrentUser.OpenSubKey(key)) {
        if(k==null||!k.GetValueNames().Contains(name,StringComparer.OrdinalIgnoreCase))return new ValueSnap{Exists=false};
        return new ValueSnap{Exists=true,Value=k.GetValue(name,null,RegistryValueOptions.DoNotExpandEnvironmentNames),Kind=k.GetValueKind(name)};
    }}
    static void Set(string key,string name,object value,RegistryValueKind kind) { using(var k=Registry.CurrentUser.CreateSubKey(key)) {k.SetValue(name,value,kind);} }
    static void Remove(string key,string name) {using(var k=Registry.CurrentUser.OpenSubKey(key,true)){if(k!=null)k.DeleteValue(name,false);}}
    static void ApplySnap(string key,string name,ValueSnap v) {if(v.Exists)Set(key,name,v.Value,v.Kind);else Remove(key,name);}
    static void RemoveEmptyArp() {using(var k=Registry.CurrentUser.OpenSubKey(Spec.ArpKey)){if(k!=null&&(k.ValueCount!=0||k.SubKeyCount!=0))return;if(k==null)return;}Registry.CurrentUser.DeleteSubKey(Spec.ArpKey,false);}
    public bool AutoStart {get{return Spec.ParseRun(Read(Spec.RunKey,"AquaShell"))!=null;}}
    static bool IsOwnArp(Layout l) {
        object owner=Read(Spec.ArpKey,"AquaShellInstallerOwner");
        string location=Read(Spec.ArpKey,"InstallLocation") as string;
        return Spec.Eq(owner as string,Spec.Owner)&&Spec.Eq(location,l.Root);
    }
    internal static string ReadLink(string file) {
        object shell=null,lnk=null;
        try{shell=Activator.CreateInstance(Type.GetTypeFromProgID("WScript.Shell",true));lnk=shell.GetType().InvokeMember("CreateShortcut",BindingFlags.InvokeMethod,null,shell,new object[]{file});return (string)lnk.GetType().InvokeMember("TargetPath",BindingFlags.GetProperty,null,lnk,null);}
        finally {if(lnk!=null)Marshal.FinalReleaseComObject(lnk);if(shell!=null)Marshal.FinalReleaseComObject(shell);}
    }
    public void Validate(Layout l,bool installing,bool auto) {
        l.Validate();
        using(var k=Registry.CurrentUser.OpenSubKey(Spec.ArpKey)){if(k!=null&&!IsOwnArp(l))throw new InvalidOperationException("В Windows уже есть другая регистрация AquaShell. Удалите её штатным способом; чужие записи не изменяются.");}
        if(installing&&auto&&Read(Spec.RunKey,"AquaShell")!=null&&Spec.ParseRun(Read(Spec.RunKey,"AquaShell"))==null)throw new InvalidOperationException("В автозагрузке уже есть неизвестная запись с именем AquaShell.");
        if(installing&&File.Exists(l.Shortcut)&&!Spec.Eq(ReadLink(l.Shortcut),l.App))throw new InvalidOperationException("В меню «Пуск» уже существует другой ярлык с таким именем. Установщик не станет его заменять.");
    }
    public object Save(Layout l) {
        var s=new RegistrySnap();
        s.Run["AquaShell"]=GetSnap(Spec.RunKey,"AquaShell");
        foreach(string n in Spec.ArpNames)s.Arp[n]=GetSnap(Spec.ArpKey,n);
        s.Link=File.Exists(l.Shortcut)?File.ReadAllBytes(l.Shortcut):null;
        return s;
    }
    public void Rollback(Layout l,object snapshot) {
        var s=(RegistrySnap)snapshot;
        foreach(var p in s.Run)ApplySnap(Spec.RunKey,p.Key,p.Value);
        foreach(var p in s.Arp)ApplySnap(Spec.ArpKey,p.Key,p.Value);
        RemoveEmptyArp();
        Layout.SafePath(l.Shortcut);if(s.Link==null){if(File.Exists(l.Shortcut))File.Delete(l.Shortcut);}else FileTxn.AtomicWrite(l.Shortcut,s.Link);
    }
    static Process[] SameSessionShells() {int session=Process.GetCurrentProcess().SessionId;return Process.GetProcessesByName("aqua_shell").Where(p=>{try{return p.SessionId==session;}catch{return false;}}).ToArray();}
    public void CloseShell(Layout l) {
        var until=DateTime.UtcNow.AddSeconds(25);
        bool sent=false;
        while(DateTime.UtcNow<until) {
            IntPtr hwnd=FindWindow("AquaShellIsland",null);if(hwnd==IntPtr.Zero)hwnd=FindWindow("AquaShellIslandHub",null);
            if(hwnd!=IntPtr.Zero&&!sent){
                uint id;GetWindowThreadProcessId(hwnd,out id);
                using(var p=Process.GetProcessById((int)id)){
                    if(p.SessionId!=Process.GetCurrentProcess().SessionId||!Spec.Eq(Path.GetFileName(p.MainModule.FileName),"aqua_shell.exe"))throw new InvalidOperationException("Не удалось подтвердить, что найденное окно принадлежит AquaShell.");
                    if(!PostMessage(hwnd,0x10,IntPtr.Zero,IntPtr.Zero))throw new IOException("Не удалось отправить AquaShell обычную команду завершения.");
                    sent=true;
                }
            }
            var procs=SameSessionShells();bool running=procs.Length>0;foreach(var p in procs)p.Dispose();
            if(!running)return;
            Thread.Sleep(250);
        }
        throw new IOException("AquaShell не завершилась. Закройте её через меню «Выйти из AquaShell» и повторите. Принудительного завершения не было.");
    }
    static int RunCli(string exe,string arg) {
        using(var p=Process.Start(new ProcessStartInfo(exe,arg){UseShellExecute=false,CreateNoWindow=true,RedirectStandardOutput=true,RedirectStandardError=true,WorkingDirectory=Path.GetDirectoryName(exe)})) {
            if(p==null)throw new IOException("Не удалось запустить "+arg); p.OutputDataReceived+=(s,e)=>{};p.ErrorDataReceived+=(s,e)=>{};p.BeginOutputReadLine();p.BeginErrorReadLine();
            if(!p.WaitForExit(5*60*1000))throw new IOException("Операция "+arg+" ещё выполняется. Дождитесь её завершения и повторите.");
            return p.ExitCode;
        }
    }
    public void RestoreIntegration(Layout l,bool claude) {
        int probe=RunCli(l.App,"--installer-probe");if(probe!=73)throw new IOException("Эта версия AquaShell не подтвердила контракт безопасного удаления. Файлы не удалены.");
        int result=RunCli(l.App,"--restore-icons");
        if(result!=0)throw new IOException("Исходные значки не восстановлены полностью (код "+result+"). "+(result==5?"Подтвердите запрос Windows на необходимые права и повторите удаление. ":"")+"Файлы программы оставлены на месте.");
        if(claude){result=RunCli(l.App,"--uninstall-claude-hooks");if(result!=0)throw new IOException("Не удалось убрать собственные хуки Claude Code (код "+result+"). Файлы программы оставлены на месте.");}
    }
    internal static void CreateLink(Layout l) {
        Directory.CreateDirectory(Path.GetDirectoryName(l.Shortcut));Layout.SafePath(l.Shortcut);
        object shell=null,lnk=null;
        try{
            shell=Activator.CreateInstance(Type.GetTypeFromProgID("WScript.Shell",true));
            lnk=shell.GetType().InvokeMember("CreateShortcut",BindingFlags.InvokeMethod,null,shell,new object[]{l.Shortcut});
            Action<string,string> put=(n,v)=>lnk.GetType().InvokeMember(n,BindingFlags.SetProperty,null,lnk,new object[]{v});
            put("TargetPath",l.App);put("WorkingDirectory",l.Root);put("Description","AquaShell — персонализация Windows");put("IconLocation",l.FileAt("AquaShell.ico")+",0");
            lnk.GetType().InvokeMember("Save",BindingFlags.InvokeMethod,null,lnk,null);
        }finally{if(lnk!=null)Marshal.FinalReleaseComObject(lnk);if(shell!=null)Marshal.FinalReleaseComObject(shell);}
        if(!Spec.Eq(ReadLink(l.Shortcut),l.App))throw new IOException("Проверка ярлыка не прошла.");
    }
    public void SetMetadata(Layout l,string version,bool auto,long bytes) {
        Validate(l,true,auto);
        var old=Spec.ParseRun(Read(Spec.RunKey,"AquaShell"));
        if(auto)Set(Spec.RunKey,"AquaShell",Spec.Quote(l.App)+" --startup",RegistryValueKind.String);
        else if(old!=null)Remove(Spec.RunKey,"AquaShell");
        CreateLink(l);
        var data=BuildArpData(l,version,bytes);
        foreach(var p in data)Set(Spec.ArpKey,p.Key,p.Value,p.Value is int?RegistryValueKind.DWord:RegistryValueKind.String);
        foreach(var p in data)if(!Object.Equals(Read(Spec.ArpKey,p.Key),p.Value))throw new IOException("Проверка записи «Приложения и возможности» не прошла.");
    }
    internal static Dictionary<string,object> BuildArpData(Layout l,string version,long bytes) {
        return new Dictionary<string,object>{
            {"AquaShellInstallerOwner",Spec.Owner},{"DisplayName","AquaShell"},{"DisplayVersion",version},{"Publisher","TanjiroCat | AquaShell"},{"DisplayIcon",Spec.Quote(l.FileAt("AquaShell.ico"))+",0"},{"InstallLocation",l.Root},{"InstallDate",DateTime.Now.ToString("yyyyMMdd",CultureInfo.InvariantCulture)},{"UninstallString",Spec.Quote(l.Uninstaller)+" --uninstall"},{"NoModify",1},{"NoRepair",1},{"EstimatedSize",(int)Math.Min(Int32.MaxValue,(bytes+1023)/1024)},{"URLInfoAbout","https://github.com/TanjiroCat993/AquaShell"}
        };
    }
    public void ClearMetadata(Layout l) {
        if(Spec.Eq(Spec.ParseRun(Read(Spec.RunKey,"AquaShell")),l.App))Remove(Spec.RunKey,"AquaShell");
        if(File.Exists(l.Shortcut)&&Spec.Eq(ReadLink(l.Shortcut),l.App))File.Delete(l.Shortcut);
        if(IsOwnArp(l)){foreach(string name in Spec.ArpNames)Remove(Spec.ArpKey,name);RemoveEmptyArp();}
    }
    public void Launch(Layout l) {
        Ownership.Parse(l,false);
        Process.Start(new ProcessStartInfo(l.App){UseShellExecute=true,WorkingDirectory=l.Root});
    }
}
}
