"""Check that status colours differ in hue, not only in name.

Usage: python3 status_hues.py ../tokens.json   (exit 1 if a pair is too close)

Hue is measured in OKLCH, a colour space where equal steps look equally
different. Copper (scheduled) against crimson (critical) and copper against
ochre (warning) must differ by at least 30 degrees, so the three warm states
cannot be mistaken for one another even before their icons and words are read.
"""
import json, math, pathlib, sys

MIN_SEPARATION = 30.0
PAIRS = [("scheduled", "critical"), ("scheduled", "warning"), ("warning", "critical")]


def linear(c):
    c /= 255
    return c / 12.92 if c <= 0.04045 else ((c + 0.055) / 1.055) ** 2.4


def oklch(hex_colour):
    h = hex_colour.lstrip('#')
    r, g, b = (linear(int(h[i:i + 2], 16)) for i in (0, 2, 4))
    l = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b) ** (1 / 3)
    m = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b) ** (1 / 3)
    s = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b) ** (1 / 3)
    L = 0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s
    a = 1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s
    bb = 0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s
    return L, math.hypot(a, bb), math.degrees(math.atan2(bb, a)) % 360


def gap(h1, h2):
    d = abs(h1 - h2) % 360
    return min(d, 360 - d)


spec = json.loads(pathlib.Path(sys.argv[1]).read_text())
bad = 0
for direction, themes in spec.items():
    for theme, t in themes.items():
        c = t['colors']
        for role in ("good", "warning", "scheduled", "critical"):
            L, C, H = oklch(c[role])
            print(f"{direction} {theme:5} {role:10} {c[role]}  L {L:.3f}  C {C:.3f}  hue {H:5.1f}")
        for a, b in PAIRS:
            for suffix in ("", "-fill"):
                ca, cb = c[a + suffix], c[b + suffix]
                d = gap(oklch(ca)[2], oklch(cb)[2])
                ok = d >= MIN_SEPARATION
                bad += not ok
                print(f"{direction} {theme:5} {a + suffix:15} vs {b + suffix:15} {ca} / {cb}  hue gap {d:5.1f}  need {MIN_SEPARATION:.0f}  {'PASS' if ok else 'FAIL'}")
sys.exit(1 if bad else 0)
