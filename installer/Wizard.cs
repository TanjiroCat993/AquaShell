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
    public static readonly bool HighContrast=SystemInformation.HighContrast, Dark=ReadDark();
    static bool ReadDark() {
        if(HighContrast)return SystemColors.Window.GetBrightness()<0.5f;
#if QA
        string qa=Environment.GetEnvironmentVariable("AQUA_QA_THEME");
        if(qa=="dark")return true;
        if(qa=="light")return false;
#endif
        try {object v=Microsoft.Win32.Registry.GetValue(@"HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Themes\Personalize","AppsUseLightTheme",1);return Convert.ToInt32(v)==0;}
        catch{return false;}
    }
    static Color C(int light,int dark){return Color.FromArgb(255,(Dark?dark:light)>>16&255,(Dark?dark:light)>>8&255,(Dark?dark:light)&255);}
    public static readonly Color Ink=HighContrast?SystemColors.WindowText:C(0x20232A,0xF5F6F8),
        Muted=HighContrast?SystemColors.WindowText:C(0x535A65,0xC0C7D0),
        Blue=HighContrast?SystemColors.Highlight:C(0x086ACB,0x1674CB),
        Paper=HighContrast?SystemColors.Window:C(0xEFF2F6,0x202329),
        Pale=HighContrast?SystemColors.Control:C(0xDEE7F1,0x363D45),
        Line=HighContrast?SystemColors.WindowText:C(0xC9D0DA,0x4D545F),
        Green=HighContrast?SystemColors.WindowText:C(0x126647,0x76D6A9),
        Danger=HighContrast?SystemColors.Highlight:C(0xB42F3E,0xB42F3E),
        DangerText=HighContrast?SystemColors.WindowText:C(0x9D2B33,0xF5A4AD),
        Surface=HighContrast?SystemColors.Window:C(0xFAFCFE,0x2D323A),
        SurfaceBottom=HighContrast?SystemColors.Window:C(0xEDF1F6,0x272C33),
        Rim=HighContrast?SystemColors.WindowText:C(0xFFFFFF,0x505966);
    public static Font Font(float size,FontStyle style=FontStyle.Regular){return new Font("Segoe UI",size,style,GraphicsUnit.Point);}
    public static Font TitleFont(float size) {
        try {
            var f=new Font("Segoe UI Semibold",size,FontStyle.Regular,GraphicsUnit.Point);
            if(f.Name.StartsWith("Segoe UI",StringComparison.OrdinalIgnoreCase))return f;
            f.Dispose();
        }catch{}
        return Font(size,FontStyle.Bold);
    }
    public static Color Blend(Color a,Color b,float t){t=Math.Max(0,Math.Min(1,t));return Color.FromArgb((int)(a.R+(b.R-a.R)*t),(int)(a.G+(b.G-a.G)*t),(int)(a.B+(b.B-a.B)*t));}
}
internal static class GlassShape {
    public static GraphicsPath Rounded(RectangleF r,float radius) {
        float d=Math.Max(1,Math.Min(radius*2,Math.Min(r.Width,r.Height)));
        var p=new GraphicsPath();
        p.AddArc(r.Left,r.Top,d,d,180,90);p.AddArc(r.Right-d,r.Top,d,d,270,90);
        p.AddArc(r.Right-d,r.Bottom-d,d,d,0,90);p.AddArc(r.Left,r.Bottom-d,d,d,90,90);p.CloseFigure();return p;
    }
    public static void Glow(Graphics g,RectangleF r,Color color) {
        using(var path=new GraphicsPath()) {
            path.AddEllipse(r);
            using(var brush=new PathGradientBrush(path)){brush.CenterColor=color;brush.SurroundColors=new[]{Color.FromArgb(0,color)};g.FillPath(brush,path);}
        }
    }
    public static void PaintCard(Graphics g,RectangleF r,float radius,Color top,Color bottom,Color rim,Color line) {
        if(r.Width<2||r.Height<2)return;
        using(var path=Rounded(r,radius))
        using(var fill=new LinearGradientBrush(r,top,bottom,90f)) {
            g.FillPath(fill,path);
            using(var stroke=new Pen(line,1))g.DrawPath(stroke,path);
        }
        var inner=RectangleF.Inflate(r,-1.3f,-1.3f);
        if(inner.Width>2&&inner.Height>2)
            using(var path=Rounded(inner,Math.Max(1,radius-1)))
            using(var brush=new LinearGradientBrush(inner,rim,Color.FromArgb(18,rim),90f))
            using(var pen=new Pen(brush,1f))g.DrawPath(pen,path);
    }
}
// Repaint every child from deterministic local geometry. Never ask WinForms
// for a transparent parent background: that may copy a sibling's last buffer
// into the current child, particularly with WM_PRINT/real DWM double buffering.
internal static class SurfacePainter {
    public static void Solid(Graphics g,Rectangle bounds,Color color) {
        g.SetClip(bounds,CombineMode.Intersect);
        using(var brush=new SolidBrush(color))g.FillRectangle(brush,bounds);
    }
    public static void Canvas(Graphics g,Size size,Point origin,Rectangle local) {
        if(local.Width<=0||local.Height<=0)return;
        var state=g.Save();
        try {
            Solid(g,local,Palette.Paper);
            if(Palette.HighContrast||size.Width<=0||size.Height<=0)return;
            g.TranslateTransform(-origin.X,-origin.Y);
            g.SmoothingMode=SmoothingMode.AntiAlias;
            var bounds=new Rectangle(Point.Empty,size);
            using(var b=new LinearGradientBrush(bounds,Palette.Blend(Palette.Paper,Palette.Rim,Palette.Dark?0.10f:0.45f),Palette.Paper,90f))g.FillRectangle(b,bounds);
            float s=size.Width/620f;
            GlassShape.Glow(g,new RectangleF(65*s,-148*s,490*s,330*s),Color.FromArgb(Palette.Dark?20:44,Palette.Dark?Color.FromArgb(61,131,177):Color.FromArgb(168,207,249)));
            GlassShape.Glow(g,new RectangleF(270*s,-105*s,340*s,225*s),Color.FromArgb(Palette.Dark?12:48,Palette.Dark?Color.FromArgb(91,203,196):Color.White));
            float fy=size.Height-53*s;
            using(var footer=new LinearGradientBrush(new RectangleF(0,fy,size.Width,Math.Max(1,size.Height-fy)),Palette.Blend(Palette.Paper,Palette.Surface,0.65f),Palette.Paper,90f))g.FillRectangle(footer,0,fy,size.Width,size.Height-fy);
            using(var line=new Pen(Color.FromArgb(Palette.Dark?150:110,Palette.Line)))g.DrawLine(line,24*s,fy,size.Width-24*s,fy);
        }finally{g.Restore(state);}
    }
    public static void Card(Graphics g,Size size,Point origin,Rectangle local) {
        if(size.Width<4||size.Height<4)return;
        var state=g.Save();
        try {
            g.SetClip(local,CombineMode.Intersect);
            g.TranslateTransform(-origin.X,-origin.Y);
            g.SmoothingMode=SmoothingMode.AntiAlias;
            if(Palette.HighContrast) {
                using(var b=new SolidBrush(Palette.Surface))g.FillRectangle(b,new Rectangle(Point.Empty,size));
                ControlPaint.DrawBorder(g,new Rectangle(Point.Empty,size),Palette.Line,ButtonBorderStyle.Solid);
                return;
            }
            float scale=size.Width/556f;
            GlassShape.PaintCard(g,new RectangleF(1,1,size.Width-3,size.Height-3),15*scale,Palette.Surface,Palette.SurfaceBottom,Palette.Rim,Palette.Line);
        }finally{g.Restore(state);}
    }
    public static void Child(Graphics g,Control c) {
        // Entire local client rect is initialized even if there is no parent or
        // a sibling has just been repainted. Only our own mathematical material
        // is reconstructed. No parent paint event/window pixels are involved.
        var local=c.ClientRectangle;
        g.SetClip(local,CombineMode.Intersect);
        if(c.Parent is GlassCanvas) {
            Canvas(g,c.Parent.ClientSize,c.Location,local);
        }else if(c.Parent is GlassCard) {
            var card=c.Parent;
            if(card.Parent is GlassCanvas)
                Canvas(g,card.Parent.ClientSize,new Point(card.Left+c.Left,card.Top+c.Top),local);
            else Solid(g,local,Palette.SurfaceBottom);
            Card(g,card.ClientSize,c.Location,local);
        }else Solid(g,local,c.BackColor);
    }
}
internal sealed class GlassCanvas:Panel {
    public GlassCanvas(){
        SetStyle(ControlStyles.UserPaint|ControlStyles.AllPaintingInWmPaint|ControlStyles.OptimizedDoubleBuffer|ControlStyles.Opaque|ControlStyles.ResizeRedraw,true);
        SetStyle(ControlStyles.SupportsTransparentBackColor,false);
        BackColor=Palette.Paper;TabStop=false;
    }
    protected override void OnPaint(PaintEventArgs e) {
        SurfacePainter.Canvas(e.Graphics,ClientSize,Point.Empty,ClientRectangle);
    }
}
internal sealed class GlassCard:Panel {
    public GlassCard(){
        SetStyle(ControlStyles.UserPaint|ControlStyles.AllPaintingInWmPaint|ControlStyles.OptimizedDoubleBuffer|ControlStyles.Opaque|ControlStyles.ResizeRedraw,true);
        SetStyle(ControlStyles.SupportsTransparentBackColor,false);
        BackColor=Palette.Surface;TabStop=false;
    }
    protected override void OnPaint(PaintEventArgs e) {
        SurfacePainter.Child(e.Graphics,this);
        SurfacePainter.Card(e.Graphics,ClientSize,Point.Empty,ClientRectangle);
    }
}
internal sealed class GlassLabel:Label {
    public GlassLabel(){
        SetStyle(ControlStyles.UserPaint|ControlStyles.AllPaintingInWmPaint|ControlStyles.OptimizedDoubleBuffer|ControlStyles.Opaque|ControlStyles.ResizeRedraw,true);
        SetStyle(ControlStyles.SupportsTransparentBackColor,false);
        BackColor=Palette.Paper;
    }
    protected override void OnPaint(PaintEventArgs e) {
        SurfacePainter.Child(e.Graphics,this);
        var flags=TextFormatFlags.VerticalCenter|TextFormatFlags.WordBreak|TextFormatFlags.TextBoxControl|TextFormatFlags.NoPrefix|TextFormatFlags.PreserveGraphicsClipping|TextFormatFlags.PreserveGraphicsTranslateTransform;
        flags|=TextAlign==ContentAlignment.MiddleCenter?TextFormatFlags.HorizontalCenter:TextFormatFlags.Left;
        TextRenderer.DrawText(e.Graphics,Text,Font,ClientRectangle,ForeColor,flags);
    }
}internal sealed class BrandBadge:Control {
    bool completed;
    public bool Completed{get{return completed;}set{completed=value;Invalidate();}}
    public BrandBadge(){SetStyle(ControlStyles.UserPaint|ControlStyles.AllPaintingInWmPaint|ControlStyles.OptimizedDoubleBuffer|ControlStyles.Opaque|ControlStyles.ResizeRedraw,true);SetStyle(ControlStyles.SupportsTransparentBackColor,false);BackColor=Palette.Paper;TabStop=false;AccessibleRole=AccessibleRole.Graphic;AccessibleName="AquaShell";}
    protected override void OnPaint(PaintEventArgs e) {
        SurfacePainter.Child(e.Graphics,this);var g=e.Graphics;g.SmoothingMode=SmoothingMode.AntiAlias;var saved=g.Save();g.ScaleTransform(Width/70f,Height/70f);
        if(!Palette.HighContrast)GlassShape.Glow(g,new RectangleF(0,5,70,65),Color.FromArgb(Palette.Dark?80:60,Color.FromArgb(21,72,109)));
        var r=new RectangleF(8,3,54,54);
        if(Palette.HighContrast) {
            using(var path=GlassShape.Rounded(r,15))
            using(var fill=new SolidBrush(SystemColors.Highlight))g.FillPath(fill,path);
        } else {
            GlassShape.PaintCard(g,r,15,Palette.Dark?Color.FromArgb(127,179,199):Color.FromArgb(231,248,255),Palette.Dark?Color.FromArgb(38,88,119):Color.FromArgb(116,181,215),Color.FromArgb(232,252,255),Palette.Dark?Color.FromArgb(46,102,137):Color.FromArgb(118,166,193));
            using(var light=new LinearGradientBrush(new RectangleF(10,5,50,21),Color.FromArgb(70,Color.White),Color.FromArgb(0,Color.White),90f))
            using(var cap=GlassShape.Rounded(new RectangleF(10,5,50,21),12))g.FillPath(light,cap);
        }
        using(var pen=new Pen(Palette.HighContrast?SystemColors.HighlightText:Palette.Dark?Color.White:Color.FromArgb(26,102,146),3.8f)) {
            pen.StartCap=LineCap.Round;pen.EndCap=LineCap.Round;
            g.DrawBezier(pen,18,24,27,17,36,35,51,24);
            pen.Width=3.0f;pen.Color=Palette.HighContrast?SystemColors.HighlightText:Palette.Dark?Color.FromArgb(213,239,255):Color.FromArgb(43,119,164);
            g.DrawBezier(pen,18,35,27,28,36,45,51,35);
        }
        if(completed) {
            using(var halo=new SolidBrush(Palette.Paper))g.FillEllipse(halo,45,40,22,22);
            using(var fill=new SolidBrush(Palette.HighContrast?SystemColors.Highlight:Color.FromArgb(20,130,88)))g.FillEllipse(fill,47,42,18,18);
            using(var pen=new Pen(Palette.HighContrast?SystemColors.HighlightText:Color.White,2.1f)){pen.StartCap=pen.EndCap=LineCap.Round;g.DrawLines(pen,new[]{new PointF(51,51),new PointF(54,54),new PointF(61,48)});}
        }
        g.Restore(saved);
    }
}
internal sealed class GlassButton:Button {
    readonly bool accent;
    Color tone;
    bool hover,pressed,keyPressed;
    public GlassButton(bool primary,Color color) {
        accent=primary;tone=color;TabStop=true;Cursor=Cursors.Hand;
        if(Palette.HighContrast){BackColor=SystemColors.Control;FlatStyle=FlatStyle.System;UseVisualStyleBackColor=true;}
        else {SetStyle(ControlStyles.UserPaint|ControlStyles.AllPaintingInWmPaint|ControlStyles.OptimizedDoubleBuffer|ControlStyles.Opaque|ControlStyles.ResizeRedraw,true);SetStyle(ControlStyles.SupportsTransparentBackColor,false);FlatStyle=FlatStyle.Flat;BackColor=Palette.Paper;FlatAppearance.BorderSize=0;UseVisualStyleBackColor=false;}
    }
    public void SetTone(Color c){tone=c;Invalidate();}
    protected override void OnPaint(PaintEventArgs e) {
        if(Palette.HighContrast){base.OnPaint(e);return;}
        SurfacePainter.Child(e.Graphics,this);
        var g=e.Graphics;g.SmoothingMode=SmoothingMode.AntiAlias;
        var r=new RectangleF(2,2,Math.Max(1,Width-5),Math.Max(1,Height-5));
        float radius=r.Height/2f;
        Color top=accent?Palette.Blend(tone,Color.White,0.13f):Palette.Surface,bottom=accent?tone:Palette.SurfaceBottom;
        Color line=accent?Palette.Blend(tone,Color.Black,0.14f):Palette.Line;
        if(!Enabled) {top=Palette.Blend(Palette.Paper,Palette.Surface,0.6f);bottom=Palette.Pale;line=Palette.Line;}
        else if(pressed||keyPressed){top=Palette.Blend(top,Color.Black,0.15f);bottom=Palette.Blend(bottom,Color.Black,0.10f);}
        else if(hover){top=Palette.Blend(top,Color.White,0.09f);bottom=Palette.Blend(bottom,Color.White,0.07f);}
        GlassShape.PaintCard(g,r,radius,top,bottom,accent&&Enabled?Color.FromArgb(105,Color.White):Palette.Rim,line);
        if(Focused&&ShowFocusCues)using(var path=GlassShape.Rounded(new RectangleF(0.7f,0.7f,Width-2.0f,Height-2.0f),Height/2f))
            using(var p=new Pen(Palette.Blue,2.1f))g.DrawPath(p,path);
        TextRenderer.DrawText(g,Text,Font,Rectangle.Round(r),!Enabled?Palette.Muted:accent?Color.White:Palette.Ink,TextFormatFlags.HorizontalCenter|TextFormatFlags.VerticalCenter|TextFormatFlags.SingleLine|TextFormatFlags.EndEllipsis|TextFormatFlags.PreserveGraphicsClipping|TextFormatFlags.PreserveGraphicsTranslateTransform);
    }
    protected override void OnMouseEnter(EventArgs e){hover=true;Invalidate();base.OnMouseEnter(e);}
    protected override void OnMouseLeave(EventArgs e){hover=false;pressed=false;Invalidate();base.OnMouseLeave(e);}
    protected override void OnMouseDown(MouseEventArgs e){if(e.Button==MouseButtons.Left)pressed=true;Invalidate();base.OnMouseDown(e);}
    protected override void OnMouseUp(MouseEventArgs e){pressed=false;Invalidate();base.OnMouseUp(e);}
    protected override void OnKeyDown(KeyEventArgs e){if(e.KeyCode==Keys.Space||e.KeyCode==Keys.Enter)keyPressed=true;Invalidate();base.OnKeyDown(e);}
    protected override void OnKeyUp(KeyEventArgs e){keyPressed=false;Invalidate();base.OnKeyUp(e);}
    protected override void OnGotFocus(EventArgs e){Invalidate();base.OnGotFocus(e);}
    protected override void OnLostFocus(EventArgs e){keyPressed=false;Invalidate();base.OnLostFocus(e);}
    protected override void OnEnabledChanged(EventArgs e){Invalidate();base.OnEnabledChanged(e);}
}
internal sealed class GlassCheckBox:CheckBox {
    public GlassCheckBox() {
        TabStop=true;AutoSize=false;Cursor=Cursors.Hand;BackColor=Palette.Surface;
        if(!Palette.HighContrast){SetStyle(ControlStyles.UserPaint|ControlStyles.AllPaintingInWmPaint|ControlStyles.OptimizedDoubleBuffer|ControlStyles.Opaque|ControlStyles.ResizeRedraw,true);SetStyle(ControlStyles.SupportsTransparentBackColor,false);BackColor=Palette.Paper;UseVisualStyleBackColor=false;}
    }
    protected override void OnPaint(PaintEventArgs e) {
        if(Palette.HighContrast){base.OnPaint(e);return;}
        SurfacePainter.Child(e.Graphics,this);
        var g=e.Graphics;g.SmoothingMode=SmoothingMode.AntiAlias;
        float scale=Height/29f,box=17*scale;
        var r=new RectangleF(6*scale,(Height-box)/2,box,box);
        var fill=Checked&&Enabled?Palette.Blue:Palette.Surface;
        GlassShape.PaintCard(g,r,4*scale,Palette.Blend(fill,Color.White,Checked&&Enabled?0.10f:0f),fill,Checked&&Enabled?Color.FromArgb(90,Color.White):Palette.Rim,Checked&&Enabled?Palette.Blue:Palette.Line);
        if(Checked)using(var pen=new Pen(Enabled?Color.White:Palette.Muted,1.8f*scale)) {
            pen.StartCap=pen.EndCap=LineCap.Round;
            g.DrawLines(pen,new[]{new PointF(r.X+4*scale,r.Y+8.5f*scale),new PointF(r.X+7*scale,r.Y+11.5f*scale),new PointF(r.X+13*scale,r.Y+5.0f*scale)});
        }
        var textBounds=new Rectangle((int)Math.Ceiling(r.Right+11*scale),0,Math.Max(1,Width-(int)Math.Ceiling(r.Right+15*scale)),Height);
        TextRenderer.DrawText(g,Text,Font,textBounds,Enabled?Palette.Ink:Palette.Muted,TextFormatFlags.Left|TextFormatFlags.VerticalCenter|TextFormatFlags.SingleLine|TextFormatFlags.EndEllipsis|TextFormatFlags.PreserveGraphicsClipping|TextFormatFlags.PreserveGraphicsTranslateTransform);
        if(Focused&&ShowFocusCues)ControlPaint.DrawFocusRectangle(g,new Rectangle(2,2,Width-5,Height-5),Palette.Blue,Palette.SurfaceBottom);
    }
    protected override void OnCheckedChanged(EventArgs e){Invalidate();base.OnCheckedChanged(e);}
    protected override void OnGotFocus(EventArgs e){Invalidate();base.OnGotFocus(e);}
    protected override void OnLostFocus(EventArgs e){Invalidate();base.OnLostFocus(e);}
    protected override void OnEnabledChanged(EventArgs e){Invalidate();base.OnEnabledChanged(e);}
}
internal sealed class GlassProgressBar:ProgressBar {
    public GlassProgressBar() {
        if(!Palette.HighContrast){SetStyle(ControlStyles.UserPaint|ControlStyles.AllPaintingInWmPaint|ControlStyles.OptimizedDoubleBuffer|ControlStyles.Opaque|ControlStyles.ResizeRedraw,true);SetStyle(ControlStyles.SupportsTransparentBackColor,false);BackColor=Palette.Paper;}
    }
    protected override void OnPaint(PaintEventArgs e) {
        if(Palette.HighContrast){base.OnPaint(e);return;}
        SurfacePainter.Child(e.Graphics,this);
        var g=e.Graphics;g.SmoothingMode=SmoothingMode.AntiAlias;
        if(Width<3||Height<3)return;
        var track=new RectangleF(0.5f,0.5f,Width-1f,Height-1f);
        using(var path=GlassShape.Rounded(track,track.Height/2f))
        using(var b=new SolidBrush(Palette.Pale))g.FillPath(b,path);
        float fraction=Maximum>Minimum?(float)(Value-Minimum)/(Maximum-Minimum):0;
        if(fraction>0) {
            var fill=new RectangleF(track.X,track.Y,Math.Min(track.Width,Math.Max(track.Height,track.Width*fraction)),track.Height);
            using(var path=GlassShape.Rounded(fill,fill.Height/2f))
            using(var b=new LinearGradientBrush(fill,Palette.Blend(Palette.Blue,Color.White,0.16f),Palette.Blue,90f))g.FillPath(b,path);
        }
    }
}
internal sealed class Wizard:Form {
    const int LogicalWidth=620,LogicalHeight=470;
    readonly Engine engine;
    readonly bool remove,previewMode;
    readonly Label eyebrow,title,subtitle,status,cardTitle,cardText,detail,footer;
    readonly CheckBox optionA,optionB;
    readonly GlassButton primary,cancel;
    readonly ProgressBar progress;
    readonly Panel right,card,options;
    readonly BrandBadge brand;
    bool working,finished;
    public int ExitStatus=2;
    public Wizard(Engine e,bool uninstall,bool preview=false) {
        engine=e;remove=uninstall;previewMode=preview;
        Text=remove?"Удаление AquaShell":"Установка AquaShell";
        StartPosition=FormStartPosition.CenterScreen;
        AutoScaleDimensions=new SizeF(96,96);AutoScaleMode=AutoScaleMode.Dpi;
        ClientSize=new Size(LogicalWidth,LogicalHeight);
        FormBorderStyle=FormBorderStyle.FixedSingle;MaximizeBox=false;MinimizeBox=false;
        Font=Palette.Font(10);BackColor=Palette.Paper;ForeColor=Palette.Ink;
        using(var s=Assembly.GetExecutingAssembly().GetManifestResourceStream("Brand.Icon")){if(s!=null)using(var raw=new Icon(s))Icon=(Icon)raw.Clone();}
        SuspendLayout();
        right=new GlassCanvas{Dock=DockStyle.Fill};Controls.Add(right);
        brand=new BrandBadge{Location=new Point(275,8),Size=new Size(70,70)};right.Controls.Add(brand);
        eyebrow=LabelAt(right,32,72,556,21,"AquaShell  ·  "+ReleaseInfo.Version,10,Palette.Muted,FontStyle.Regular,true);
        title=LabelAt(right,32,94,556,39,remove?"Удалить AquaShell?":(engine.IsUpgrade?"Обновить AquaShell":"Установка AquaShell"),22,Palette.Ink,FontStyle.Bold,true);
        title.Font=Palette.TitleFont(22);
        subtitle=LabelAt(right,41,134,538,44,remove?"Вернём прежние иконки Windows и обычную панель задач. Удалим только файлы установленного приложения.":"AquaShell установится для вашей учётной записи Windows. Существующие настройки и переносная копия останутся на месте.",10.5f,Palette.Muted,FontStyle.Regular,true);
        card=new GlassCard{Location=new Point(32,186),Size=new Size(556,87)};right.Controls.Add(card);
        cardTitle=LabelAt(card,16,8,522,22,remove?"Ваши личные настройки сохраняются":"Папка установки",10,Palette.Ink,FontStyle.Bold);
        cardText=LabelAt(card,16,30,522,24,remove?"Настройки AquaShell останутся в папке профиля.":"%LOCALAPPDATA%\\Programs\\AquaShell",10.5f,Palette.Ink);
        detail=LabelAt(card,16,54,522,23,remove?"Удаление остановится, если вернуть иконки не удалось.":"Программа появится в меню «Пуск» и списке приложений.",9.5f,Palette.Muted);
        options=new GlassCard{Location=new Point(32,282),Size=new Size(556,remove?41:70),TabIndex=0};right.Controls.Add(options);
        optionA=new GlassCheckBox{Location=new Point(10,5),Size=new Size(535,29),Text=remove?"Убрать интеграцию AquaShell с Claude Code":"Запускать AquaShell при входе в Windows",Checked=remove||engine.AutoStart,Font=Palette.Font(10.5f),ForeColor=Palette.Ink,TabIndex=0};
        optionB=new GlassCheckBox{Location=new Point(10,35),Size=new Size(535,29),Text="Запустить AquaShell после установки",Checked=true,Font=Palette.Font(10.5f),ForeColor=Palette.Ink,Visible=!remove,TabIndex=1};
        optionA.AccessibleName=optionA.Text;optionB.AccessibleName=optionB.Text;
        options.Controls.Add(optionA);options.Controls.Add(optionB);
        progress=new GlassProgressBar{Location=new Point(36,359),Size=new Size(548,9),Style=ProgressBarStyle.Continuous,Minimum=0,Maximum=100,Visible=false,AccessibleName="Ход операции",TabStop=false};right.Controls.Add(progress);
        status=LabelAt(right,37,372,546,39,remove?"Для удаления потребуется закрыть AquaShell.":"Права администратора для обычной установки не требуются.",9.5f,Palette.Muted);
        footer=LabelAt(right,34,425,200,30,"TanjiroCat  ·  AquaShell",9,Palette.Muted);
        cancel=ButtonAt(right,291,423,134,40,"Отмена",false,Palette.Paper);cancel.TabIndex=1;
        primary=ButtonAt(right,433,423,155,40,remove?"Удалить":engine.IsUpgrade?"Обновить":"Установить",true,remove?Palette.Danger:Palette.Blue);primary.TabIndex=2;
        primary.Click+=(s,a)=>Run();cancel.Click+=(s,a)=>Close();AcceptButton=primary;CancelButton=cancel;
        FormClosing+=(s,a)=>{if(working)a.Cancel=true;};
        ResumeLayout(false);
    }
    protected override bool ShowWithoutActivation { get {return previewMode;} }
    static Label LabelAt(Control c,int x,int y,int w,int h,string t,float pt,Color color,FontStyle style=FontStyle.Regular,bool center=false) {
        var l=new GlassLabel{Location=new Point(x,y),Size=new Size(w,h),Text=t,Font=Palette.Font(pt,style),ForeColor=color,BackColor=Palette.Paper,AutoEllipsis=false,TextAlign=center?ContentAlignment.MiddleCenter:ContentAlignment.MiddleLeft,TabStop=false};
        c.Controls.Add(l);return l;
    }
    static GlassButton ButtonAt(Control p,int x,int y,int w,int h,string t,bool accent,Color tone) {
        var b=new GlassButton(accent,tone){Location=new Point(x,y),Size=new Size(w,h),Text=t,Font=Palette.Font(10.5f,accent?FontStyle.Bold:FontStyle.Regular),AccessibleName=t,ForeColor=accent&&!Palette.HighContrast?Color.White:Palette.Ink};
        p.Controls.Add(b);return b;
    }
    void Progress(int p,string t) {BeginInvoke((Action)(()=>{progress.Visible=true;progress.Value=Math.Min(100,Math.Max(0,p));progress.Invalidate();status.Text=t;}));}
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
        eyebrow.Text=remove?"Удаление завершено":"Установка завершена";brand.Completed=true;
        eyebrow.ForeColor=Palette.Green;title.Text=remove?"Готово":"Всё готово!";
        subtitle.Text=remove?"AquaShell удалена из Windows. Прежние иконки восстановлены, настройки сохранены отдельно.":"AquaShell установлена. Найдите её в меню «Пуск», а управлять установкой можно в параметрах Windows.";
        cardTitle.Text=remove?"Личный профиль не удалён":"Установлено успешно";
        cardText.Text=remove?"%LOCALAPPDATA%\\AquaShell":"Параметры → Приложения → Установленные приложения";
        detail.Text=remove?"При повторной установке ваши настройки снова доступны.":"Для удаления воспользуйтесь стандартным списком Windows.";
        optionA.Visible=false;optionB.Visible=false;options.Visible=false;
        status.ForeColor=warning==null?Palette.Green:Palette.Muted;status.Text=warning??"Операция завершена успешно.";
        cancel.Visible=false;primary.Enabled=true;primary.Text="Готово";primary.AccessibleName=primary.Text;primary.SetTone(Palette.Blue);
    }
    void Failed(string message) {
        working=false;ExitStatus=1;status.ForeColor=Palette.DangerText;status.Text="Операция остановлена. Можно повторить.";primary.Enabled=true;cancel.Enabled=true;optionA.Enabled=true;optionB.Enabled=true;
        MessageBox.Show(this,message,"AquaShell — операция остановлена",MessageBoxButtons.OK,MessageBoxIcon.Warning);
    }
