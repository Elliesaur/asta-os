#!/usr/bin/env python3
"""Turn the boot picture (docs/astaos-boot.svg) into what AstaBoot draws.

  host/splash.py SVG OUT.bin [PREVIEW.png]

AstaBoot has no SVG reader, so the picture's filled shapes are drawn here
into coverage masks, one per shape: how much of each pixel the shape covers
(0-255). AstaBoot paints each mask in its colour over the background, centred
on whatever screen the firmware gives it.

OUT.bin, little-endian:
  "ASPL" u8 version=1 u8 layers  u8 r,g,b (background)
  per layer: i16 x, i16 y (top-left, from the screen's centre)  u16 w, u16 h
             u8 r,g,b  then w*h coverage bytes
  the progress track: i16 x, i16 y, u16 w, u16 h  u8 r,g,b (the moving bar)

Only what the picture uses is understood: paths made of M L H V Q C Z, groups
with translate() and scale(), plain fills. The radial glow becomes its outer
colour, and the animations are AstaBoot's to do (it moves the bar itself).
Python's standard library only.
"""
import re, struct, sys, zlib
import xml.etree.ElementTree as ET

SCALE = 0.6          # of the picture's 1920x1080; fits a 1024x768 screen
SS = 4               # supersampling per axis
NS = "{http://www.w3.org/2000/svg}"


def colour(text):
    return tuple(int(text[i:i + 2], 16) for i in (1, 3, 5))


def transform(text, m):
    """m is (sx, sy, tx, ty); apply the transforms in `text` inside it."""
    sx, sy, tx, ty = m
    for name, args in re.findall(r"(\w+)\(([^)]*)\)", text or ""):
        v = [float(a) for a in re.split(r"[ ,]+", args.strip())]
        if name == "translate":
            tx, ty = tx + sx * v[0], ty + sy * (v[1] if len(v) > 1 else 0)
        elif name == "scale":
            sx, sy = sx * v[0], sy * (v[1] if len(v) > 1 else v[0])
        else:
            sys.exit(f"splash: transform {name} isn't supported")
    return sx, sy, tx, ty


def flatten(d, m):
    """The path's subpaths as closed polygons of screen points."""
    sx, sy, tx, ty = m
    tokens = re.findall(r"[MLHVQCZmlhvqcz]|-?\d*\.?\d+(?:e-?\d+)?", d)
    polys, cur, i, cmd = [], [], 0, None
    x = y = 0.0

    def num():
        nonlocal i
        i += 1
        return float(tokens[i - 1])

    def add(px, py):
        cur.append((px * sx + tx, py * sy + ty))

    while i < len(tokens):
        if tokens[i].isalpha():
            cmd = tokens[i]
            i += 1
        if cmd in "Zz":
            if cur:
                polys.append(cur)
            cur = []
            continue
        if cmd.islower():
            sys.exit("splash: relative path commands aren't supported")
        if cmd == "M":
            if cur:
                polys.append(cur)
            cur = []
            x, y = num(), num()
            add(x, y)
            cmd = "L"
        elif cmd == "L":
            x, y = num(), num()
            add(x, y)
        elif cmd == "H":
            x = num()
            add(x, y)
        elif cmd == "V":
            y = num()
            add(x, y)
        elif cmd == "Q":
            x1, y1, x2, y2 = num(), num(), num(), num()
            for k in range(1, 9):
                t = k / 8
                add((1 - t) ** 2 * x + 2 * (1 - t) * t * x1 + t * t * x2, (1 - t) ** 2 * y + 2 * (1 - t) * t * y1 + t * t * y2)
            x, y = x2, y2
        elif cmd == "C":
            x1, y1, x2, y2, x3, y3 = (num() for _ in range(6))
            for k in range(1, 13):
                t = k / 12
                a, b, c, e = (1 - t) ** 3, 3 * (1 - t) ** 2 * t, 3 * (1 - t) * t * t, t ** 3
                add(a * x + b * x1 + c * x2 + e * x3, a * y + b * y1 + c * y2 + e * y3)
            x, y = x3, y3
    if cur:
        polys.append(cur)
    return polys


