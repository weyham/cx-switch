#!/usr/bin/env python3
"""生成 Codex Switch 方案 6B（正立扁弧六瓣编织结 · 全套纯透明底 + 右上角状态点）图标资源。

源文件：
  - `src-tauri/icons/cx-switch.svg`：纯矢量源稿（1024×1024，真透明底）

本脚本使用 4× 超采样（纯 Pillow，零额外数值依赖）绘制并输出：
  1. `src-tauri/icons/cx-switch-app.png`（1024×1024 RGBA，满幅 96% 对齐 ChatGPT 24px 视觉尺寸）
  2. `src-tauri/icons/icon.png`（1024×1024 RGBA）
  3. 调用本地 tauri CLI 派生 `32x32.png` / `128x128.png` / `128x128@2x.png` /
     `icon.ico` / `icon.icns` / `Square*.png` / `StoreLogo.png`
  4. 校验并补齐 `icon.ico` 全部 7 档尺寸（16/24/32/48/64/128/256），校验 `icon.icns` 魔数
  5. 生成 5 张 64×64 托盘状态图标（纯透明满幅 + 右上角状态圆点与透明镂空保护环）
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

# Scheme 6B upright architectural flat-arc 6-petal rosette geometry (in stroke-width units)
HEX_APOTHEM = 1.65
GAP_LANE = 1.18
APP_FILL_FRAC = 0.96
TRAY_FILL_FRAC = 0.95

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


def align_peak_to_top(x_c: float, cy_l: float) -> float:
    """Return rotation offset (deg) placing lobe k=0 center dead upright at -90° (12 o'clock)."""
    ang = math.degrees(math.atan2(cy_l, x_c))
    return -90.0 - ang


def rosette_6b_params() -> tuple[float, float, float, float, float, float, float]:
    """Return (a, d, r_lobe, x_in_L, x_cap, x_out_end, rot_deg) in stroke-width units."""
    a = HEX_APOTHEM
    d = 1.0 + GAP_LANE
    r_lobe = d * 0.5
    y_out = a + d
    s60 = math.sqrt(3.0) / 2.0
    c60 = 0.5
    x_in_l = -a / math.sqrt(3.0)
    x_cap = (y_out - c60 * a) / s60 - 0.16
    x_out_end = (c60 * y_out - a) / s60 - 0.04
    rot_deg = align_peak_to_top(x_cap + 0.15 * r_lobe, -a - r_lobe)
    return a, d, r_lobe, x_in_l, x_cap, x_out_end, rot_deg


def build_raw_strands(steps: int = 80) -> tuple[list[list[tuple[float, float]]], float, float, float, float]:
    a, d, r_lobe, x_in_l, x_cap, x_out_end, rot_deg = rosette_6b_params()
    y_out = a + d
    raw: list[list[tuple[float, float]]] = []
    for k in range(6):
        pts: list[tuple[float, float]] = [(x_in_l, -a), (x_cap, -a)]
        for i in range(1, steps + 1):
            ang = math.radians(90.0 - 180.0 * i / steps)
            pts.append((x_cap + r_lobe * math.cos(ang), -a - r_lobe + r_lobe * math.sin(ang)))
        pts.append((x_out_end, -y_out))
        th = math.radians(k * 60.0 + rot_deg)
        ct, st = math.cos(th), math.sin(th)
        raw.append([(x * ct - y * st, x * st + y * ct) for x, y in pts])
    xs = [p[0] for strand in raw for p in strand]
    ys = [p[1] for strand in raw for p in strand]
    cx_r = 0.5 * (min(xs) + max(xs))
    cy_r = 0.5 * (min(ys) + max(ys))
    half_b = max(max(xs) - min(xs), max(ys) - min(ys)) * 0.5 + 0.55
    return raw, cx_r, cy_r, half_b, rot_deg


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


def autofit_canvas(canvas: Image.Image, target_fill: float, out_size: int) -> Image.Image:
    """Crop to exact alpha bounding box and scale to fill `target_fill` centered on square canvas."""
    s = canvas.size[0]
    alpha_bin = canvas.split()[3].point(lambda p: 255 if p > 20 else 0)
    bbox = alpha_bin.getbbox()
    if bbox is None:
        return canvas.resize((out_size, out_size), Image.LANCZOS)
    cropped = canvas.crop(bbox)
    cw, ch = cropped.size
    scale = (s * target_fill) / max(cw, ch)
    nw, nh = round(cw * scale), round(ch * scale)
    cropped = cropped.resize((nw, nh), Image.LANCZOS)
    fitted = Image.new("RGBA", (s, s), (0, 0, 0, 0))
    fitted.paste(cropped, ((s - nw) // 2, (s - nh) // 2), cropped)
    return fitted.resize((out_size, out_size), Image.LANCZOS)


def render_rosette_6b(size: int, fill_frac: float) -> Image.Image:
    s = size * SS
    raw, cx_r, cy_r, half_b, _ = build_raw_strands()
    sw = (s * 0.45) / half_b
    cx_c = cy_c = s * 0.5
    canvas = Image.new("RGBA", (s, s), (0, 0, 0, 0))
    for k in range(6):
        wpts = [(cx_c + (x - cx_r) * sw, cy_c + (y - cy_r) * sw) for x, y in raw[k]]
        mask = polyline_mask(s, wpts, sw, round_start=True, round_end=False)
        canvas.paste(Image.new("RGBA", (s, s), STRAND_COLORS[k]), (0, 0), mask)
    # Re-apply strand 0's inner entry cleanly over strand 5's tail for exact 6-fold cyclic order
    wpts0 = [(cx_c + (x - cx_r) * sw, cy_c + (y - cy_r) * sw) for x, y in raw[0][:2]]
    m0 = polyline_mask(s, wpts0, sw, round_start=True, round_end=False)
    canvas.paste(Image.new("RGBA", (s, s), STRAND_COLORS[0]), (0, 0), m0)
    return autofit_canvas(canvas, fill_frac, size)


def render_app_icon(size: int) -> Image.Image:
    # Full transparent-background upright 6B emblem matching ChatGPT 24px optical scale.
    return render_rosette_6b(size, APP_FILL_FRAC)


def render_svg() -> str:
    a, d, r_lobe, x_in_l, x_cap, x_out_end, rot_deg = rosette_6b_params()
    y_out = a + d
    # Compute tight true bounding box across all 6 rotated strands (including ±0.5 stroke width)
    raw, _, _, _, _ = build_raw_strands(steps=120)
    xs = [p[0] for strand in raw for p in strand]
    ys = [p[1] for strand in raw for p in strand]
    min_x, max_x = min(xs) - 0.5, max(xs) + 0.5
    min_y, max_y = min(ys) - 0.5, max(ys) + 0.5
    cx_r = 0.5 * (min_x + max_x)
    cy_r = 0.5 * (min_y + max_y)
    span = max(max_x - min_x, max_y - min_y)
    scale = (CANVAS * APP_FILL_FRAC) / span

    # Single strand path in unit stroke-width coordinates (stroke-width="1")
    d_full = (
        f"M {x_in_l:.4f} {-a:.4f} "
        f"L {x_cap:.4f} {-a:.4f} "
        f"A {r_lobe:.4f} {r_lobe:.4f} 0 1 0 {x_cap:.4f} {-y_out:.4f} "
        f"L {x_out_end:.4f} {-y_out:.4f}"
    )
    d_head = f"M {x_in_l:.4f} {-a:.4f} L {x_cap:.4f} {-a:.4f}"

    lines = [
        '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1024 1024" width="1024" height="1024" fill="none">',
        "  <!-- Scheme 6B: Upright flat-arc 6-petal interlocking rosette (Sky Blue / Amber / Coral Orange, pure transparent) -->",
        f'  <g transform="translate(512 512) scale({scale:.4f}) translate({-cx_r:.4f} {-cy_r:.4f})" stroke-width="1" stroke-linejoin="round" fill="none">',
    ]
    for k, color in enumerate(STRAND_COLORS):
        ang = k * 60.0 + rot_deg
        lines.append(
            f'    <path d="{d_full}" stroke="{rgb_hex(color)}" stroke-linecap="butt" transform="rotate({ang:.4f})" />'
        )
        lines.append(
            f'    <circle cx="{x_in_l:.4f}" cy="{-a:.4f}" r="0.5" fill="{rgb_hex(color)}" transform="rotate({ang:.4f})" />'
        )
    # Cyclic overlap cap for strand 0 over strand 5's tail
    lines.append(
        f'    <path d="{d_head}" stroke="{rgb_hex(STRAND_COLORS[0])}" stroke-linecap="butt" transform="rotate({rot_deg:.4f})" />'
    )
    lines.append(
        f'    <circle cx="{x_in_l:.4f}" cy="{-a:.4f}" r="0.5" fill="{rgb_hex(STRAND_COLORS[0])}" transform="rotate({rot_deg:.4f})" />'
    )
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
    base = render_rosette_6b(s, TRAY_FILL_FRAC)
    cx = s * 0.875
    cy = s * 0.125
    r_dot = s * 0.112
    r_halo = s * 0.158

    cut_mask = Image.new("L", (s, s), 255)
    ImageDraw.Draw(cut_mask).ellipse((cx - r_halo, cy - r_halo, cx + r_halo, cy + r_halo), fill=0)
    base_cut = base.copy()
    base_cut.putalpha(ImageChops.multiply(base_cut.split()[3], cut_mask))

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
    parser = argparse.ArgumentParser(description="生成 Codex Switch 方案 6B 图标资源")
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
