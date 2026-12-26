#!/usr/bin/env python3
"""生成 Codex Switch 的 Velopack 安装 splash。

基于方向 B（聚合分流枢纽）品牌色与图标：
  - 深黑曜石渐变底 + 柔和青蓝光晕 + cx-switch-app.png + 产品名 + slogan

用法：
    python packaging/velopack/make-splash.py                  # 生成 splash.png（默认）
    python packaging/velopack/make-splash.py --variant all    # 最终版 + 两版备选
"""

from __future__ import annotations

import argparse
import importlib.util
import sys
from pathlib import Path

from PIL import Image, ImageDraw

sys.dont_write_bytecode = True

REPO = Path(__file__).resolve().parent.parent.parent
OUT_DIR = Path(__file__).resolve().parent

CANVAS = (1760, 990)
MARK_HEIGHT = 320
MARK_CENTER_Y = 348
NAME_SIZE = 104
NAME_TRACKING = 4
NAME_Y = 636
SLOGAN_SIZE = 44
SLOGAN_Y = 744
SLOGAN = "本地 Codex 聚合代理与任务修复"

DARK_NAME_FILL = (248, 250, 252)
DARK_SLOGAN_FILL = (148, 163, 184)
LIGHT_NAME_FILL = (18, 20, 24)
LIGHT_SLOGAN_FILL = (71, 85, 105)


def load_brand():
    path = REPO / "packaging" / "brand-art.py"
    if not path.exists():
        raise SystemExit("缺少共享品牌模块：" + str(path))
    spec = importlib.util.spec_from_file_location("brand_art", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


brand = load_brand()


def render_icon(dark: bool) -> Image.Image:
    width, height = CANVAS
    if dark:
        bg = brand.vertical_gradient(CANVAS, (22, 26, 34), (11, 13, 17))
        glow = brand.radial_mask(CANVAS, (width // 2, 340), 760, gamma=2.4)
        glow_layer = Image.new("RGB", CANVAS, brand.CYAN)
        bg = Image.composite(Image.blend(bg, glow_layer, 0.14), bg, glow)
        name_fill = DARK_NAME_FILL
        slogan_fill = DARK_SLOGAN_FILL
    else:
        bg = brand.vertical_gradient(CANVAS, (248, 250, 252), (226, 232, 240))
        name_fill = LIGHT_NAME_FILL
        slogan_fill = LIGHT_SLOGAN_FILL

    canvas = bg.convert("RGBA")
    mark = brand.load_mark(MARK_HEIGHT)
    canvas.alpha_composite(mark, (width // 2 - mark.width // 2, MARK_CENTER_Y - mark.height // 2))
    draw = ImageDraw.Draw(canvas)
    name_font = brand.load_font(bold=True, size=NAME_SIZE)
    brand.draw_tracked_center(draw, (width // 2, NAME_Y), brand.PRODUCT_NAME, name_font, name_fill, NAME_TRACKING)
    slogan_font = brand.load_font(bold=False, size=SLOGAN_SIZE)
    draw.text((width // 2, SLOGAN_Y), SLOGAN, font=slogan_font, fill=slogan_fill, anchor="mm")
    return canvas.convert("RGB")


RENDERERS = {
    "icon": ("splash.png", lambda: render_icon(dark=True)),
    "dark": ("splash-dark.png", lambda: render_icon(dark=True)),
    "light": ("splash-light.png", lambda: render_icon(dark=False)),
}


def main() -> int:
    parser = argparse.ArgumentParser(description="生成 Codex Switch Velopack 安装 splash")
    parser.add_argument(
        "--variant",
        choices=("icon", "dark", "light", "all"),
        default="icon",
    )
    args = parser.parse_args()

    wanted = ("icon", "dark", "light") if args.variant == "all" else (args.variant,)
    for variant in wanted:
        filename, renderer = RENDERERS[variant]
        image = renderer()
        path = OUT_DIR / filename
        image.save(path, optimize=True)
        print(
            "render: "
            + path.name
            + " "
            + str(image.size[0])
            + "x"
            + str(image.size[1])
            + " "
            + image.mode
            + " "
            + str(round(path.stat().st_size / 1024))
            + " KB"
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
