#!/usr/bin/env python3
"""生成 Codex Switch 方向 B（聚合分流枢纽）全套图标资源。

源文件：
  - `src-tauri/icons/cx-switch.svg`：纯矢量源稿（1024×1024，真透明外底）

本脚本使用 4× 超采样（4096×4096 → 1024×1024 LANCZOS）以与 SVG 严格一致的几何与配色绘制：
  1. `src-tauri/icons/cx-switch-app.png`（1024×1024 RGBA）
  2. `src-tauri/icons/icon.png`（1024×1024 RGBA）
  3. 调用本地 tauri CLI 派生 `32x32.png` / `128x128.png` / `128x128@2x.png` /
     `icon.ico` / `icon.icns` / `Square*.png` / `StoreLogo.png`
  4. 校验并补齐 `icon.ico` 全部 7 档尺寸（16/24/32/48/64/128/256），校验 `icon.icns` 魔数
  5. 生成 5 张 32×32 托盘状态图标（右下角高对比圆点 + 深色衬底）
  6. 写入 `ui/public/favicon.png`（256×256）并复制 `ui/public/cx-switch.svg`

用法：
    python scripts/gen-icons.py [--skip-tauri]

依赖：Pillow。
"""

from __future__ import annotations

import argparse
import math
import shutil
import struct
import subprocess
import sys
from pathlib import Path

from PIL import Image, ImageDraw, ImageFilter

REPO = Path(__file__).resolve().parent.parent
ICONS = REPO / "src-tauri" / "icons"
SVG_SRC = ICONS / "cx-switch.svg"
APP_SRC = ICONS / "cx-switch-app.png"
BASE_PNG = ICONS / "icon.png"
ICON_ICO = ICONS / "icon.ico"
ICON_ICNS = ICONS / "icon.icns"
FAVICON = REPO / "ui" / "public" / "favicon.png"
UI_SVG = REPO / "ui" / "public" / "cx-switch.svg"

CANVAS = 1024
SS = 4  # 4× supersampling
TRAY_SIZE = 64
ICO_SIZES = [(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)]
DESKTOP_UNUSED = ["android", "ios", "64x64.png"]

# Direction B colors (matching cx-switch.svg)
BG_TOP = (0x1B, 0x1E, 0x26)
BG_BOTTOM = (0x12, 0x14, 0x18)
BORDER_COLOR = (255, 255, 255, 31)  # ~12% opacity
SLATE = (0x52, 0x58, 0x66, 255)
ACCENT_LEFT = (0x60, 0xA5, 0xFA)
ACCENT_RIGHT = (0x22, 0xD3, 0xEE)
CHEVRON_WHITE = (0xF8, 0xFA, 0xFC, 255)
CYAN_GLOW = (0x22, 0xD3, 0xEE, 120)

# Tray status dots (bottom-right)
DOT_HALO_COLOR = (8, 10, 14, 245)
STATUS_COLORS = {
    "status-green": (34, 197, 94, 255),
    "status-green-dim": (34, 197, 94, 115),
    "status-yellow": (234, 179, 8, 255),
    "status-red": (239, 68, 68, 255),
    "status-blue": (56, 189, 248, 255),
}


def cubic_bezier(p0, p1, p2, p3, steps=240):
    pts = []
    for i in range(steps + 1):
        t = i / steps
        mt = 1.0 - t
        x = (mt**3) * p0[0] + 3 * (mt**2) * t * p1[0] + 3 * mt * (t**2) * p2[0] + (t**3) * p3[0]
        y = (mt**3) * p0[1] + 3 * (mt**2) * t * p1[1] + 3 * mt * (t**2) * p2[1] + (t**3) * p3[1]
        pts.append((x, y))
    return pts


def draw_thick_polyline(draw: ImageDraw.ImageDraw, pts, width: float, fill) -> None:
    r = width / 2.0
    for i in range(len(pts) - 1):
        x0, y0 = pts[i]
        x1, y1 = pts[i + 1]
        dx, dy = x1 - x0, y1 - y0
        dist = math.hypot(dx, dy)
        if dist == 0:
            continue
        nx, ny = -dy / dist * r, dx / dist * r
        draw.polygon([(x0 + nx, y0 + ny), (x1 + nx, y1 + ny), (x1 - nx, y1 - ny), (x0 - nx, y0 - ny)], fill=fill)
    for x, y in pts:
        draw.ellipse((x - r, y - r, x + r, y + r), fill=fill)


def make_vertical_gradient(w: int, h: int, top, bottom) -> Image.Image:
    strip = Image.new("RGBA", (1, h))
    for y in range(h):
        t = y / max(1, h - 1)
        c = tuple(round(top[i] + (bottom[i] - top[i]) * t) for i in range(3)) + (255,)
        strip.putpixel((0, y), c)
    return strip.resize((w, h), Image.NEAREST)


def make_horizontal_gradient(w: int, h: int, left, right, x0: int, x1: int) -> Image.Image:
    strip = Image.new("RGBA", (w, 1))
    span = max(1, x1 - x0)
    for x in range(w):
        t = max(0.0, min(1.0, (x - x0) / span))
        c = tuple(round(left[i] + (right[i] - left[i]) * t) for i in range(3)) + (255,)
        strip.putpixel((x, 0), c)
    return strip.resize((w, h), Image.NEAREST)


