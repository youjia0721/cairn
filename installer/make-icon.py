"""Draw the Cairn mark and write a multi-size .ico.

A cairn is a stack of stones left as a trail marker: the name is the product,
so the mark is the stack and nothing else. Each stone is drawn on its own
layer and tilted a couple of degrees, because a perfectly aligned stack reads
as a hamburger menu, not as stones. Drawn at 4x and downsampled so the edges
stay clean at 16 px, where a shortcut icon actually lives.
"""

from PIL import Image, ImageChops, ImageDraw, ImageFilter

S = 1024  # supersampled canvas
ICON_SIZES = [16, 24, 32, 48, 64, 128, 256]

# (width, height, centre y, tilt, fill, shade) from the base up. The widths
# shrink faster than the heights so the silhouette tapers like real stones,
# and the gaps between centres stay larger than the half-heights so every
# stone keeps its own outline instead of fusing into one blob.
STONES = [
    (0.62, 0.175, 0.785, -2.0, (212, 203, 186), (150, 141, 123)),
    (0.50, 0.155, 0.605, 3.0, (220, 211, 194), (158, 149, 131)),
    (0.39, 0.135, 0.450, -3.5, (214, 205, 188), (153, 144, 126)),
    (0.28, 0.110, 0.318, 2.0, (230, 222, 205), (168, 159, 141)),
]

CAP = (0.125, 0.085, 0.215, 0.0, (226, 138, 74), (176, 94, 42))


def stone_layer(w_px, h_px, fill, shade):
    """One stone: a rounded slab whose lower face falls into shadow.

    The shade is a vertical ramp clipped to the slab, not a second rectangle:
    a hard bar under each stone is what made the first draft look like a
    hamburger. The ramp starts at zero around mid-height so the lit top edge
    survives at 16 px.
    """
    pad = 2
    w, h = w_px + pad * 2, h_px + pad * 2
    base = Image.new("RGBA", (w, h), (0, 0, 0, 0))
    ImageDraw.Draw(base).rounded_rectangle(
        (pad, pad, w - pad, h - pad), radius=h * 0.46, fill=fill + (255,)
    )

    ramp = Image.new("L", (w, h), 0)
    ramp_draw = ImageDraw.Draw(ramp)
    for y in range(h):
        t = max(0.0, (y / h - 0.45) / 0.55)
        ramp_draw.line((0, y, w, y), fill=int(150 * t * t))

    shade_layer = Image.new("RGBA", (w, h), shade + (255,))
    shade_layer.putalpha(ImageChops.multiply(base.getchannel("A"), ramp))
    return Image.alpha_composite(base, shade_layer)


def place(img, spec, width, height, cx=0.5):
    w_frac, h_frac, cy, tilt, fill, shade = spec
    w_px, h_px = int(S * w_frac), int(S * h_frac)
    layer = stone_layer(w_px, h_px, fill, shade)
    layer = layer.rotate(tilt, resample=Image.BICUBIC, expand=True)
    x = int(S * cx - layer.width / 2)
    y = int(S * cy - layer.height / 2)
    img.alpha_composite(layer, (x, y))


def build():
    img = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)

    # Backdrop: a soft dark slate square, rounded like an app tile.
    d.rounded_rectangle((0, 0, S, S), radius=int(S * 0.22), fill=(18, 22, 28, 255))
    d.rounded_rectangle(
        (int(S * 0.02), int(S * 0.02), int(S * 0.98), int(S * 0.98)),
        radius=int(S * 0.20),
        outline=(48, 58, 72, 255),
        width=int(S * 0.012),
    )

    # Ground shadow, so the stack sits on the tile instead of floating.
    shadow = Image.new("RGBA", (S, S), (0, 0, 0, 0))
    ImageDraw.Draw(shadow).ellipse(
        (S * 0.19, S * 0.80, S * 0.81, S * 0.89), fill=(0, 0, 0, 80)
    )
    img = Image.alpha_composite(img, shadow.filter(ImageFilter.GaussianBlur(S * 0.022)))

    for i, spec in enumerate(STONES):
        # Alternate the offset a little; a stack that is too tidy looks printed.
        place(img, spec, i, i, cx=0.5 + (0.012 if i % 2 else -0.010))
    place(img, CAP, 0, 0, cx=0.505)

    return img


def main():
    big = build()
    frames = [big.resize((n, n), Image.LANCZOS) for n in ICON_SIZES]
    frames[-1].save("installer/cairn.ico", format="ICO", sizes=[(n, n) for n in ICON_SIZES])
    frames[-1].save("installer/cairn-256.png")
    print("wrote installer/cairn.ico", [f.size for f in frames])


if __name__ == "__main__":
    main()
