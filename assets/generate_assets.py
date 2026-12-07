#!/usr/bin/env python3
"""JokerShell visual asset generator (docs/06).

Produces, from a shared primitive scene description:
  - 6 mascot states as scalable SVG (viewBox 0 0 100 100)  -> assets/mascot/svg/
  - rasterized PNG at 32/64/128/256 px for software rendering -> assets/mascot/png/
  - a linear icon set (1.5px stroke)                        -> assets/icons/
  - theme token files (dark / light / high-contrast JSON)   -> assets/themes/

Requires Pillow (PIL) for PNG rasterization. SVG is plain text (no dependency).
"""
from __future__ import annotations

import json
import math
from pathlib import Path

from PIL import Image, ImageDraw

ROOT = Path(__file__).resolve().parent

# ---------------------------------------------------------------------------
# Palette from docs/06 §3
# ---------------------------------------------------------------------------
DARK = {
    "bg": "#1A2230", "panel": "#232E3F", "border": "#334159",
    "text": "#E6EDF5", "muted": "#9AAAC0", "primary": "#2F4A6D",
    "accent": "#E39A3D", "accent_light": "#F2B865", "nose": "#D9604F",
    "skin": "#F6D7B8", "hair": "#C98A3E", "shirt": "#F5F7FA",
    "vest": "#2F4A6D", "blush": "#E9988C", "white": "#FFFFFF",
    "success": "#3E9D6E", "warning": "#D98E34", "error": "#D4544C", "info": "#4A7FB5",
}
LIGHT = {
    "bg": "#F5F7FA", "panel": "#FFFFFF", "border": "#E3E8EF",
    "text": "#1F2A3A", "muted": "#6B7A90", "primary": "#2F4A6D",
    "accent": "#E39A3D", "accent_light": "#F2B865", "nose": "#D9604F",
    "skin": "#F6D7B8", "hair": "#C98A3E", "shirt": "#F5F7FA",
    "vest": "#2F4A6D", "blush": "#E9988C", "white": "#FFFFFF",
    "success": "#3E9D6E", "warning": "#D98E34", "error": "#D4544C", "info": "#4A7FB5",
}

STATES = ["welcome", "thinking", "busy", "success", "confused", "cheer"]