def render_direction_b(size: int, compact: bool = False) -> Image.Image:
    """Render Direction B hub mark with 4× supersampling.

    When compact=True (tray status icons), fill the entire canvas (0 px exterior padding)
    and enlarge/thicken internal chevron + branches for crisp 16×16 / 20×20 legibility.
    """
    S = size * SS
    s = S / 1024.0
    canvas = Image.new("RGBA", (S, S), (0, 0, 0, 0))

    # 1) Obsidian squircle base + vertical gradient
    base_mask = Image.new("L", (S, S), 0)
    md = ImageDraw.Draw(base_mask)
    pad = 52 * s if not compact else 0
    rx = 216 * s if not compact else 188 * s
    md.rounded_rectangle((pad, pad, S - pad, S - pad), radius=rx, fill=255)
    bg = make_vertical_gradient(S, S, BG_TOP, BG_BOTTOM)
    canvas.paste(bg, (0, 0), base_mask)

    # 2) Subtle inner bevel border
    border = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    bd = ImageDraw.Draw(border)
    bw = max(1, round((10 if not compact else 20) * s))
    bpad = pad + bw / 2.0
    bd.rounded_rectangle(
        (bpad, bpad, S - bpad, S - bpad),
        radius=max(1, rx - bw / 2.0),
        outline=BORDER_COLOR,
        width=bw,
    )
    canvas = Image.alpha_composite(canvas, border)

    # Transform inner glyph coordinates: compact mode scales ~1.24× around center (512, 512)
    gscale = 1.0 if not compact else 1.24
    goff_x = 0.0 if not compact else -14.0

    def gx(v: float) -> float:
        return (512.0 + (v - 512.0) * gscale + goff_x) * s

    def gy(v: float) -> float:
        return (512.0 + (v - 512.0) * gscale) * s

    # Branch/node stroke & radii
    branch_w = (44 if not compact else 74) * s
    center_w = (48 if not compact else 80) * s
    dot_r = (50 if not compact else 78) * s
    cdot_r = (52 if not compact else 82) * s
    chev_w = (64 if not compact else 100) * s

    # 3) Secondary slate branches + top/bottom dots
    sec = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    sd = ImageDraw.Draw(sec)
    top_pts = cubic_bezier(
        (gx(416), gy(512)), (gx(516), gy(512)), (gx(520), gy(312)), (gx(624), gy(312))
    ) + [(gx(710), gy(312))]
    bot_pts = cubic_bezier(
        (gx(416), gy(512)), (gx(516), gy(512)), (gx(520), gy(712)), (gx(624), gy(712))
    ) + [(gx(710), gy(712))]
    draw_thick_polyline(sd, top_pts, branch_w, SLATE)
    draw_thick_polyline(sd, bot_pts, branch_w, SLATE)
    for cy in (gy(312), gy(712)):
        cx = gx(736)
        sd.ellipse((cx - dot_r, cy - dot_r, cx + dot_r, cy + dot_r), fill=SLATE)
    canvas = Image.alpha_composite(canvas, sec)

    # 4) Center accent branch gradient + cyan glow + center dot
    accent_mask = Image.new("L", (S, S), 0)
    ad = ImageDraw.Draw(accent_mask)
    draw_thick_polyline(ad, [(gx(416), gy(512)), (gx(710), gy(512))], center_w, 255)
    cx, cy = gx(736), gy(512)
    ad.ellipse((cx - cdot_r, cy - cdot_r, cx + cdot_r, cy + cdot_r), fill=255)

    glow_src = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    gd = ImageDraw.Draw(glow_src)
    draw_thick_polyline(gd, [(gx(430), gy(512)), (gx(710), gy(512))], center_w * 1.15, CYAN_GLOW)
    gd.ellipse((cx - cdot_r * 1.18, cy - cdot_r * 1.18, cx + cdot_r * 1.18, cy + cdot_r * 1.18), fill=CYAN_GLOW)
    glow = glow_src.filter(ImageFilter.GaussianBlur(radius=(28 if not compact else 20) * s))
    # Keep glow clipped cleanly inside squircle base
    glow_clipped = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    glow_clipped.paste(glow, (0, 0), base_mask)
    canvas = Image.alpha_composite(canvas, glow_clipped)

    accent_grad = make_horizontal_gradient(S, S, ACCENT_LEFT, ACCENT_RIGHT, round(gx(416)), round(gx(788)))
    accent_layer = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    accent_layer.paste(accent_grad, (0, 0), accent_mask)
    canvas = Image.alpha_composite(canvas, accent_layer)

    # 5) Bold white chevron '>'
    chev = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    cd = ImageDraw.Draw(chev)
    chev_pts = [(gx(244), gy(378)), (gx(368), gy(512)), (gx(244), gy(646))]
    draw_thick_polyline(cd, chev_pts, chev_w, CHEVRON_WHITE)
    canvas = Image.alpha_composite(canvas, chev)

    return canvas.resize((size, size), Image.LANCZOS)


