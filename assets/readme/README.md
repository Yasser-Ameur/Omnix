# README media

Every file here is made by a script in the repository. Rerun the producer after a UI change; the numbers below were measured on the committed files.

| File | Producer | Pixels | Bytes | Notes |
|---|---|---|---|---|
| `hero-dark.png` | `python dev/shoot_readme_hero.py` | 1280 x 1100 | 98,619 | Dark theme, device scale 1 |
| `hero-light.png` | same | 1280 x 1100 | 95,500 | Light theme, device scale 1 |
| `hero-dark@2x.png` | same | 2560 x 2200 | 284,773 | Dark theme, device scale 2 |
| `hero-light@2x.png` | same | 2560 x 2200 | 286,538 | Light theme, device scale 2 |
| `demo.gif` | `python dev/shoot_readme_demo.py` | 1280 x 1100 | 255,373 | 6 frames, 20 s (five at 3 s, the last held 5 s); `demo-caption.md` says what each shows |
| `rail-animated.svg` | `python assets/readme/make_rail_animated.py` | 128 x 128 (viewBox 32) | 1,629 | CSS animation inside the SVG, plays once in 2.4 s and holds |
| `rail-animated-preview.png` | same | 1280 x 720 | 21,016 | Four moments of the SVG above, dark row and light row |
| `social-preview.png` | `python assets/readme/make_social_preview.py` | 1280 x 640 | 93,537 | For the repository's Social preview setting; the whole of `hero-light@2x.png`, scaled to 592 px tall |

## Running the producers

The two `dev/` scripts run from `apps/omnix-desktop` and need Playwright with Chromium and a built `omnix` binary, named by `OMNIX_BIN`, else the `omnix` on `PATH`, else the repository's `target/debug/omnix` from `cargo build -p omnix-app`. Both go through `dev/readme_seed.py`, which writes the demo project `atlas` into a scratch folder (`OMNIX_MEDIA_SCRATCH`, else the system temp folder), points every home variable there, and starts `omnix serve` over a scripted model on loopback. No real home, key or session is read. The server, tools, files, diffs and test run are real; only the model's replies are scripted.

The two `assets/readme/` scripts run from the repository root and need Playwright with Chromium. Run `make_social_preview.py` after the hero, since it reads the light 2x hero.

A rerun is not byte identical: the tool card durations and the GIF's timings come from the live run. Pixel size and layout stay the same.
