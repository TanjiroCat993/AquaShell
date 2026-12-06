// Чёлка AquaShell: тело всегда чистый чёрный (#000, alpha 1). «Стекло» на чёрном это только
// тонкая кромка и блик по нижней грани; снаружи мягкая тень. Фон под окном не нужен.

cbuffer Params : register(b0)
{
    float2 ViewSize;
    float2 ShapeCenter;   // центр тела (верх тела уходит за край экрана на Radius)
    float2 ShapeHalf;     // половина размеров тела
    float  Radius;        // скругление нижних углов
    float  Glass;         // сила кромки и блика 0..1
    float  Time;
    float  Dpi;
    float  Shadow;        // 0..1, тень под раскрытой чёлкой
    float  Sweep;         // -1..1 бегущий блик (интро), вне диапазона = выключен
    float4 Tint;          // x: 1 = «пилюля», тело не прилегает к краю экрана (кромка и тень и сверху)
    float2 Mouse;
    float  Hover;
    float  Shoulder;      // радиус вогнутых «плечиков» у верхнего края
};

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

float ScreenTopLocal() { return -ShapeCenter.y; }

// Скругление с непрерывной кривизной (степень 4), расстояние в пикселях в первом приближении.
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

// Вогнутое «плечико»: квадрат s x s у верхнего края снаружи тела минус круг радиуса s.
float ShoulderSDF(float2 p, float2 h, float s, float side)
{
    float edgeX = side * h.x;
    float top = ScreenTopLocal();
    float2 boxC = float2(edgeX + side * 0.5 * s, top + 0.5 * s);
    float2 d = abs(p - boxC) - float2(0.5 * s, 0.5 * s);
    float sdBox = length(max(d, 0.0)) + min(max(d.x, d.y), 0.0);
    float2 cc = float2(edgeX + side * s, top + s);
    return max(sdBox, s - length(p - cc));
}

// Обычное круговое скругление: у пилюли концы должны быть полукругами (капсула).
float CapsuleSDF(float2 p, float2 h, float r)
{
    float2 q = abs(p) - (h - r);
    return length(max(q, float2(0.0, 0.0))) + min(max(q.x, q.y), 0.0) - r;
}

float ShapeSDF(float2 p)
{
    float2 h = max(ShapeHalf, float2(1.0, 1.0));
    float r = clamp(Radius, 0.0, min(h.x, h.y));
    [branch]
    if (Tint.x > 0.5)
        return CapsuleSDF(p, h, r);
    float sd = RoundedRectSDF(p, h, r);
    float s = Shoulder;
    [branch]
    if (s > 0.5)
    {
        sd = min(sd, ShoulderSDF(p, h, s, -1.0));
        sd = min(sd, ShoulderSDF(p, h, s, 1.0));
    }
    return sd;
}

float4 PSMain(VSOutput input) : SV_Target0
{
    float2 px = input.Position.xy;
    float2 p = px - ShapeCenter;
    float dpi = max(Dpi, 0.25);

    float sd = ShapeSDF(p);
    float aa = clamp(fwidth(sd), 0.75, 1.5);
    float cov = saturate(0.5 - sd / aa);

    // ---- тень снаружи: сдвинута вниз, мягкий спад ----
    float shadowA = 0.0;
    [branch]
    if (Shadow > 0.001 && sd > -1.0)
    {
        // тень только от тела (без плечиков) и гаснет к верхнему краю: иначе у плечиков серые «ушки»
        float2 hb = max(ShapeHalf, float2(1.0, 1.0));
        float ds = RoundedRectSDF(p - float2(0.0, 4.0 * dpi), hb, clamp(Radius, 0.0, min(hb.x, hb.y)));
        float f = 1.0 - smoothstep(0.0, 22.0 * dpi, max(ds, 0.0));
        float topCut = lerp(smoothstep(Shoulder, Shoulder + 14.0 * dpi, px.y), 1.0, saturate(Tint.x));
        shadowA = 0.55 * Shadow * f * f * topCut;
    }

    [branch]
    if (cov <= 0.0)
        return float4(0.0, 0.0, 0.0, shadowA);

    // ---- кромка и блик внутри чёрного тела ----
    float depth = max(-sd, 0.0);
    float yFromTop = px.y;                                     // экранная координата: верх окна = верх экрана
    float topFade = lerp(smoothstep(0.0, 10.0 * dpi, yFromTop), 1.0, saturate(Tint.x)); // верх срастается с краем экрана: без кромки
    float rimBand = 1.0 - smoothstep(0.0, 1.2 * dpi, depth);
    float glass = saturate(Glass);

    // где мы: у нижней грани (а не у боковых)
    float bottomY = ShapeCenter.y + ShapeHalf.y;
    float nearBottom = 1.0 - smoothstep(0.0, max(Radius, 2.0), bottomY - px.y);
    float xNorm = clamp(p.x / max(ShapeHalf.x, 1.0), -1.0, 1.0);

    float rim = (0.06 + 0.04 * saturate(Hover)) * glass * rimBand * topFade;
    float sheenBand = 1.0 - smoothstep(0.0, 1.5 * dpi, depth);
    float sheen = 0.10 * glass * (1.0 - xNorm * xNorm) * sheenBand * nearBottom;

    float sweep = 0.0;
    [branch]
    if (abs(Sweep) <= 1.2)
    {
        float sx = Sweep * ShapeHalf.x;
        float g = exp(-pow((p.x - sx) / (40.0 * dpi), 2.0));
        sweep = 0.45 * g * (1.0 - smoothstep(0.0, 2.5 * dpi, depth)) * topFade;
    }

    float light = saturate(rim + sheen + sweep);
    float3 col = float3(light, light, light);                  // белый блик поверх чёрного
    // премультиплированный вывод: тело поверх тени
    float a = cov + (1.0 - cov) * shadowA;
    return float4(col * cov, a);
}