# ---------------------------------------------------------------------------
# Scene primitives: list of dicts rendered to both PIL and SVG
# ---------------------------------------------------------------------------
def scene_for(state: str, c: dict) -> list[dict]:
    s: list[dict] = []
    def circle(cx, cy, r, fill=None, stroke=None, sw=1):
        s.append(dict(t="circle", cx=cx, cy=cy, r=r, fill=fill, stroke=stroke, sw=sw))
    def ellipse(box, fill=None, stroke=None, sw=1):
        s.append(dict(t="ellipse", box=box, fill=fill, stroke=stroke, sw=sw))
    def poly(pts, fill=None, stroke=None, sw=1):
        s.append(dict(t="poly", pts=pts, fill=fill, stroke=stroke, sw=sw))
    def line(pts, stroke, sw=1.5):
        s.append(dict(t="line", pts=pts, stroke=stroke, sw=sw))
    def arc(box, start, end, stroke, sw=1.5):
        s.append(dict(t="arc", box=box, start=start, end=end, stroke=stroke, sw=sw))
    def text(x, y, value, fill, size=16):
        s.append(dict(t="text", x=x, y=y, value=value, fill=fill, size=size))

    # ---- Hair (behind head) ----
    for hx, hy, hr in [(24, 36, 13), (76, 36, 13), (50, 22, 16), (30, 24, 11), (70, 24, 11)]:
        circle(hx, hy, hr, c["hair"])

    # ---- Head ----
    circle(50, 48, 30, c["skin"], c["border"], 1.2)

    # ---- Cone hat with pompom (accent, restrained) ----
    poly([(32, 26), (50, 2), (68, 26)], c["accent"], c["border"], 1)
    circle(50, 2, 5, c["accent_light"], c["border"], 1)
    line([(32, 26), (68, 26)], c["primary"], 2)

    # ---- Eyes / expression ----
    if state == "success":
        line([(39, 46), (45, 46)], c["text"], 2.2)      # wink
        circle(61, 46, 3.2, c["text"])                   # open eye
    elif state == "thinking" or state == "confused":
        circle(39, 47, 3.2, c["text"])
        circle(61, 47, 3.2, c["text"])
    else:
        circle(39, 46, 3.4, c["text"])
        circle(61, 46, 3.4, c["text"])

    # ---- Blush ----
    ellipse((30, 53, 40, 58), c["blush"])
    ellipse((60, 53, 70, 58), c["blush"])

    # ---- Nose (small, round, signature) ----
    circle(50, 54, 4.5, c["nose"], c["border"], 0.8)

    # ---- Mouth ----
    if state in ("confused",):
        arc((42, 58, 58, 68), 200, 340, c["text"], 1.8)   # small unsure mouth
    else:
        arc((40, 57, 60, 70), 20, 160, c["text"], 2.0)    # smile

    # ---- Headset (ops feel) ----
    arc((18, 30, 82, 62), 180, 360, c["primary"], 2.5)
    ellipse((16, 45, 22, 57), c["primary"])
    line([(20, 55), (33, 62)], c["primary"], 2)

    # ---- Body: business vest + bowtie + tool belt ----
    poly([(30, 78), (70, 78), (78, 98), (22, 98)], c["shirt"], c["border"], 1)
    poly([(38, 78), (62, 78), (58, 98), (42, 98)], c["vest"])
    poly([(46, 79), (50, 84), (54, 79), (54, 89), (50, 86), (46, 89)], c["accent"])  # bowtie
    line([(22, 92), (78, 92)], c["primary"], 2)          # tool belt

    # ---- State-specific accessories ----
    if state == "welcome":
        # waving hand
        line([(76, 82), (90, 66)], c["skin"], 5)
        circle(90, 64, 4, c["skin"], c["border"], 0.8)
        line([(86, 60), (90, 64)], c["skin"], 2)
    elif state == "thinking":
        text(78, 24, "?", c["accent"], 22)
        circle(74, 70, 4, c["skin"], c["border"], 0.8)  # hand on chin
    elif state == "busy":
        # juggling balls
        circle(20, 20, 5, c["accent"])
        circle(50, 12, 5, c["primary"])
        circle(80, 20, 5, c["accent_light"])
        line([(18, 26), (48, 16)], c["muted"], 1)
        line([(52, 16), (78, 26)], c["muted"], 1)
    elif state == "success":
        # thumbs up
        poly([(74, 90), (82, 90), (84, 78), (90, 78), (90, 92), (84, 98), (74, 98)], c["accent"], c["border"], 1)
    elif state == "confused":
        text(74, 26, "?", c["accent"], 20)
        line([(30, 74), (70, 78)], c["muted"], 1)  # tilt cue
    elif state == "cheer":
        # small flag
        line([(78, 88), (78, 58)], c["primary"], 2)
        poly([(78, 58), (96, 62), (78, 68)], c["accent"])

    return s


# ---------------------------------------------------------------------------
# SVG rendering (viewBox 0 0 100 100 -> scales to any requested size)
# ---------------------------------------------------------------------------
def _svg_color(v):
    return v or "none"

