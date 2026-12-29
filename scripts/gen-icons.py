#!/usr/bin/env python3
"""生成 Codex Switch 方案 5（六瓣三色编织结 + 右上角状态点）全套图标资源。

源文件：
  - `src-tauri/icons/cx-switch.svg`：纯矢量源稿（1024×1024，真透明外底）

本脚本使用 4× 超采样（纯 Pillow，零额外数值依赖）绘制并输出：
  1. `src-tauri/icons/cx-switch-app.png`（1024×1024 RGBA）
  2. `src-tauri/icons/icon.png`（经 Tauri CLI 派生为 512×512 RGBA）
  3. 调用本地 tauri CLI 派生 `32x32.png` / `128x128.png` / `128x128@2x.png` /
     `icon.ico` / `icon.icns` / `Square*.png` / `StoreLogo.png`
  4. 校验并补齐 `icon.ico` 全部 7 档尺寸（16/24/32/48/64/128/256），校验 `icon.icns` 魔数
  5. 生成 5 张 64×64 托盘状态图标（去底满幅 + 右上角圆点与透明镂空保护环）
  6. 写入 `ui/public/favicon.png`（256×256）并同步 `ui/public/cx-switch.svg`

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

from PIL import Image, ImageChops, ImageDraw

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
SS = 4
TRAY_SIZE = 64
ICO_SIZES = [(16, 16), (24, 24), (32, 32), (48, 48), (64, 64), (128, 128), (256, 256)]
DESKTOP_UNUSED = ["android", "ios", "64x64.png"]

# Scheme 5 palette (Sky Blue / Amber / Coral Orange) — pure transparent background throughout
SKY_BLUE = (0x38, 0xBD, 0xF8, 255)   # #38BDF8
AMBER = (0xFB, 0xBF, 0x24, 255)      # #FBBF24
CORAL = (0xEB, 0x82, 0x46, 255)      # #EB8246
STRAND_COLORS = [SKY_BLUE, SKY_BLUE, AMBER, AMBER, CORAL, CORAL]

# Exact 6-petal interlocking rosette geometry (in stroke-width units)
HEX_APOTHEM = 1.58
ARC_RADIUS = 1.80
ARC_CENTER_X = 0.95
SWEEP_DEG = 252.0
APP_PAD_FRAC = 0.06
TRAY_PAD_FRAC = 0.065

# Tray status dots (top-right corner + transparent cutout halo)
STATUS_COLORS = {
    "status-green": (34, 197, 94, 255),
    "status-green-dim": (34, 197, 94, 120),
    "status-yellow": (234, 179, 8, 255),
    "status-red": (239, 68, 68, 255),
    "status-blue": (56, 189, 248, 255),
}


def rgb_hex(rgba: tuple[int, ...]) -> str:
    return f"#{rgba[0]:02X}{rgba[1]:02X}{rgba[2]:02X}"


def build_strand_pts(
    cx: float,
    cy: float,
    stroke_w: float,
    k: int,
    steps: int = 96,
) -> list[tuple[float, float]]:
    cy_l = -HEX_APOTHEM - ARC_RADIUS
    pts = [(-HEX_APOTHEM / math.sqrt(3.0), -HEX_APOTHEM), (ARC_CENTER_X, -HEX_APOTHEM)]
    for i in range(1, steps + 1):
        ang = math.radians(90.0 - SWEEP_DEG * i / steps)
        pts.append((ARC_CENTER_X + ARC_RADIUS * math.cos(ang), cy_l + ARC_RADIUS * math.sin(ang)))
    th = math.radians(k * 60.0)
    ct, st = math.cos(th), math.sin(th)
    return [
        (cx + (x * ct - y * st) * stroke_w, cy + (x * st + y * ct) * stroke_w)
        for x, y in pts
    ]


def rosette_stroke_width(canvas_size: float, pad_frac: float) -> float:
    cy_l = -HEX_APOTHEM - ARC_RADIUS
    max_r = math.hypot(ARC_CENTER_X, cy_l) + ARC_RADIUS + 0.56
    return (canvas_size * (0.5 - pad_frac)) / max_r


def polyline_mask(
    size: int,
    pts: list[tuple[float, float]],
    width: float,
    round_start: bool = True,
    round_end: bool = False,
) -> Image.Image:
    m = Image.new("L", (size, size), 0)
    d = ImageDraw.Draw(m)
    r = width / 2.0
    for i in range(len(pts) - 1):
        x0, y0 = pts[i]
        x1, y1 = pts[i + 1]
        dx, dy = x1 - x0, y1 - y0
        dist = math.hypot(dx, dy)
        if dist < 1e-6:
            continue
        nx, ny = -dy / dist * r, dx / dist * r
        d.polygon(
            [(x0 + nx, y0 + ny), (x1 + nx, y1 + ny), (x1 - nx, y1 - ny), (x0 - nx, y0 - ny)],
            fill=255,
        )
        if i > 0:
            d.ellipse((x0 - r, y0 - r, x0 + r, y0 + r), fill=255)
    if round_start and pts:
        x0, y0 = pts[0]
        d.ellipse((x0 - r, y0 - r, x0 + r, y0 + r), fill=255)
    if round_end and pts:
        x0, y0 = pts[-1]
        d.ellipse((x0 - r, y0 - r, x0 + r, y0 + r), fill=255)
    return m


def render_rosette(size: int, pad_frac: float) -> Image.Image:
    s = size * SS
    c = s / 2.0
    sw = rosette_stroke_width(s, pad_frac)
    all_pts = [build_strand_pts(c, c, sw, k) for k in range(6)]
    canvas = Image.new("RGBA", (s, s), (0, 0, 0, 0))
    for k in range(6):
        mask = polyline_mask(s, all_pts[k], sw, round_start=True, round_end=False)
        canvas.paste(Image.new("RGBA", (s, s), STRAND_COLORS[k]), (0, 0), mask)
    # Re-apply strand 0's inner entry cleanly over strand 5's tail for exact 6-fold cyclic order
    m0 = polyline_mask(s, all_pts[0][:24], sw, round_start=True, round_end=False)
    canvas.paste(Image.new("RGBA", (s, s), STRAND_COLORS[0]), (0, 0), m0)
    return canvas.resize((size, size), Image.LANCZOS)


def render_app_icon(size: int) -> Image.Image:
    # Full transparent-background emblem matching CCS style (no dark square plate or border).
    return render_rosette(size, APP_PAD_FRAC)


def render_svg() -> str:
    c = CANVAS / 2.0
    sw = rosette_stroke_width(CANVAS, APP_PAD_FRAC)
    cy_l = -HEX_APOTHEM - ARC_RADIUS
    x0 = c + (-HEX_APOTHEM / math.sqrt(3.0)) * sw
    y0 = c + (-HEX_APOTHEM) * sw
    x1 = c + ARC_CENTER_X * sw
    y1 = y0
    r_px = ARC_RADIUS * sw
    end_ang = math.radians(90.0 - SWEEP_DEG)
    x2 = c + (ARC_CENTER_X + ARC_RADIUS * math.cos(end_ang)) * sw
    y2 = c + (cy_l + ARC_RADIUS * math.sin(end_ang)) * sw
    d_full = f"M {x0:.2f} {y0:.2f} L {x1:.2f} {y1:.2f} A {r_px:.2f} {r_px:.2f} 0 1 0 {x2:.2f} {y2:.2f}"

    # Short head cap of strand 0 re-drawn over strand 5's tail to match exact 6-fold cyclic overlap
    head_ang = math.radians(90.0 - SWEEP_DEG * (23.0 / 96.0))
    xh = c + (ARC_CENTER_X + ARC_RADIUS * math.cos(head_ang)) * sw
    yh = c + (cy_l + ARC_RADIUS * math.sin(head_ang)) * sw
    d_head = f"M {x0:.2f} {y0:.2f} L {x1:.2f} {y1:.2f} A {r_px:.2f} {r_px:.2f} 0 0 0 {xh:.2f} {yh:.2f}"

    lines = [
        '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1024 1024" width="1024" height="1024" fill="none">',
        "  <!-- Pure transparent six-petal interlocking rosette (Sky Blue / Amber / Coral Orange) -->",
        f'  <g stroke-width="{sw:.2f}" stroke-linejoin="round" fill="none">',
    ]
    for k, color in enumerate(STRAND_COLORS):
        rot = k * 60
        tf = f' transform="rotate({rot} 512 512)"' if rot else ""
        lines.append(
            f'    <path d="{d_full}" stroke="{rgb_hex(color)}" stroke-linecap="butt"{tf} />'
        )
        # Round start cap only (matches round_start=True, round_end=False)
        lines.append(
            f'    <circle cx="{x0:.2f}" cy="{y0:.2f}" r="{sw / 2.0:.2f}" fill="{rgb_hex(color)}"{tf} />'
        )
    # Cyclic overlap cap for strand 0 over strand 5's tail
    lines.append(f'    <path d="{d_head}" stroke="{rgb_hex(STRAND_COLORS[0])}" stroke-linecap="butt" />')
    lines.append(f'    <circle cx="{x0:.2f}" cy="{y0:.2f}" r="{sw / 2.0:.2f}" fill="{rgb_hex(STRAND_COLORS[0])}" />')
    lines.append("  </g>")
    lines.append("</svg>")
    lines.append("")
    return "\n".join(lines)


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
    """Render 5 tray status PNGs (64×64, transparent full-bleed) with top-right dot & cutout halo."""
    s = TRAY_SIZE * SS
    # Render high-res base rosette directly for razor-sharp alpha cutout before downsampling
    base = render_rosette(s, TRAY_PAD_FRAC)
    cx = s * 0.870
    cy = s * 0.130
    r_dot = s * 0.118
    r_halo = s * 0.168

    # Transparent cutout mask: white everywhere, smooth black circle around top-right dot
    cut_mask = Image.new("L", (s, s), 255)
    cd = ImageDraw.Draw(cut_mask)
    cd.ellipse((cx - r_halo, cy - r_halo, cx + r_halo, cy + r_halo), fill=0)
    base_cut = base.copy()
    new_alpha = ImageChops.multiply(base_cut.split()[3], cut_mask)
    base_cut.putalpha(new_alpha)

    for name, color in STATUS_COLORS.items():
        dot_layer = Image.new("RGBA", (s, s), (0, 0, 0, 0))
        ImageDraw.Draw(dot_layer).ellipse((cx - r_dot, cy - r_dot, cx + r_dot, cy + r_dot), fill=color)
        composed = Image.alpha_composite(base_cut, dot_layer).resize((TRAY_SIZE, TRAY_SIZE), Image.LANCZOS)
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
    parser = argparse.ArgumentParser(description="生成 Codex Switch 方案 5 图标资源")
    parser.add_argument("--skip-tauri", action="store_true", help="跳过 tauri CLI")
    args = parser.parse_args()

    SVG_SRC.write_text(render_svg(), encoding="utf-8", newline="\n")
    print(f"svg: {SVG_SRC.relative_to(REPO)}")

    app_icon = render_app_icon(CANVAS)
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
