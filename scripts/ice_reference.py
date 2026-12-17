"""Reproducible, original 1080p50 hockey motion chart for RTMP tests (Pillow + NumPy).
The bottom-left luma code carries a 12-bit source index and its inverse.
A two-frame average always keeps the common eleven high bits in an aligned pair.
"""
import argparse
import math
import random
import subprocess
from pathlib import Path

import numpy as np
from PIL import Image, ImageDraw, ImageFont

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("target", type=Path)
parser.add_argument("--ffmpeg", default="ffmpeg")
parser.add_argument("--font", default="arialbd.ttf")
parser.add_argument("--seconds", type=int, default=64, choices=range(60, 82))
args = parser.parse_args()
rng = random.Random(127)
noise = np.random.default_rng(103)
fonts = {n: ImageFont.truetype(args.font, n) for n in (14, 17, 20, 25, 30, 43, 62)}
navy = "#071d36"
red = "#d71449"
blue = "#086ac6"
white = "#fffefa"
length = 4608
rink = Image.new("RGB", (length, 1080), navy)
g = ImageDraw.Draw(rink)
for y in range(18, 211, 26):
    for x in range(-10, length, 21):
        u, v = x + rng.randrange(7), y + rng.randrange(5)
        col = rng.choice((navy, "#496589", "#152946", "#d0ebe8", "#4060a1", red))
        g.ellipse((u-6, v-16, u+6, v-3), fill=rng.choice(("#eaac88", "#715845", "#b4cbe0")))
        g.rounded_rectangle((u-10, v-4, u+10, v+19), 7, fill=col)
        g.line((u-10, v+3, u+9, v+3), "#b0c5d2", 2)
for x in range(0, length, 160):
    g.line((x, 19, x, 211), "#708eae", 3)
    g.line((x+4, 19, x+4, 211), "#cfe5ff", 1)
g.rectangle((0, 205, length, 317), white)
g.rectangle((0, 202, length, 210), red)
g.rectangle((0, 306, length, 317), "#f8b13d")
for i in range(16):
    x = i * 320
    g.text((x+12, 215), ("SK  SPORT", "ICE  SERIES", "50p  TEST")[i%3],
           font=fonts[43], fill=(navy, red, blue)[i%3])
    g.text((x+15, 272), "SPEED   //   DETAIL   //   1920 × 1080", font=fonts[14], fill=navy)
    for k in range(9):
        g.line((x+276+4*k, 224, x+260+4*k, 292), navy, 2)
