# Artwork

The project's symbol is a plug with a keyhole, between two arcs: an add-on that checks who is
calling. It was chosen by the maintainer from generated options and then drawn by hand as SVG, so
it stays sharp at every size.

## Files

| File | Use | Alternative text |
|---|---|---|
| [`symbol.svg`](symbol.svg) | The symbol, for light backgrounds | agentgateway-plus-plugins symbol: a plug with a keyhole, between two arcs |
| [`symbol-dark.svg`](symbol-dark.svg) | The symbol, for dark backgrounds | The same |
| `symbol-16.png`, `symbol-32.png`, `symbol-180.png`, `symbol-512.png` | The light symbol as PNG, for favicons and app icons | The same |
| [`header.svg`](header.svg), [`header.png`](header.png) | The README header, for GitHub's light theme | agentgateway-plus-plugins: sign-in, access policies, and spending budgets for agentgateway |
| [`header-dark.svg`](header-dark.svg), [`header-dark.png`](header-dark.png) | The README header, for GitHub's dark theme | The same |
| [`social-preview.svg`](social-preview.svg), [`social-preview.png`](social-preview.png) | The 1280 × 640 image shown when the repository is linked | The same |

The SVG files are the sources. The README uses the PNG headers, because an SVG's text is drawn
with whatever fonts the viewer has.

## Colors

| Use | Light backgrounds | Dark backgrounds |
|---|---|---|
| Plug | `#2B5089` (slate blue) | `#8DB3F0` (light blue) |
| Arcs | `#7CC243` (green) | `#9BE05F` (light green) |
| Name | `#1F2328` | `#F0F6FC` |
| Tagline | `#59636E` | `#9198A1` |

## Using the symbol

- Use the light version on light backgrounds and the dark version on dark ones. Do not recolor,
  stretch, rotate, or add effects such as shadows or gradients.
- Leave clear space around it of at least a quarter of its width.
- At 16 pixels, use the symbol on its own, without the name.
- The symbol must not be used to suggest that agentgateway, KServe, Cedar, or any other project
  endorses this one. It was drawn to look unlike their logos.

## Rendering the PNG files

The PNG files are rendered from the SVG sources with headless Chromium from the image pinned in
[`deploy/browser-test.image`](../../deploy/browser-test.image), so the fonts are the same on every
machine. From the repository root, note the image, then go to a folder Docker can mount that holds
the SVG files and an HTML page placing the SVG at the size you want, with no page margin. For the
header, at twice its size so it stays sharp on high-density screens:

```sh
browser_image="$(cat deploy/browser-test.image)"
cd docs/artwork
printf '%s' '<html><body style="margin:0"><img src="header.svg" width="1920" height="320"></body></html>' > header.html
docker run --rm --network none -v "$PWD:/work" --entrypoint chromium "$browser_image" \
  --headless --no-sandbox --disable-gpu --hide-scrollbars --default-background-color=00000000 \
  --window-size=1920,320 --screenshot=/work/header.png file:///work/header.html &&
  rm header.html
```

If Docker fails, the command stops before removing the page, so the failure is not hidden.

The social preview is set by hand under the repository's Settings, General, Social preview; GitHub
has no API for it.