def scene_to_svg(scene: list[dict], bg: str) -> str:
    parts = [
        '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 100 100" '
        'width="100%" height="100%" role="img">',
        f'  <rect x="0" y="0" width="100" height="100" rx="14" fill="{bg}"/>',
    ]
    for p in scene:
        t = p["t"]
        fill = _svg_color(p.get("fill"))
        stroke = _svg_color(p.get("stroke"))
        sw = p.get("sw", 1)
        if t == "circle":
            parts.append(f'  <circle cx="{p["cx"]}" cy="{p["cy"]}" r="{p["r"]}" '
                         f'fill="{fill}" stroke="{stroke}" stroke-width="{sw}"/>')
        elif t == "ellipse":
            x0, y0, x1, y1 = p["box"]
            parts.append(f'  <ellipse cx="{(x0+x1)/2}" cy="{(y0+y1)/2}" '
                         f'rx="{(x1-x0)/2}" ry="{(y1-y0)/2}" '
                         f'fill="{fill}" stroke="{stroke}" stroke-width="{sw}"/>')
        elif t == "poly":
            pts = " ".join(f"{x},{y}" for x, y in p["pts"])
            parts.append(f'  <polygon points="{pts}" fill="{fill}" '
                         f'stroke="{stroke}" stroke-width="{sw}"/>')
        elif t == "line":
            pts = " ".join(f"{x},{y}" for x, y in p["pts"])
            parts.append(f'  <polyline points="{pts}" fill="none" '
                         f'stroke="{stroke}" stroke-width="{sw}" '
                         f'stroke-linecap="round" stroke-linejoin="round"/>')
        elif t == "arc":
            x0, y0, x1, y1 = p["box"]
            # Convert degree angles to SVG arc endpoints
            a0, a1 = math.radians(p["start"]), math.radians(p["end"])
            rx, ry = (x1 - x0) / 2, (y1 - y0) / 2
            cx, cy = (x0 + x1) / 2, (y0 + y1) / 2
            px, py = cx + rx * math.cos(a0), cy + ry * math.sin(a0)
            qx, qy = cx + rx * math.cos(a1), cy + ry * math.sin(a1)
            large = 1 if (p["end"] - p["start"]) > 180 else 0
            parts.append(f'  <path d="M {px:.2f},{py:.2f} A {rx},{ry} 0 {large} 1 {qx:.2f},{qy:.2f}" '
                         f'fill="none" stroke="{stroke}" stroke-width="{sw}" stroke-linecap="round"/>')
        elif t == "text":
            parts.append(f'  <text x="{p["x"]}" y="{p["y"]}" fill="{fill}" '
                         f'font-size="{p["size"]}" font-family="sans-serif" '
                         f'font-weight="700">{p["value"]}</text>')
    parts.append("</svg>")
    return "\n".join(parts) + "\n"


# ---------------------------------------------------------------------------
# PIL rendering for rasterized sizes
# ---------------------------------------------------------------------------
def scene_to_png(scene: list[dict], bg: str, size: int, path: Path) -> None:
    scale = size / 100.0
    img = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    d.rounded_rectangle([0, 0, size - 1, size - 1], radius=int(14 * scale), fill=bg)

    def col(v):
        if not v:
            return None
        v = v.lstrip("#")
        return (int(v[0:2], 16), int(v[2:4], 16), int(v[4:6], 16), 255)

    def sc(pts):
        return [(x * scale, y * scale) for x, y in pts]

    for p in scene:
        t = p["t"]
        fill = col(p.get("fill"))
        stroke = col(p.get("stroke"))
        sw = max(1, int(round(p.get("sw", 1) * scale)))
        if t == "circle":
            box = [(p["cx"] - p["r"]) * scale, (p["cy"] - p["r"]) * scale,
                   (p["cx"] + p["r"]) * scale, (p["cy"] + p["r"]) * scale]
            d.ellipse(box, fill=fill, outline=stroke, width=sw)
        elif t == "ellipse":
            d.ellipse(sc([(p["box"][0], p["box"][1]), (p["box"][2], p["box"][3])]),
                      fill=fill, outline=stroke, width=sw)
        elif t == "poly":
            d.polygon(sc(p["pts"]), fill=fill)
            if stroke:
                d.line(sc(p["pts"]) + [sc(p["pts"])[0]], fill=stroke, width=sw, joint="curve")
        elif t == "line":
            d.line(sc(p["pts"]), fill=stroke, width=sw, joint="curve")
        elif t == "arc":
            x0, y0, x1, y1 = p["box"]
            d.arc([x0 * scale, y0 * scale, x1 * scale, y1 * scale],
                  start=p["start"], end=p["end"], fill=stroke, width=sw)
        elif t == "text":
            try:
                from PIL import ImageFont
                font = ImageFont.truetype("arial.ttf", max(8, int(p["size"] * scale)))
            except Exception:
                font = ImageFont.load_default()
            d.text((p["x"] * scale, p["y"] * scale), p["value"], fill=fill, font=font)
    img.save(path)