for y in range(318, 1080):
    c = int(32 * (y-318)/762)
    g.line((0, y, length, y), (204+c, 218+c, 233+c//2))
for x in (1000, 2304, 3600):
    g.line((x, 318, x, 1080), red if x == 2304 else blue, 28)
    for y in ((680,) if x == 2304 else (461, 901)):
        radius = 485 if x == 2304 else 270
        g.ellipse((x-radius, y-radius//2, x+radius, y+radius//2), outline=red, width=6)
        g.ellipse((x-17, y-10, x+17, y+10), fill=red)
g.text((2304, 680), "SK", font=fonts[62], anchor="mm", fill=navy)
scratches = ImageDraw.Draw(rink, "RGBA")
for _ in range(28500):
    x, y = rng.randrange(length), rng.randrange(318, 1080)
    scratches.line((x, y, x+rng.randrange(-74, 74), y+rng.randrange(-32, 32)),
                   rng.choice(((255,255,255,61), (61,110,161,22))), 1)
# A stationary inset with a fine luma gradient and 1-, 2- and 3-pixel lines.
panel = Image.new("RGB", (396, 98), navy)
g = ImageDraw.Draw(panel)
for i in range(380):
    c = 174 + round(77*i/379)
    g.line((i+8, 8, i+8, 58), (c, c+2, min(255, c+7)))
for i in range(175):
    x = 9+2*i+6*(i//30)
    g.line((x, 61, x, 88), white if i%2 else red, i//60+1)

def skater(img, x, y, size, phase, club, number, facing):
    d = ImageDraw.Draw(img)
    wave = math.sin(phase)
    lift = math.cos(phase)
    def pt(i,j):
        return round(x + i*size*facing), round(y + j*size)
    def line(points, color, width):
        d.line([pt(*p) for p in points], color, max(1, round(width*size)), joint="curve")
    def oval(i,j,w,h,color):
        a,b = pt(i,j)
        d.ellipse((a-w*size,b-h*size,a+w*size,b+h*size),color)
    color, trim = ((red,white),(navy,"#07d6ff"))[club]
    oval(0, 0, 79, 10, "#b0c1d5")
    for leg in (-1, 1):
        boot = -13 + leg*50*wave
        height = -12-max(0,leg*lift)*19
        knee = (15+leg*21*wave,-54)
        line([(-12,-99),knee,(boot,height)],navy,23)
        line([knee,(boot,height)],white,16)
        for t in (0.25, 0.47):
            a = knee[0]*(1-t)+boot*t
            b = knee[1]*(1-t)+height*t
            line([(a-8,b),(a+7,b)],color,6)
        line([(boot-11,height),(boot+19,height)],navy,13)
        line([(boot-13,height+8),(boot+22,height+8)],"#617184",3)
    bob = 5*lift
    line([(-19,-87),(9,-146+bob)],color,69)
    oval(8,-145+bob,35,19,color)
    line([(-47,-100), (15,-86)],trim,7)
    line([(-49,-93), (13,-79)],white,3)
    d.text(pt(-4,-126+bob), str(number), font=fonts[30 if size>.84 else 20], anchor="mm", fill=white)
    oval(24,-171+bob,18,21,"#ce8f70")
    oval(20,-183+bob,25,17,trim)
    line([(9,-180+bob),(46,-180+bob)],navy,5)
    line([(30,-175+bob),(43,-160+bob)],white,2)
    hand = 72+17*wave
    line([(31,-151+bob),(38,-115),(hand,-92)],color,23)
    line([(44,-112),(56,-102)],white,17)
    line([(20,-145),(hand+62,-4),(hand+92,-6)],navy,6)
    oval(hand,-92,14,12,navy)
    oval(38,-127,13,11,navy)

cmd = [args.ffmpeg, "-nostdin", "-loglevel", "error", "-n", "-f", "rawvideo", "-pix_fmt", "rgb24",
       "-s", "1920x1080", "-r", "50", "-i", "-", "-f", "lavfi", "-i",
       "sine=frequency=480:sample_rate=48000", "-shortest", "-vf", "scale=out_color_matrix=bt709:out_range=tv,format=yuv420p",
       "-color_range", "tv", "-colorspace", "bt709", "-color_trc", "bt709", "-color_primaries", "bt709",
       "-c:v", "libx264", "-threads", "5", "-preset", "veryfast", "-crf", "9", "-g", "50",
       "-c:a", "aac", "-b:a", "192k", "-ac", "2", "-af", "volume=0.15", "-movflags", "+faststart", str(args.target)]
with subprocess.Popen(cmd, stdin=subprocess.PIPE) as process:
    for n in range(50*args.seconds):
        t = n/50
        cam = round(1344 + 1140*math.sin(0.82*t) + 115*math.sin(1.97*t))
        img = rink.crop((cam, 0, cam+1920, 1080))
        for i in range(9):
            x = 960 + 840*math.sin(t*(0.6+i*.07)+i*3.1)
            y = 470 + i*65 + 44*math.sin(2*t+i)
            skater(img,x,y,.68+.073*i, 9.5*t+2*i, i%2, 11+i*7, 1 if math.cos(t*(0.6+i*.07)+i*3.1)>0 else -1)
        g = ImageDraw.Draw(img)
        x,y = 980 + 790*math.sin(t*1.6), 735+170*math.cos(3*t)
        g.ellipse((x-13,y-6,x+13,y+6),navy)
        img.paste(panel,(1476,38))
        g.rounded_rectangle((52,40,645,132),8,navy)
        g.rectangle((63,50,195,99),red)
        g.text((78,55),"ICE    3",font=fonts[30],fill=white)
        g.text((221,55),"2    SK",font=fonts[30],fill=white)
        g.text((361,53),f"03   {int(t)//60:02}:{int(t)%60:02}.{n%50:02}",font=fonts[30],fill=white)
        g.text((68,105),"SK SPORT    /    SYNTHETIC TEST    /    BT.709   •   50p    /    FRAME %04d"%n,
               font=fonts[14],fill=white)
        # Keep the code in its own protected, high-contrast block, away from detail ROIs.
        g.rectangle((40,1010,550,1062), navy)
        for k in range(24):
            bit = ((n >> (k%12)) & 1) ^ (k//12)
            g.rectangle((54+k*20,1020,72+k*20,1051),white if bit else navy)
        process.stdin.write(img.tobytes())
    process.stdin.close()
    if process.wait():
        raise SystemExit("reference encode failed")
