// Стекло панели дока AquaShell (в духе Liquid Glass macOS 26).
// Liquid = 0: матовое (сильное размытие, тёмная тонировка, тонкая кромка).
// Liquid = 1: жидкое (мягкий фон, лёгкое преломление у края).
// Фон под окном лежит в Backdrop (размер окна, с mip-уровнями). Вывод premultiplied alpha.

cbuffer Params : register(b0)
{
    float2 ViewSize;
    float2 PanelCenter;
    float2 PanelHalf;
    float  Radius;
    float  Liquid;
    float  Time;
    float  Dpi;
    float2 Mouse;
    float  Opacity;
    float  Popup;
    float  Matte;
    float  PopupBackdrop;
    float4 SampleBounds;
    float4 LiquidControls; // matte, transparency, diffusion, reserved
};

Texture2D    Backdrop : register(t0);
SamplerState Lin      : register(s0);

struct VSOutput
{
    float4 Position : SV_Position;
    float2 UV       : TEXCOORD0;
};

VSOutput VSMain(uint vertexID : SV_VertexID)
{
    float2 uv = float2(float((vertexID << 1u) & 2u), float(vertexID & 2u));
    VSOutput o;
    o.Position = float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    o.UV = uv;
    return o;
}

// Скругление с непрерывной кривизной (суперэллипс степени 4), расстояние в пикселях.
float RoundedRectSDF(float2 p, float2 h, float r)
{
    float2 q = abs(p) - (h - r);
    float2 c = max(q, float2(0.0, 0.0));
    float peak = max(c.x, c.y);
    if (peak <= 0.0)
        return max(q.x, q.y) - r;
    float2 t = c / peak;
    float2 t2 = t * t;
    float n = sqrt(sqrt(dot(t2, t2)));
    float g = length(t2 * t) / (n * n * n);
    return (peak * n - r) / g;
}

float PanelSDF(float2 p, float2 h, float r)
{
    return RoundedRectSDF(p, h, r);
}

// Внешняя нормаль формы (центральные разности).
float2 PanelNormal(float2 p, float2 h, float r)
{
    const float e = 0.5;
    float dx = PanelSDF(p + float2(e, 0.0), h, r) - PanelSDF(p - float2(e, 0.0), h, r);
    float dy = PanelSDF(p + float2(0.0, e), h, r) - PanelSDF(p - float2(0.0, e), h, r);
    float2 g = float2(dx, dy);
    float l = length(g);
    return l > 1e-5 ? g / l : float2(0.0, -1.0);
}

float3 BackdropAt(float2 pos, float lod)
{
    // Mip-уровни у границы частичного захвата могут содержать старый фон.
    float2 span = SampleBounds.zw - SampleBounds.xy;
    float guard = lod > 0.0 ? 1.5 * exp2(ceil(lod)) : 0.5;
    float2 inset = min(guard, span * 0.5);
    float2 lo = SampleBounds.xy + inset * step(0.5, SampleBounds.xy);
    float2 hi = SampleBounds.zw - inset * step(0.5, ViewSize - SampleBounds.zw);
    return Backdrop.SampleLevel(Lin, clamp(pos, lo, hi) / ViewSize, lod).rgb;
}

// Размытый фон: диск из 12 выборок (золотой угол) на mip-уровне ниже заданного.
// lvl: «уровень размытия», радиус пятна примерно 2^lvl пикселей. Гладко, без квадратов от mip.
float3 BlurredBackdrop(float2 pos, float lvl)
{
    float rad = exp2(lvl) * 0.8;
    float2 span = SampleBounds.zw - SampleBounds.xy;
    float lod = clamp(lvl - 1.5, 0.0, floor(log2(max(min(span.x, span.y) / 4.0, 1.0))));
    float3 acc = BackdropAt(pos, lod);
    float wsum = 1.0;
    [unroll]
    for (int i = 0; i < 12; i++)
    {
        float fi = (float)i;
        float a = fi * 2.39996323;
        float rr = sqrt((fi + 0.5) / 12.0);
        float w = 1.0 - 0.45 * rr;          // центр чуть весомее: мягкий, «гауссов» спад
        float2 o = float2(cos(a), sin(a)) * (rr * rad);
        acc += BackdropAt(pos + o, lod) * w;
        wsum += w;
    }
    return acc / wsum;
}

float Luma(float3 c) { return dot(c, float3(0.2126, 0.7152, 0.0722)); }

