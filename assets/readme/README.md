# README media

Every file here is made by a script in the repository. Rerun the producer after a UI change; the numbers below were measured on the committed files.

| File | Producer | Pixels | Bytes | Notes |
|---|---|---|---|---|
| `hero-dark.png` | `python dev/shoot_readme_hero.py` | 1280 x 1100 | 98,619 | Dark theme, device scale 1 |
| `hero-light.png` | same | 1280 x 1100 | 95,500 | Light theme, device scale 1 |
| `hero-dark@2x.png` | same | 2560 x 2200 | 284,773 | Dark theme, device scale 2 |
| `hero-light@2x.png` | same | 2560 x 2200 | 286,538 | Light theme, device scale 2 |
| `demo.gif` | `python dev/shoot_readme_demo.py` | 1280 x 1100 | 255,373 | 6 frames, 20 s (five at 3 s, the last held 5 s); `demo-caption.md` says what each shows |
| `hero-dark.webp`, `hero-light.webp` and their `@2x` | `python assets/readme/make_art.py` | 1280 x 704 and 2560 x 1408 | 45,678 to 124,420 | The hero picture: the 2x captures above in a window, with `run.txt` in a terminal; laid out by `art.json` |
| `social-preview.png` | same | 1280 x 640 | 220,094 | For the repository's Social preview setting |
| `mark.svg` | drawn by hand from `assets/rail.svg` | 512 x 512 | | The rail on a tile, for the top of the README |

## Running the producers

The two `dev/` scripts run from `apps/omnix-desktop` and need Playwright with Chromium and a built `omnix` binary, named by `OMNIX_BIN`, else the `omnix` on `PATH`, else the repository's `target/debug/omnix` from `cargo build -p omnix-app`. Both go through `dev/readme_seed.py`, which writes the demo project `atlas` into a scratch folder (`OMNIX_MEDIA_SCRATCH`, else the system temp folder), points every home variable there, and starts `omnix serve` over a scripted model on loopback. No real home, key or session is read. The server, tools, files, diffs and test run are real; only the model's replies are scripted.

`make_art.py` needs Playwright with Chromium and Pillow. Run it after the hero captures. `run.txt` is output recorded from a run against `scripts/standin_model.py`, with one line cut.

A rerun is not byte identical: the tool card durations and the GIF's timings come from the live run. Pixel size and layout stay the same.
