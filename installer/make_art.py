from PIL import Image, ImageDraw
import math
from pathlib import Path
out=Path(__file__).parent
n=512
im=Image.new("RGBA",(n,n))
mask=Image.new("L",(n,n))
ImageDraw.Draw(mask).rounded_rectangle((20,20,n-20,n-20),radius=122,fill=255)
for y in range(n):
    for x in range(n):
        t=min(1,max(0,(x*0.35+y*0.65)/n))
        im.putpixel((x,y),(int(18+12*t),int(142-68*t),int(224-33*t),mask.getpixel((x,y))))
d=ImageDraw.Draw(im)
# original stylized aqua wave: white flow and luminous sea-glass lower line
for j,col in [(0,(255,255,255,255)),(59,(166,252,238,255))]:
    pts=[]
    for i in range(250):
        x=126+i
        y=int(225+j+math.sin(i/249*2*math.pi-0.65)*38)
        pts.append((x,y))
    d.line(pts,fill=col,width=32,joint="curve")
    for x,y in (pts[0],pts[-1]):d.ellipse((x-16,y-16,x+16,y+16),fill=col)
im.save(out/"AquaShell.png")
im.save(out/"AquaShell.ico",sizes=[(16,16),(24,24),(32,32),(48,48),(64,64),(128,128),(256,256)])