#if QA
    int previewDpi;
    void PreparePreview(int dpi) {
        if(!previewMode||!QaDesktop.IsAttached)throw new InvalidOperationException("Preview requires an isolated QA desktop.");
        if(dpi!=96&&dpi!=120&&dpi!=144)throw new ArgumentOutOfRangeException("dpi");
        if(previewDpi!=0&&previewDpi!=dpi)throw new InvalidOperationException("Create a new wizard for every DPI.");
        if(previewDpi==dpi)return;
        AutoScaleMode=AutoScaleMode.None;
        float scale=dpi/96f;
        SuspendLayout();right.SuspendLayout();
        // Scale logical geometry before showing the window; point sizes scaled
        // explicitly against the QA desktop DPI so 125/150% are real fixtures.
        float actualDpi;using(var g=CreateGraphics())actualDpi=g.DpiX;
        float fontScale=dpi/actualDpi;
        foreach(Control child in right.Controls)ScalePreviewTree(child,scale,fontScale);
        ClientSize=new Size((int)Math.Round(LogicalWidth*scale),(int)Math.Round(LogicalHeight*scale));
        right.ResumeLayout(false);ResumeLayout(false);
        ShowInTaskbar=false;previewDpi=dpi;
        Show();Application.DoEvents();Update();Application.DoEvents();
    }
    static void ScalePreviewTree(Control c,float scale,float fontScale) {
        Rectangle r=c.Bounds;
        c.Bounds=new Rectangle((int)Math.Round(r.X*scale),(int)Math.Round(r.Y*scale),(int)Math.Round(r.Width*scale),(int)Math.Round(r.Height*scale));
        c.Font=new Font(c.Font.FontFamily,c.Font.Size*fontScale,c.Font.Style,GraphicsUnit.Point);
        foreach(Control child in c.Controls)ScalePreviewTree(child,scale,fontScale);
    }
    public Bitmap RenderStagePreview(string stage,int dpi) {
        if(stage!="initial"&&stage!="progress"&&stage!="complete")throw new ArgumentException("Unknown preview stage.");
        PreparePreview(dpi);
        if(stage=="complete")Complete(null);
        else if(stage=="progress"){primary.Enabled=false;cancel.Enabled=false;optionA.Enabled=false;optionB.Enabled=false;progress.Visible=true;progress.Value=54;progress.Invalidate();status.Text=remove?"Восстановление исходных значков…":"Проверка и копирование файлов…";}
        Update();Application.DoEvents();
                // Scale only our app-owned client surface. In an isolated desktop the
        // OS-managed caption remains at the real desktop DPI and is not simulated.
        var bmp=new Bitmap(right.ClientSize.Width,right.ClientSize.Height);
        bmp.SetResolution(dpi,dpi);right.DrawToBitmap(bmp,new Rectangle(Point.Empty,bmp.Size));return bmp;
    }
    public string[] ValidatePreviewLayout(int dpi) {
        PreparePreview(dpi);
        var problems=new List<string>();
        CheckPreviewTree(right,problems);
        if(primary.AccessibleName!=primary.Text||cancel.AccessibleName!=cancel.Text)problems.Add("Button accessible names");
        return problems.ToArray();
    }
    static void CheckPreviewTree(Control parent,List<string> problems) {
        foreach(Control c in parent.Controls) {
            if(!c.Visible)continue;
            if(c.Left<0||c.Top<0||c.Right>parent.ClientSize.Width+1||c.Bottom>parent.ClientSize.Height+1)problems.Add("Out of bounds: "+c.Text);
            var label=c as Label;
            if(label!=null&&!String.IsNullOrEmpty(label.Text)) {
                var m=TextRenderer.MeasureText(label.Text,label.Font,new Size(Math.Max(1,label.Width),32767),TextFormatFlags.WordBreak|TextFormatFlags.TextBoxControl);
                if(m.Height>label.Height+2)problems.Add("Clipped label: "+label.Text);
            }
            CheckPreviewTree(c,problems);
        }
    }
    public Bitmap RenderPreview(){return RenderStagePreview("initial",96);}
    public Bitmap RenderCompletePreview(){return RenderStagePreview("complete",96);}