def read_ico_sizes(path: Path) -> set[tuple[int, int]]:
    data = path.read_bytes()
    if len(data) < 6:
        return set()
    _reserved, ico_type, count = struct.unpack_from("<HHH", data, 0)
    if ico_type != 1:
        return set()
    sizes = set()
    for i in range(count):
        off = 6 + i * 16
        if off + 16 > len(data):
            break
        w, h = data[off], data[off + 1]
        sizes.add((256 if w == 0 else w, 256 if h == 0 else h))
    return sizes


def ensure_full_ico(src: Image.Image) -> None:
    existing = read_ico_sizes(ICON_ICO) if ICON_ICO.exists() else set()
    required = set(ICO_SIZES)
    if not required.issubset(existing):
        print(f"ico: regenerating with all 7 sizes (previous: {sorted(existing)})")
        src.save(ICON_ICO, format="ICO", sizes=ICO_SIZES)
        existing = read_ico_sizes(ICON_ICO)
    if not required.issubset(existing):
        raise SystemExit(f"icon.ico missing required sizes: {sorted(required - existing)}")
    print(f"ico verified sizes: {sorted(existing)}")


def verify_icns() -> None:
    if not ICON_ICNS.exists():
        raise SystemExit(f"缺少 {ICON_ICNS}")
    head = ICON_ICNS.read_bytes()[:4]
    if head != b"icns":
        raise SystemExit(f"icon.icns 魔数异常: {head!r}")
    print(f"icns verified: {ICON_ICNS.stat().st_size} bytes, magic={head!r}")


def generate_status_icons() -> None:
    """Render 5 tray status PNGs (64×64, 4× supersampled, 0 px exterior padding) with bottom-right status dot."""
    S = TRAY_SIZE * SS
    base = render_direction_b(TRAY_SIZE, compact=True)
    for name, color in STATUS_COLORS.items():
        overlay = Image.new("RGBA", (S, S), (0, 0, 0, 0))
        od = ImageDraw.Draw(overlay)
        dot_r = round(S * 0.145)  # ~18.5px diameter on 64px canvas (~29% height)
        halo_r = dot_r + round(S * 0.04)
        margin = round(S * 0.025)
        cx = S - dot_r - margin
        cy = S - dot_r - margin
        od.ellipse((cx - halo_r, cy - halo_r, cx + halo_r, cy + halo_r), fill=DOT_HALO_COLOR)
        od.ellipse((cx - dot_r, cy - dot_r, cx + dot_r, cy + dot_r), fill=color)
        composed = Image.alpha_composite(base, overlay.resize((TRAY_SIZE, TRAY_SIZE), Image.LANCZOS))
        out = ICONS / f"{name}.png"
        composed.save(out)
        print(f"status icon: {name}.png ({TRAY_SIZE}x{TRAY_SIZE})")


def drop_desktop_unused() -> None:
    for rel in DESKTOP_UNUSED:
        target = ICONS / rel
        if target.is_dir():
            shutil.rmtree(target)
            print(f"cleanup: 删除 {rel}/")
        elif target.exists():
            target.unlink()
            print(f"cleanup: 删除 {rel}")


def tauri_cli() -> list[str] | None:
    for rel in ("ui/node_modules/.bin/tauri.cmd", "ui/node_modules/.bin/tauri"):
        path = REPO / rel
        if path.exists():
            return [str(path)]
    return None


def main() -> int:
    parser = argparse.ArgumentParser(description="生成 Codex Switch 方向 B 图标资源")
    parser.add_argument("--skip-tauri", action="store_true", help="跳过 tauri CLI")
    args = parser.parse_args()

    if not SVG_SRC.exists():
        raise SystemExit(f"缺少矢量源稿：{SVG_SRC}")

    app_icon = render_direction_b(CANVAS, compact=False)
    app_icon.save(APP_SRC)
    app_icon.save(BASE_PNG)
    print(f"render: {APP_SRC.name}, {BASE_PNG.name} ({CANVAS}x{CANVAS} RGBA)")

    if not args.skip_tauri:
        cli = tauri_cli()
        if cli is None:
            raise SystemExit("找不到 tauri CLI（ui/node_modules/.bin/tauri）")
        cmd = cli + ["icon", str(BASE_PNG), "-o", str(ICONS)]
        print("tauri: " + " ".join(cmd))
        subprocess.run(cmd, check=True, cwd=REPO)

    ensure_full_ico(app_icon)
    verify_icns()
    generate_status_icons()
    drop_desktop_unused()

    FAVICON.parent.mkdir(parents=True, exist_ok=True)
    app_icon.resize((256, 256), Image.LANCZOS).save(FAVICON)
    shutil.copyfile(SVG_SRC, UI_SVG)
    print(f"favicon: {FAVICON.relative_to(REPO)} (256x256)")
    print(f"ui svg: {UI_SVG.relative_to(REPO)}")
    print("done")
    return 0


if __name__ == "__main__":
    sys.exit(main())
