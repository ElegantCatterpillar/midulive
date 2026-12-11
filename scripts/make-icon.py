#!/usr/bin/env python3
"""Genera resources/AppIcon.icns y resources/AppIcon.ico: una antena de emisión en
pixel-art sobre el mismo cuadrado oscuro redondeado que los iconos de midterm y Mini.

Requiere Pillow; el .icns, además, `iconutil` (solo en macOS).
Uso: ./scripts/make-icon.py [preview.png]
"""
import subprocess
import sys
import tempfile
from pathlib import Path

from PIL import Image, ImageDraw

SIZE = 1024
SS = 4  # supersampling para suavizar el borde redondeado

INKS = {
    "L": (237, 237, 237),  # claro
    "M": (163, 163, 168),  # gris medio
    "B": (87, 168, 255),  # acento
}

# Punto en directo (acento) con dos ondas a cada lado; la exterior, más tenue.
ART = [
    "..M...........M..",
    ".M.............M.",
    "M...L.......L...M",
    "M..L...BBB...L..M",
    "M..L...BBB...L..M",
    "M..L...BBB...L..M",
    "M...L.......L...M",
    ".M.............M.",
    "..M...........M..",
]
PITCH = 38
CELL = PITCH - 4


def draw() -> Image.Image:
    s = SIZE * SS
    img = Image.new("RGBA", (s, s), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    # Cuerpo: rejilla de iconos de macOS (cuadrado de 824 con 100 de margen), como midterm.
    d.rounded_rectangle(
        (100 * SS, 100 * SS, 924 * SS - 1, 924 * SS - 1),
        radius=185 * SS,
        fill=(11, 11, 11, 255),
        outline=(41, 41, 41, 255),
        width=6 * SS,
    )
    width = PITCH * (len(ART[0]) - 1) + CELL
    height = PITCH * (len(ART) - 1) + CELL
    ox, oy = (SIZE - width) // 2, (SIZE - height) // 2
    for r, row in enumerate(ART):
        for c, ch in enumerate(row):
            if ch in INKS:
                x, y = (ox + c * PITCH) * SS, (oy + r * PITCH) * SS
                d.rectangle((x, y, x + CELL * SS - 1, y + CELL * SS - 1), fill=INKS[ch])
    return img.resize((SIZE, SIZE), Image.LANCZOS)


def main() -> None:
    root = Path(__file__).resolve().parent.parent
    master = draw()
    if len(sys.argv) > 1:  # vista previa: ./scripts/make-icon.py preview.png
        master.save(sys.argv[1])
        return
    # Windows: build.rs lo incrusta en el .exe (acceso directo, ventana y barra de tareas).
    ico = root / "resources" / "AppIcon.ico"
    master.save(ico, sizes=[(s, s) for s in (16, 20, 24, 32, 40, 48, 64, 128, 256)])
    print(f"Listo: {ico}")
    if sys.platform != "darwin":
        return
    with tempfile.TemporaryDirectory() as tmp:
        iconset = Path(tmp) / "AppIcon.iconset"
        iconset.mkdir()
        for size in (16, 32, 128, 256, 512):
            for scale in (1, 2):
                px = size * scale
                img = master if px == SIZE else master.resize((px, px), Image.LANCZOS)
                img.save(iconset / f"icon_{size}x{size}{'@2x' if scale == 2 else ''}.png")
        out = root / "resources" / "AppIcon.icns"
        subprocess.run(["iconutil", "-c", "icns", str(iconset), "-o", str(out)], check=True)
        print(f"Listo: {out}")


if __name__ == "__main__":
    main()