#endif
}
#if QA
internal static class QaDesktop {
    [System.Runtime.InteropServices.DllImport("user32.dll",CharSet=System.Runtime.InteropServices.CharSet.Unicode,SetLastError=true)] static extern IntPtr CreateDesktop(string name,IntPtr device,IntPtr devmode,uint flags,uint access,IntPtr attributes);
    [System.Runtime.InteropServices.DllImport("user32.dll",SetLastError=true)] static extern bool SetThreadDesktop(IntPtr desktop);
    static IntPtr Handle; public static bool IsAttached {get{return Handle!=IntPtr.Zero;}}
    public static string Error; public static bool Attach(){Handle=CreateDesktop("AquaInstallerQA-"+Guid.NewGuid().ToString("N"),IntPtr.Zero,IntPtr.Zero,0,0x1FF,IntPtr.Zero);if(Handle==IntPtr.Zero){Error="CreateDesktop "+System.Runtime.InteropServices.Marshal.GetLastWin32Error();return false;}if(!SetThreadDesktop(Handle)){Error="SetThreadDesktop "+System.Runtime.InteropServices.Marshal.GetLastWin32Error();return false;}return true;}
}
#endif
internal static class Program {
    [STAThread] public static int Main(string[] args) {
#if !UNINSTALLER
        if(args.Length==1&&args[0]=="--verify-package") {try {Payload.Load();return 0;}catch{return 1;}}
#endif
        #if QA
        if(args.Length==2&&(args[0]=="--preview"||args[0]=="--paint-stress")) {int result=1; var th=new Thread(()=>{if(!QaDesktop.Attach()){Directory.CreateDirectory(args[1]);File.WriteAllText(Path.Combine(args[1],"preview-error.txt"),QaDesktop.Error);return;} Application.EnableVisualStyles();Application.SetCompatibleTextRenderingDefault(false);result=args[0]=="--paint-stress"?SelfTest.PaintStress(args[1]):SelfTest.Preview(args[1]);});th.SetApartmentState(ApartmentState.STA);th.Start();th.Join();return result;}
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