float4 PSMain(VSOutput input) : SV_Target0
{
    float2 px = input.Position.xy;
    float dpi = max(Dpi, 0.25);
    float2 h = max(PanelHalf, float2(2.0, 2.0));
    float r = clamp(Radius, 0.0, min(h.x, h.y));
    float2 p = px - PanelCenter;
    float lq = saturate(Liquid);
    float op = saturate(Opacity);
    // The dock transition gets its existing polish; the shared popup layer
    // receives separate optical treatment.
    float polish = lq * (1.0 - saturate(PopupBackdrop)) * (1.0 - saturate(Matte));
    // Popup glass gets its own optical treatment. Do not copy sharp wallpaper
    // detail into windows: a soft transmitted field plus a sharper, bent bevel.
    float popupGlass = lq * saturate(PopupBackdrop) * saturate(1.0 - Matte);
    bool translucent = PopupBackdrop > 1.5;
    float popupLiquid = saturate(PopupBackdrop) * lq;
    float matteControl = saturate(LiquidControls.x);
    float transparencyControl = saturate(LiquidControls.y);
    float diffusionControl = saturate(LiquidControls.z);
    float optic = max(polish, max(popupGlass * 0.9, translucent ? lq : 0.0));

    float sd = PanelSDF(p, h, r);
    float aa = clamp(fwidth(sd), 0.75, 1.5);
    float cov = saturate(0.5 - sd / aa);

    // ---- мягкая тень снаружи формы, сдвинута вниз ----
    float shadowA = 0.0;
    [branch]
    if (sd > -1.5)
    {
        float blur = lerp(18.0, 4.6, Popup) * dpi;
        float ds = PanelSDF(p - float2(0.0, lerp(3.0, 1.2, Popup) * dpi), h, r);
        float f = 1.0 - smoothstep(0.0, 1.0, saturate(ds / blur));
        shadowA = 0.30 * f * f;
    }

    [branch]
    if (cov <= 0.0)
        return float4(0.0, 0.0, 0.0, shadowA * op);

    float depth = max(-sd, 0.0);              // глубина внутрь от края, px
    float2 n = PanelNormal(p, h, r);          // внешняя нормаль
    float minHalf = min(h.x, h.y);

    float hScale = clamp(log2(max(2.0 * h.y, 8.0) / 60.0), -2.0, 2.0);
    float lvl = lerp(lerp(5.0, 2.5, lq) + hScale, 4.0 + log2(dpi), Popup);
    // Reveal more of the backdrop's texture when the glass transitions in.
    // The blurred disk still uses the same 13 texture samples.
    lvl -= 0.62 * polish;
    lvl += 0.50 * popupGlass; // retain diffuse transmission in content-heavy cards
    lvl += 1.7 * diffusionControl * popupGlass; // larger mip/disk, same 13 texture samples

    // ---- линза у краёв: выборка смещается внутрь вдоль нормали ----
    float band = min((lerp(11.0, 7.0, Popup) + 2.5 * optic) * dpi, minHalf * 0.8);
    float edge = 1.0 - smoothstep(0.0, band, depth);
    float2 avail = min(px - SampleBounds.xy, SampleBounds.zw - px);
    float edgeSafe = smoothstep(0.0, 7.0 * dpi, min(avail.x, avail.y));
    // A broad, tapered bevel gives a visible bend to straight wallpaper lines.
    float bend = (lerp(6.0, 2.8, Popup) * lq + 6.5 * optic) * dpi;
    float3 tint = lerp(float3(28.0, 28.0, 32.0), float3(19.0, 20.0, 25.0), popupLiquid * matteControl) / 255.0;
    float3 col = tint;
    [branch]
    if (Matte < 1.0 && !translucent)
    {
        float3 sampled = BlurredBackdrop(px - n * (bend * edge * edgeSafe), lvl);
        float sat = lerp(1.10, 0.96, Popup);
        sampled = max(lerp(Luma(sampled).xxx, sampled, sat), 0.0);
        float panelTint = lerp(0.48, 0.68, smoothstep(0.18, 0.85, Luma(sampled)));
        float dockTint = lerp(0.38, 0.20, lq);
        // Keep bright wallpaper legible under the translucent surface without
        // making it too pale behind the app icons.
        float clarity = lerp(0.075, 0.035, smoothstep(0.30, 0.85, Luma(sampled))) * polish;
        float baseTint = lerp(dockTint - clarity, panelTint, Popup);
        // A text-bearing popup is not a dock even when its fresh capture has
        // fully faded in (Popup == 0). Keep the text field readable on white.
        float bright = smoothstep(0.18, 0.85, Luma(sampled));
        float readableTint = lerp(0.50, 0.88, bright);
        float tintAmount = lerp(baseTint, readableTint, saturate(matteControl * 1.35) * popupLiquid);
        tintAmount += popupLiquid * lerp(0.08, -0.12, transparencyControl);
        tintAmount = max(tintAmount, lerp(0.42, 0.75, bright) * popupLiquid);
        sampled = lerp(sampled, tint, saturate(tintAmount));
        // Limit wallpaper saturation on larger content surfaces; the edge bends
        // a real sampled backdrop where it is available without an extra tap.
        sampled = lerp(sampled, Luma(sampled).xxx, saturate(0.12 * popupGlass + 0.35 * popupLiquid * matteControl));
        // Кадр с защищённым содержимым может вернуть чёрные пиксели.
        sampled = max(sampled, tint * (0.90 * PopupBackdrop));
        float matte = lerp(Matte, 1.0, popupLiquid * matteControl * 0.48);
        col = lerp(sampled, tint, matte);
    }

    // лёгкий объём: верх панели чуть светлее (свет сверху)
    float yN = clamp(p.y / h.y, -1.0, 1.0);
    col += (lerp(0.028, 0.012, Popup) + 0.018 * optic) * saturate(-yN);

    // ---- внутренняя тень у краёв (стекло толстое у кромки) ----
    float inner = 1.0 - smoothstep(0.0, 4.0 * dpi, depth);
    col *= 1.0 - lerp(0.07, 0.025, Popup) * inner * saturate(n.y);

    // ---- матовая кромка 1px: сверху ярче, снизу слабее ----
    float rim1 = 1.0 - smoothstep(0.0, 1.0 * dpi + 0.35, depth);
    float topness = saturate(-n.y * 0.5 + 0.5);         // 1 сверху, 0 снизу
    float rimA = lerp(0.04, 0.14, topness) + optic * lerp(0.025, 0.055, topness);
    col = lerp(col, float3(1.0, 1.0, 1.0), rimA * rim1);

    // ---- блики жидкого стекла: дуга сверху-слева, слабее снизу-справа ----
    [branch]
    if (lq > 0.001)
    {
        float2 L = normalize(float2(-0.62, -0.78));     // направление на свет (вверх-влево)
        float2 q = p / h;                               // -1..1 по панели
        float tl = saturate(0.55 - 0.40 * (q.x + q.y)); // ближе к левому верхнему углу
        float br = saturate(0.55 + 0.40 * (q.x + q.y));
        float facing = saturate(dot(n, L));
        float back = saturate(dot(n, -L));
        float thin = 1.0 - smoothstep(0.2 * dpi, (1.35 + 0.6 * optic) * dpi, depth);
        float specTL = pow(facing, 3.0) * lerp(0.30, 1.0, tl);
        float specBR = pow(back, 3.0) * lerp(0.25, 1.0, br);
        float spec = thin * ((0.33 + 0.20 * optic) * specTL + (0.11 + 0.10 * optic) * specBR) * lerp(1.0, 0.6, Popup);
        col = lerp(col, float3(1.0, 1.0, 1.0), saturate(spec * lq));
        // The narrow inner reflection suggests a thick polished glass bevel.
        // Unlike bloom, it never spreads into the content or outside the panel.
        float bevel = smoothstep(0.75 * dpi, 1.6 * dpi, depth) *
                      (1.0 - smoothstep(1.6 * dpi, 3.8 * dpi, depth));
        float reflection = bevel * optic * (0.09 * specTL + 0.06 * specBR);
        col = lerp(col, float3(1.0, 1.0, 1.0), reflection);

        // мягкое пятно света вокруг курсора
        [branch]
        if (Mouse.x >= 0.0 && Mouse.y >= 0.0)
        {
            float2 dm = (px - Mouse) / (80.0 * dpi);
            float spot = exp(-2.2 * dot(dm, dm));
            col += lerp(0.035, 0.012, Popup) * lq * spot * edge;
        }
    }

    col = saturate(col);

    // premultiplied: панель поверх своей тени
    // No reliable capture: use actual composition alpha rather than a wallpaper
    // screenshot. It is an honest translucent fallback, not simulated refraction.
    float liquidBodyAlpha = lerp(0.98, 0.82, sqrt(transparencyControl));
    float bodyAlpha = translucent ? lerp(lerp(0.95, liquidBodyAlpha, lq), 0.98, edge) : 1.0;
    float a = cov * bodyAlpha + (1.0 - cov) * shadowA;
    return float4(col * cov * bodyAlpha, a) * op;
}