def rasterise(polys):
    """(x, y, w, h, coverage bytes) for the polygons, non-zero fill."""
    xs = [p[0] for poly in polys for p in poly]
    ys = [p[1] for poly in polys for p in poly]
    x0, y0 = int(min(xs)) - 1, int(min(ys)) - 1
    w, h = int(max(xs)) + 2 - x0, int(max(ys)) + 2 - y0
    edges = []
    for poly in polys:
        for a, b in zip(poly, poly[1:] + poly[:1]):
            if a[1] != b[1]:
                edges.append((a, b, 1) if a[1] < b[1] else (b, a, -1))
    acc = [0] * (w * h)
    for row in range(h * SS):
        yy = y0 + (row + 0.5) / SS
        hits = []
        for (ax, ay), (bx, by), direction in edges:
            if ay <= yy < by:
                hits.append((ax + (yy - ay) * (bx - ax) / (by - ay), direction))
        hits.sort()
        winding, start = 0, None
        for hx, direction in hits:
            if winding == 0:
                start = hx
            winding += direction
            if winding == 0:
                first, last = int(round((start - x0) * SS)), int(round((hx - x0) * SS))
                base = (row // SS) * w
                for sub in range(max(first, 0), min(last, w * SS)):
                    acc[base + sub // SS] += 1
    full = SS * SS
    return x0, y0, w, h, bytes(min(255, v * 255 // full) for v in acc)


def png(path, w, h, rgb):
    def chunk(kind, data):
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))
    rows = b"".join(b"\x00" + rgb[y * w * 3:(y + 1) * w * 3] for y in range(h))
    open(path, "wb").write(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)) + chunk(b"IDAT", zlib.compress(rows, 9)) + chunk(b"IEND", b""))


def main():
    if len(sys.argv) not in (3, 4):
        sys.exit(__doc__)
    root = ET.parse(sys.argv[1]).getroot()
    view = [float(v) for v in root.get("viewBox").split()]
    cx, cy = view[2] / 2, view[3] / 2
    # Screen pixels from the centre: (picture - centre) * SCALE.
    base = (SCALE, SCALE, -cx * SCALE, -cy * SCALE)
    stops = [s.get("stop-color") for s in root.iter(NS + "stop")]
    background = colour(stops[-1])
    layers, track, bar = [], None, None

    def walk(node, m, clipped):
        nonlocal track, bar
        m = transform(node.get("transform"), m)
        clipped = clipped or node.get("clip-path") is not None
        tag = node.tag.replace(NS, "")
        if tag == "path":
            layers.append((colour(node.get("fill")), rasterise(flatten(node.get("d"), m))))
        elif tag == "rect" and node.get("fill-opacity"):
            sx, sy, tx, ty = m
            track = (round(float(node.get("x")) * sx + tx), round(float(node.get("y")) * sy + ty),
                     round(float(node.get("width")) * sx), max(2, round(float(node.get("height")) * sy)))
        elif tag == "rect" and clipped:
            bar = colour(node.get("fill"))
        if tag not in ("defs",):
            for child in node:
                walk(child, m, clipped)

    walk(root, base, False)
    if track is None or bar is None or not layers:
        sys.exit("splash: the picture has no shapes, or no progress track")
    out = b"ASPL" + bytes([1, len(layers)]) + bytes(background)
    for fill, (x, y, w, h, cover) in layers:
        out += struct.pack("<hhHH", x, y, w, h) + bytes(fill) + cover
    out += struct.pack("<hhHH", *track) + bytes(bar)
    open(sys.argv[2], "wb").write(out)
    print(f"== {sys.argv[2]} ({len(out) >> 10} KiB): {len(layers)} shapes, the widest {max(l[1][2] for l in layers)} px")

    if len(sys.argv) == 4:
        w, h = 1024, 768
        rgb = bytearray(bytes(background) * (w * h))
        for fill, (x, y, lw, lh, cover) in layers:
            for py in range(lh):
                for px in range(lw):
                    a = cover[py * lw + px]
                    if a:
                        o = ((y + h // 2 + py) * w + x + w // 2 + px) * 3
                        for k in range(3):
                            rgb[o + k] = (rgb[o + k] * (255 - a) + fill[k] * a) // 255
        tx, ty, tw, th = track
        for py in range(th):
            for px in range(tw):
                o = ((ty + h // 2 + py) * w + tx + w // 2 + px) * 3
                rgb[o:o + 3] = bytes(bar if px < tw // 3 else tuple((c * 225 + 244 * 30) // 255 for c in background))
        png(sys.argv[3], w, h, bytes(rgb))


if __name__ == "__main__":
    main()
