# The pet sprite sheet contract

One PNG per skin as drawn, sliced by `slice.py` into one strip per state
under `strips/<skin>/<state>.png` (512 by 64, the eight frames side by
side), which is what the desktop overlay reads. A skin is the unit a
`pet.toml` names; the six states and eight frames below are the same grid
for every skin, so the terminal glyph table in `crates/omnix/src/mascot.rs`
and the webview both read one pipeline (`docs/omnix.md` 4.14).

## Grid

Six rows, one per state, in this fixed order, matching `PetState`:

| Row | State |
|---|---|
| 0 | Idle |
| 1 | Thinking |
| 2 | Tool |
| 3 | Waiting |
| 4 | Done |
| 5 | Error |

Eight frames per row, columns 0 to 7, each cell 64 by 64 pixels. A full
sheet is therefore 512 by 384 pixels (8 columns times 64, 6 rows times 64).

## Row and frame index formulas

Given a state and a frame index from `mascot::frame` (8 frames a second,
frozen at frame 0 under reduced motion):

```
row    = state as usize            // Idle = 0 .. Error = 5
column = frame_index % 8
x      = column * 64
y      = row * 64
```

A renderer draws the 64 by 64 rectangle at `(x, y)` from the sheet, or at
`(x, 0)` from that state's strip, which `slice.py` cut from row `y` of the
same sheet (`overlay.js` reads the strips, `pet/<skin>/<state>.png`). A state
with fewer than eight meaningfully distinct frames still fills all eight
columns (repeating a frame is fine); the grid position is never state
dependent.

## Palette

The sheet is drawn in greyscale and every pixel is the tint channel: at
render time (`overlay.js` `tint`) each pixel is painted in the skin's
palette hex (`Skin::palette`, defaulting to the DESIGN.md wait amber
`#E0A63A`) at full strength, and its darkness becomes its alpha, so a near
black stroke is solid palette colour and a light grey shading pixel fades
toward transparent. Linework therefore stays legible under every palette
because the ink is the palette, never a darkened copy of it. Error's row
keeps its own danger tone regardless of the skin's palette, per the state
language rule in `docs/omnix.md` 4.14: row 5 is painted in `--danger`, never
in the skin's palette.

## Accessory overlay

An accessory (`none`, `hat`, `scarf`, `glasses`) is a second sheet with the
identical 6 by 8 grid at the identical 64 by 64 cell size, drawn on top of
the base sheet's matching cell after the base is tinted. `none` has no
sheet: nothing is drawn. The overlay carries its own linework and is not
tinted by the skin's palette, so the same hat reads the same on every skin.

## Placeholder

`placeholder.svg` is a 512 by 384 SVG standing in for a real sheet before
any art exists: the same 6 by 8 grid, each of the 48 cells holding only
that state's terminal glyph (`mascot::glyph`, unicode set) in `currentColor`
plus a hairline cell border. It lets a client be built and tested against a
real file on disk.

## The Rail skin

`rail-base.png` is the first skin: a small creature built from the Omnix
mark (one line that splits into three, one of the three solid), drawn in
greyscale on a transparent background, 512 by 384 pixels in the grid
above. `rail-hat.png` and `rail-scarf.png` are its `hat` and `scarf`
overlays, the same size and grid, each an unfilled outline at the
creature's stroke weight. `strips/rail`, `strips/rail-hat` and
`strips/rail-scarf` hold the six 512 by 64 strips `slice.py` cut from each.

The three sheets were drawn by OpenAI's `gpt-image-2` image model from a
text prompt and then sliced and checked with `slice.py`, which exits non
zero and names each blank cell when a sheet has one:

```bash
python assets/pet/slice.py assets/pet/rail-base.png --out-dir assets/pet/strips/rail
```

They are covered by the repository's licence (`LICENSE`).
