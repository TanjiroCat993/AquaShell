using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.Drawing.Imaging;
using System.IO;
using System.Linq;
using System.Reflection;
using System.Threading;
using System.Windows.Forms;

namespace AquaInstaller {
internal static class Palette {
    public static readonly Color Ink=Color.FromArgb(21,41,66), Muted=Color.FromArgb(89,107,130), Blue=Color.FromArgb(13,113,196), Paper=Color.FromArgb(247,249,253), Pale=Color.FromArgb(230,239,250), Line=Color.FromArgb(205,217,234), Green=Color.FromArgb(3,121,90);
    public static Font Font(float size,FontStyle style=FontStyle.Regular){return new Font("Segoe UI",size,style,GraphicsUnit.Point);}
}
internal sealed class BrandPanel:Panel {
    Image art;
    readonly bool remove;
    public BrandPanel(bool uninstall) {
        remove=uninstall;DoubleBuffered=true;
        using(var s=Assembly.GetExecutingAssembly().GetManifestResourceStream("Brand.Art")){if(s!=null)using(var a=Image.FromStream(s))art=new Bitmap(a);}
    }
    protected override void OnPaint(PaintEventArgs e) {
        base.OnPaint(e);var g=e.Graphics;g.SmoothingMode=SmoothingMode.AntiAlias;g.TextRenderingHint=System.Drawing.Text.TextRenderingHint.ClearTypeGridFit;
        float sx=Width/238f,sy=Height/490f;var saved=g.Save();g.ScaleTransform(sx,sy);
        using(var fill=new LinearGradientBrush(new Rectangle(0,0,238,490),Color.FromArgb(15,35,67),Color.FromArgb(22,79,118),90f))g.FillRectangle(fill,0,0,238,490);
        using(var fog=new SolidBrush(Color.FromArgb(20,144,230,255)))g.FillEllipse(fog,108,-130,290,290);
        using(var fog=new SolidBrush(Color.FromArgb(13,132,232,224)))g.FillEllipse(fog,-155,340,355,355);
        using(var pen=new Pen(Color.FromArgb(35,180,224,255),1.1f))for(int i=0;i<5;i++){
            g.DrawBezier(pen,-45,372+i*18,53,303+i*18,149,447+i*18,269,363+i*18);
        }
        if(art!=null){g.InterpolationMode=InterpolationMode.HighQualityBicubic;g.DrawImage(art,24,28,92,92);}
        using(var f=Palette.Font(21,FontStyle.Bold))g.DrawString("AquaShell",f,Brushes.White,24,126);
        using(var f=Palette.Font(10))using(var b=new SolidBrush(Color.FromArgb(173,220,239)))g.DrawString("WINDOWS  •  "+ReleaseInfo.Version,f,b,25,170);
        using(var pen=new Pen(Color.FromArgb(75,182,214,238)))g.DrawLine(pen,26,213,209,213);
        using(var f=Palette.Font(13,FontStyle.Bold))g.DrawString(remove?"До встречи.":"Ваш рабочий стол,\nв вашем стиле.",f,Brushes.White,new RectangleF(24,240,190,70));
        using(var f=Palette.Font(10))using(var b=new SolidBrush(Color.FromArgb(207,227,240)))g.DrawString(remove?"Вернём прежние иконки Windows, которые меняла AquaShell.":"Док, верхняя панель, виджеты и плавная персонализация.",f,b,new RectangleF(25,314,187,115));
        using(var f=Palette.Font(9))using(var b=new SolidBrush(Color.FromArgb(145,188,216)))g.DrawString("Разработано TanjiroCat",f,b,25,453);
        g.Restore(saved);
    }
    protected override void Dispose(bool disposing){if(disposing&&art!=null){art.Dispose();art=null;}base.Dispose(disposing);}
}
internal sealed class Wizard:Form {
    readonly Engine engine;
    readonly bool remove;
    readonly Label eyebrow,title,subtitle,status,cardTitle,cardText,detail;
    readonly CheckBox optionA,optionB;
    readonly Button primary,cancel;
    readonly ProgressBar progress;
    readonly Panel right,card;
    bool working,finished;
    public int ExitStatus=2;
    public Wizard(Engine e,bool uninstall,bool preview=false) {
        engine=e;remove=uninstall;
        Text=remove?"Удаление AquaShell":"Установка AquaShell";
        StartPosition=FormStartPosition.CenterScreen;
        AutoScaleDimensions=new SizeF(96,96);AutoScaleMode=AutoScaleMode.Dpi;
        ClientSize=new Size(810,490);
        FormBorderStyle=FormBorderStyle.FixedSingle;MaximizeBox=false;
        Font=Palette.Font(10);BackColor=Palette.Paper;ForeColor=Palette.Ink;
        using(var s=Assembly.GetExecutingAssembly().GetManifestResourceStream("Brand.Icon")){if(s!=null)using(var raw=new Icon(s))Icon=(Icon)raw.Clone();}
        var brand=new BrandPanel(remove){Location=new Point(0,0),Size=new Size(238,490),Anchor=AnchorStyles.Left|AnchorStyles.Top|AnchorStyles.Bottom};Controls.Add(brand);
        right=new Panel{Location=new Point(238,0),Size=new Size(572,490),Anchor=AnchorStyles.Top|AnchorStyles.Bottom|AnchorStyles.Left|AnchorStyles.Right,BackColor=Palette.Paper};Controls.Add(right);
        eyebrow=LabelAt(right,28,28,510,24,remove?"УДАЛЕНИЕ ПРОГРАММЫ":(engine.IsUpgrade?"ОБНОВЛЕНИЕ ПРОГРАММЫ":"МАСТЕР УСТАНОВКИ"),10,Palette.Blue,FontStyle.Bold);
        title=LabelAt(right,28,55,520,45,remove?"Удалить AquaShell?":(engine.IsUpgrade?"Обновить AquaShell":"Добро пожаловать"),25,Palette.Ink,FontStyle.Bold);
        subtitle=LabelAt(right,30,112,510,55,remove?"Перед удалением восстановим прежние значки, вернём обычную панель задач и удалим только файлы установленного приложения.":"AquaShell установится для вашей учётной записи Windows. Существующие настройки и переносная копия останутся на месте.",11,Palette.Muted);
        card=new Panel{Location=new Point(28,181),Size=new Size(514,102),BackColor=Color.White,BorderStyle=BorderStyle.None};right.Controls.Add(card);card.Paint+=(s,paint)=>ControlPaint.DrawBorder(paint.Graphics,card.ClientRectangle,Palette.Line,ButtonBorderStyle.Solid);
        cardTitle=LabelAt(card,17,13,480,23,remove?"Ваши личные настройки сохраняются":"Папка установки",10,Palette.Ink,FontStyle.Bold);
        cardText=LabelAt(card,17,39,480,35,remove?"Настройки AquaShell останутся в папке профиля.":"%LOCALAPPDATA%\\Programs\\AquaShell",10,Palette.Muted);
        detail=LabelAt(card,17,74,480,21,remove?"Удаление остановится, если вернуть иконки не удалось.":"Программа появится в меню «Пуск» и списке приложений.",9,Palette.Muted);
        optionA=new CheckBox{Location=new Point(30,302),Size=new Size(505,29),Text=remove?"Убрать интеграцию AquaShell с Claude Code":"Запускать AquaShell при входе в Windows",Checked=remove||engine.AutoStart,Font=Palette.Font(11),ForeColor=Palette.Ink,UseVisualStyleBackColor=true};
        optionB=new CheckBox{Location=new Point(30,335),Size=new Size(505,29),Text="Запустить AquaShell после установки",Checked=true,Font=Palette.Font(11),ForeColor=Palette.Ink,UseVisualStyleBackColor=true,Visible=!remove};
        right.Controls.Add(optionA);right.Controls.Add(optionB);
        progress=new ProgressBar{Location=new Point(30,382),Size=new Size(510,11),Style=ProgressBarStyle.Continuous,Minimum=0,Maximum=100,Visible=false};right.Controls.Add(progress);
        status=LabelAt(right,30,398,510,42,remove?"Для удаления потребуется закрыть AquaShell.":"Права администратора для обычной установки не требуются.",9,Palette.Muted);
        cancel=ButtonAt(right,28,449,118,32,"Отмена",false);primary=ButtonAt(right,366,444,176,40,remove?"Удалить":engine.IsUpgrade?"Обновить":"Установить",true);primary.BackColor=remove?Color.FromArgb(166,48,55):Palette.Blue;if(remove){primary.FlatAppearance.BorderColor=primary.BackColor;primary.FlatAppearance.MouseOverBackColor=Color.FromArgb(144,37,44);primary.FlatAppearance.MouseDownBackColor=Color.FromArgb(121,30,37);}
        primary.Click+=(s,a)=>Run();cancel.Click+=(s,a)=>Close();AcceptButton=primary;CancelButton=cancel;
        FormClosing+=(s,a)=>{if(working)a.Cancel=true;};
    }
    static Label LabelAt(Control c,int x,int y,int w,int h,string t,float pt,Color color,FontStyle style=FontStyle.Regular) {
        var l=new Label{Location=new Point(x,y),Size=new Size(w,h),Text=t,Font=Palette.Font(pt,style),ForeColor=color,BackColor=Color.Transparent,AutoEllipsis=false};c.Controls.Add(l);return l;
    }
    static Button ButtonAt(Control p,int x,int y,int w,int h,string t,bool accent) {
        var b=new Button{Location=new Point(x,y),Size=new Size(w,h),Text=t,Font=Palette.Font(10.5f,accent?FontStyle.Bold:FontStyle.Regular),BackColor=accent?Palette.Blue:Color.White,ForeColor=accent?Color.White:Palette.Ink,FlatStyle=FlatStyle.Flat,Cursor=Cursors.Hand};
        b.FlatAppearance.BorderColor=accent?Palette.Blue:Palette.Line;b.FlatAppearance.BorderSize=1;b.FlatAppearance.MouseDownBackColor=accent?Color.FromArgb(8,78,143):Palette.Pale;
        b.FlatAppearance.MouseOverBackColor=accent?Color.FromArgb(18,97,177):Palette.Pale;p.Controls.Add(b);return b;
    }
    void Progress(int p,string t) {BeginInvoke((Action)(()=>{progress.Visible=true;progress.Value=Math.Min(100,Math.Max(0,p));status.Text=t;}));}
    void Run() {
        if(finished){Close();return;}if(working)return;
        bool a=optionA.Checked,b=optionB.Checked;
        working=true;ExitStatus=1;primary.Enabled=false;cancel.Enabled=false;optionA.Enabled=false;optionB.Enabled=false;progress.Visible=true;status.ForeColor=Palette.Muted;status.Text="Подготовка...";
        var thread=new Thread(()=>{
            string warning=null;
            try{
                if(remove)engine.Uninstall(a,Progress);
                else {engine.Install(Payload.Load(),ReleaseInfo.Version,a,Progress);if(b)try{engine.Launch();}catch(Exception ex){warning="Не удалось запустить AquaShell: "+ex.Message;}}
                BeginInvoke((Action)(()=>Complete(warning)));
            }catch(Exception ex){BeginInvoke((Action)(()=>Failed(ex.Message)));}
        });thread.SetApartmentState(ApartmentState.STA);thread.IsBackground=true;thread.Start();
    }
    void Complete(string warning) {
        working=false;finished=true;ExitStatus=0;progress.Value=100;progress.Visible=false;
        eyebrow.Text=remove?"УДАЛЕНИЕ ЗАВЕРШЕНО":"УСТАНОВКА ЗАВЕРШЕНА";
        eyebrow.ForeColor=Palette.Green;title.Text=remove?"Готово":"Всё готово!";
        subtitle.Text=remove?"AquaShell удалена из Windows. Прежние иконки восстановлены, настройки сохранены отдельно.":"AquaShell установлена. Найдите её в меню «Пуск», а управлять установкой можно в параметрах Windows.";
        cardTitle.Text=remove?"Личный профиль не удалён":"Установлено успешно";
        cardText.Text=remove?"%LOCALAPPDATA%\\AquaShell":"Параметры → Приложения → Установленные приложения";
        detail.Text=remove?"При повторной установке ваши настройки снова доступны.":"Для удаления воспользуйтесь стандартным списком Windows.";
        optionA.Visible=false;optionB.Visible=false;
        status.ForeColor=warning==null?Palette.Green:Palette.Muted;status.Text=warning??"Операция завершена успешно.";
        cancel.Visible=false;primary.Enabled=true;primary.Text="Готово";primary.BackColor=Palette.Blue;primary.FlatAppearance.BorderColor=Palette.Blue;
    }
    void Failed(string message) {
        working=false;ExitStatus=1;status.ForeColor=Color.FromArgb(157,43,51);status.Text="Операция остановлена. Можно повторить.";primary.Enabled=true;cancel.Enabled=true;optionA.Enabled=true;optionB.Enabled=true;
        MessageBox.Show(this,message,"AquaShell — операция остановлена",MessageBoxButtons.OK,MessageBoxIcon.Warning);
    }
#if QA
    public Bitmap RenderPreview(){Show();Application.DoEvents();Update();Application.DoEvents();var bmp=new Bitmap(Width,Height);DrawToBitmap(bmp,new Rectangle(Point.Empty,Size));return bmp;}
    public Bitmap RenderCompletePreview(){Complete(null);return RenderPreview();}
#endif
}
#if QA
internal static class QaDesktop {
    [System.Runtime.InteropServices.DllImport("user32.dll",CharSet=System.Runtime.InteropServices.CharSet.Unicode,SetLastError=true)] static extern IntPtr CreateDesktop(string name,IntPtr device,IntPtr devmode,uint flags,uint access,IntPtr attributes);
    [System.Runtime.InteropServices.DllImport("user32.dll",SetLastError=true)] static extern bool SetThreadDesktop(IntPtr desktop);
    static IntPtr Handle;
    public static string Error; public static bool Attach(){Handle=CreateDesktop("AquaInstallerQA-"+Guid.NewGuid().ToString("N"),IntPtr.Zero,IntPtr.Zero,0,0x1FF,IntPtr.Zero);if(Handle==IntPtr.Zero){Error="CreateDesktop "+System.Runtime.InteropServices.Marshal.GetLastWin32Error();return false;}if(!SetThreadDesktop(Handle)){Error="SetThreadDesktop "+System.Runtime.InteropServices.Marshal.GetLastWin32Error();return false;}return true;}
}
#endif
internal static class Program {
    [STAThread] public static int Main(string[] args) {
#if !UNINSTALLER
        if(args.Length==1&&args[0]=="--verify-package") {try {Payload.Load();return 0;}catch{return 1;}}
#endif
        #if QA
        if(args.Length==2&&args[0]=="--preview") {int result=1; var th=new Thread(()=>{if(!QaDesktop.Attach()){Directory.CreateDirectory(args[1]);File.WriteAllText(Path.Combine(args[1],"preview-error.txt"),QaDesktop.Error);return;} Application.EnableVisualStyles();Application.SetCompatibleTextRenderingDefault(false);result=SelfTest.Preview(args[1]);});th.SetApartmentState(ApartmentState.STA);th.Start();th.Join();return result;}
#endif
        Application.EnableVisualStyles();Application.SetCompatibleTextRenderingDefault(false);
#if QA
        if(args.Length==2&&args[0]=="--self-test")return SelfTest.Run(args[1]);
        if(args.Length==2&&args[0]=="--preview")return SelfTest.Preview(args[1]);
#endif
        try{
            Layout l=Layout.Real();
#if UNINSTALLER
            if(args.Length==2&&args[0]=="--from-temp") {ValidateTempCopy(l,args[1]);}
            else if(args.Length==0||(args.Length==1&&args[0]=="--uninstall")) {return LaunchTempCopy(l);}
            else throw new InvalidOperationException("Неизвестный параметр удаления.");
#endif
#if !UNINSTALLER
            if(!(args.Length==0||(args.Length==2&&args[0]=="--update")))throw new InvalidOperationException("Неизвестный параметр установщика.");
#endif
            using(var guard=new Mutex(false,@"Local\AquaShell.Setup.2026")) {
                bool got=false;try{got=guard.WaitOne(0);}catch(AbandonedMutexException){got=true;}
                if(!got)throw new IOException("Другой мастер AquaShell уже выполняется.");
                try{
#if UNINSTALLER
                    using(var w=new Wizard(new Engine(l,new WindowsHost()),true)){Application.Run(w);return w.ExitStatus;}
#else
                    using(var w=new Wizard(new Engine(l,new WindowsHost()),false)){Application.Run(w);return w.ExitStatus;}
#endif
                } finally {guard.ReleaseMutex();}
            }
        }catch(Exception e){MessageBox.Show(e.Message,"AquaShell",MessageBoxButtons.OK,MessageBoxIcon.Warning);return 1;}
    }
#if UNINSTALLER
    static string TempBase { get {return Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),"Temp");} }
    static int LaunchTempCopy(Layout l) {
        l.Validate();
        string self=Path.GetFullPath(Assembly.GetExecutingAssembly().Location);
        if(!Spec.Eq(self,l.Uninstaller))throw new IOException("Запустите удаление через список приложений Windows или установленный uninstall.exe.");
        var own=Ownership.Parse(l,true);
        byte[] binary=File.ReadAllBytes(self);
        if(!Spec.Eq(Spec.Hash(binary),own.Hashes["uninstall.exe"]))throw new IOException("Контрольная сумма удаления не совпадает.");
        Layout.SafePath(TempBase);Directory.CreateDirectory(TempBase);
        string dir=Path.Combine(TempBase,"AquaShell-Uninstall-"+Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(dir);Layout.SafePath(dir);
        string copy=Path.Combine(dir,"uninstall.exe");
        using(var f=new FileStream(copy,FileMode.CreateNew,FileAccess.Write,FileShare.None)){f.Write(binary,0,binary.Length);f.Flush(true);}
        if(!Spec.Eq(Spec.Hash(copy),own.Hashes["uninstall.exe"]))throw new IOException("Не удалось проверить временную копию удаления.");
        Process.Start(new ProcessStartInfo(copy,"--from-temp "+Process.GetCurrentProcess().Id){UseShellExecute=false,CreateNoWindow=true,WorkingDirectory=dir});
        return 0;
    }
    static void ValidateTempCopy(Layout l,string pidText) {
        var self=Path.GetFullPath(Assembly.GetExecutingAssembly().Location);var dir=Path.GetDirectoryName(self);
        if(!Spec.Eq(Path.GetDirectoryName(dir),Path.GetFullPath(TempBase))||!Path.GetFileName(dir).StartsWith("AquaShell-Uninstall-",StringComparison.Ordinal)||!Spec.Eq(Path.GetFileName(self),"uninstall.exe"))throw new IOException("Неверная временная копия удаления.");
        Layout.SafePath(self);
        var info=Ownership.Parse(l,true);
        if(!Spec.Eq(Spec.Hash(self),info.Hashes["uninstall.exe"]))throw new IOException("Контрольная сумма удаления не совпадает.");
        int pid; if(Int32.TryParse(pidText,out pid))try {
            using(var p=Process.GetProcessById(pid))if(p.SessionId==Process.GetCurrentProcess().SessionId&&Spec.Eq(p.MainModule.FileName,l.Uninstaller))if(!p.WaitForExit(10000))throw new IOException("Дождитесь закрытия предыдущего мастера удаления.");
        }catch(ArgumentException){}catch(InvalidOperationException){}
    }
#endif
}
}
