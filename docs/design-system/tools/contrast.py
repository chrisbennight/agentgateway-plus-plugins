"""Check WCAG 2.x contrast for each direction's text and UI colour pairs.
Usage: python3 contrast.py  (prints a table; exit 1 if any pair fails its target)"""
import json, sys, pathlib

def lum(h):
    h = h.lstrip('#'); r, g, b = (int(h[i:i+2], 16) / 255 for i in (0, 2, 4))
    f = lambda c: c / 12.92 if c <= 0.03928 else ((c + 0.055) / 1.055) ** 2.4
    return 0.2126 * f(r) + 0.7152 * f(g) + 0.0722 * f(b)

def ratio(a, b):
    la, lb = sorted((lum(a), lum(b)), reverse=True)
    return (la + 0.05) / (lb + 0.05)

spec = json.loads(pathlib.Path(sys.argv[1]).read_text())
bad = 0
for direction, themes in spec.items():
    for theme, t in themes.items():
        c = t['colors']
        for fg, bg, target in t['pairs']:
            r = ratio(c[fg], c[bg]); ok = r >= target; bad += not ok
            print(f"{direction:11} {theme:5} {fg:16} on {bg:10} {c[fg]} / {c[bg]}  {r:5.2f}  need {target}  {'PASS' if ok else 'FAIL'}")
sys.exit(1 if bad else 0)
