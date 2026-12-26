"""Draws assets/icon.ico. Needs `pip install pillow`. Usage: icon.py [preview.png]"""

import math
import pathlib
import sys

from PIL import Image, ImageDraw

BLUE, WHITE = (38, 110, 200, 255), (255, 255, 255, 255)


def draw(size):
    n = size * 8  # Drawn larger, then reduced for smooth edges.
    image = Image.new("RGBA", (n, n), BLUE[:3] + (0,))
    d = ImageDraw.Draw(image)
    d.ellipse((n * 0.01, n * 0.01, n * 0.99, n * 0.99), fill=BLUE)
    is_small = size < 32
    if not is_small:
        r, width = n * 0.375, n * 0.06
        for start in (200, 20):  # Clockwise, with the arrow at the end.
            end = start + 118
            box = [n / 2 - r - width / 2] * 2 + [n / 2 + r + width / 2] * 2
            d.arc(box, start, end, fill=WHITE, width=round(width))
            points = []
            for angle, distance in ((end - 2, r - width * 1.5), (end - 2, r + width * 1.5), (end + 24, r)):
                a = math.radians(angle)
                points.append((n / 2 + distance * math.cos(a), n / 2 + distance * math.sin(a)))
            d.polygon(points, fill=WHITE)
    # Small sizes show only the padlock, larger.
    s = n * (1.0 if is_small else 0.62)
    x, y = n / 2, n / 2 + s * 0.02

    def box(left, top, right, bottom):
        return (x + left * s, y + top * s, x + right * s, y + bottom * s)

    line = round(s * 0.085)
    d.arc(box(-0.17, -0.33, 0.17, 0.01), 180, 360, fill=WHITE, width=line)
    for side in (-0.17, 0.085):
        d.rectangle(box(side, -0.165, side + 0.085, 0.0), fill=WHITE)
    d.rounded_rectangle(box(-0.26, -0.05, 0.26, 0.3), radius=s * 0.05, fill=WHITE)
    d.ellipse(box(-0.055, 0.04, 0.055, 0.15), fill=BLUE)
    d.rectangle(box(-0.025, 0.1, 0.025, 0.22), fill=BLUE)
    return image.resize((size, size), Image.LANCZOS)


sizes = [16, 20, 24, 32, 40, 48, 64, 256]
images = [draw(size) for size in sizes]
target = pathlib.Path(__file__).parent.parent / "assets" / "icon.ico"
images[-1].save(target, sizes=[(s, s) for s in sizes], append_images=images[:-1])
if len(sys.argv) > 1:
    sheet = Image.new("RGB", (560, 540), "white")
    ImageDraw.Draw(sheet).rectangle((0, 270, 560, 540), fill=(32, 32, 32))
    for top in (5, 275):
        left = 5
        for image in [images[-1], *images[:-1]]:
            sheet.paste(image, (left, top), image)
            left += image.width + 6
    sheet.save(sys.argv[1])