# ---------------------------------------------------------------------------
# Icon set (linear, 1.5px stroke) -- emitted as SVG strings in 24x24 space
# ---------------------------------------------------------------------------
ICONS: dict[str, str] = {
    "connection": '<circle cx="12" cy="12" r="3"/><path d="M5.6 5.6a9 9 0 0 0 0 12.8M18.4 5.6a9 9 0 0 1 0 12.8M8.5 8.5a5 5 0 0 0 0 7M15.5 8.5a5 5 0 0 1 0 7"/>',
    "terminal": '<rect x="3" y="4" width="18" height="16" rx="2"/><path d="M7 9l3 3-3 3M13 15h4"/>',
    "folder": '<path d="M3 6h6l2 2h10v10a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V6z"/>',
    "upload": '<path d="M12 16V4M7 9l5-5 5 5M4 17v2a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-2"/>',
    "download": '<path d="M12 4v12M7 11l5 5 5-5M4 17v2a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-2"/>',
    "transfer": '<path d="M4 8h13M14 5l3 3-3 3M20 16H7M10 13l-3 3 3 3"/>',
    "forward": '<circle cx="6" cy="12" r="2"/><circle cx="18" cy="6" r="2"/><circle cx="18" cy="18" r="2"/><path d="M8 12h4M12 12l6-6M12 12l6 6"/>',
    "ai": '<path d="M12 3l1.8 5.2L19 10l-5.2 1.8L12 17l-1.8-5.2L5 10l5.2-1.8L12 3z"/><path d="M18 16l.9 2.1L21 19l-2.1.9L18 22l-.9-2.1L15 19l2.1-.9L18 16z"/>',
    "settings": '<circle cx="12" cy="12" r="3"/><path d="M12 2v3M12 19v3M4.2 4.2l2.1 2.1M17.7 17.7l2.1 2.1M2 12h3M19 12h3M4.2 19.8l2.1-2.1M17.7 6.3l2.1-2.1"/>',
    "search": '<circle cx="10.5" cy="10.5" r="6.5"/><path d="M15.5 15.5L21 21"/>',
    "refresh": '<path d="M20 11a8 8 0 1 0-2.3 6M20 5v6h-6"/>',
    "close": '<path d="M5 5l14 14M19 5L5 19"/>',
}

def icon_svg(body: str) -> str:
    return (
        '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" '
        'fill="none" stroke="currentColor" stroke-width="1.5" '
        'stroke-linecap="round" stroke-linejoin="round">'
        + body + "</svg>\n"
    )


# ---------------------------------------------------------------------------
# Theme tokens
# ---------------------------------------------------------------------------
THEMES = {
    "dark": dict(name="JokerShell Dark", color_scheme="dark", tokens=DARK),
    "light": dict(name="JokerShell Light", color_scheme="light", tokens=LIGHT),
    "high-contrast": dict(
        name="JokerShell High Contrast", color_scheme="dark",
        tokens={**DARK, "bg": "#000000", "panel": "#0A0A0A", "border": "#FFFFFF",
                "text": "#FFFFFF", "muted": "#E0E0E0", "primary": "#4A90FF",
                "accent": "#FFD400", "success": "#00FF88", "error": "#FF4444"},
    ),
}


def main() -> None:
    mascot_svg = ROOT / "mascot" / "svg"
    mascot_png = ROOT / "mascot" / "png"
    icons_dir = ROOT / "icons"
    themes_dir = ROOT / "themes"
    for d in (mascot_svg, mascot_png, icons_dir, themes_dir):
        d.mkdir(parents=True, exist_ok=True)

    count = 0
    for state in STATES:
        for variant, palette in (("dark", DARK), ("light", LIGHT)):
            scene = scene_for(state, palette)
            (mascot_svg / f"{state}-{variant}.svg").write_text(
                scene_to_svg(scene, palette["bg"]), encoding="utf-8")
            count += 1
            for size in (32, 64, 128, 256):
                scene_to_png(scene, palette["bg"], size,
                             mascot_png / f"{state}-{variant}-{size}.png")
                count += 1

    for name, body in ICONS.items():
        (icons_dir / f"{name}.svg").write_text(icon_svg(body), encoding="utf-8")
        count += 1

    for name, tokens in THEMES.items():
        (themes_dir / f"{name}.json").write_text(
            json.dumps(tokens, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        count += 1

    print(f"generated {count} asset files under {ROOT}")


if __name__ == "__main__":
    main()
