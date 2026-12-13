"""Generate placeholder agent icons (a ring on a rounded square) and a
monochrome macOS template tray icon. Standard library only."""
import struct, sys, zlib, math, os

def png(w, h, px):
    raw = b"".join(b"\x00" + bytes(px[y*w*4:(y+1)*w*4]) for y in range(h))
    def chunk(t, d):
        c = struct.pack(">I", len(d)) + t + d
        return c + struct.pack(">I", zlib.crc32(t + d) & 0xffffffff)
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 6, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(raw, 9)) + chunk(b"IEND", b""))

def cover(f, x, y, ss=4):
    return sum(f(x + (i + .5) / ss, y + (j + .5) / ss) for i in range(ss) for j in range(ss)) / ss**2

def ring(cx, r_out, r_in):
    return lambda x, y: r_in <= math.hypot(x - cx, y - cx) <= r_out

def rounded(n, rad):
    def f(x, y):
        dx = max(rad - x, 0, x - (n - rad)); dy = max(rad - y, 0, y - (n - rad))
        return dx*dx + dy*dy <= rad*rad
    return f

def app_icon(n):
    bg, rg = rounded(n, n * .22), ring(n / 2, n * .32, n * .19)
    px = []
    for y in range(n):
        for x in range(n):
            a, r = cover(bg, x, y), cover(rg, x, y)
            col = [int(17*(1-r) + 255*r), int(42*(1-r) + 255*r), int(77*(1-r) + 255*r)]
            px += col + [int(255 * a)]
    return png(n, n, px)

def tray_icon(n):
    rg = ring(n / 2, n * .42, n * .26)
    px = []
    for y in range(n):
        for x in range(n):
            px += [0, 0, 0, int(255 * cover(rg, x, y))]
    return png(n, n, px)

out = sys.argv[1]
for name, n in [("32x32.png", 32), ("128x128.png", 128), ("128x128@2x.png", 256), ("icon.png", 512)]:
    open(os.path.join(out, name), "wb").write(app_icon(n))
open(os.path.join(out, "tray.png"), "wb").write(tray_icon(44))
# ICO with embedded PNGs (Vista+).
imgs = [(32, app_icon(32)), (256, app_icon(256))]
hdr = struct.pack("<HHH", 0, 1, len(imgs)); off = 6 + 16 * len(imgs); ents = b""
for n, d in imgs:
    ents += struct.pack("<BBBBHHII", n % 256, n % 256, 0, 0, 1, 32, len(d), off); off += len(d)
open(os.path.join(out, "icon.ico"), "wb").write(hdr + ents + b"".join(d for _, d in imgs))
