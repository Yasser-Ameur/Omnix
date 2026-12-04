"""Validates a generated pet sprite sheet against the grid `README.md`
defines (six rows, one per `PetState`, eight 64 px frames each) and writes
the per state strips the desktop client reads.

Pillow is the one dependency this needs (decoding a PNG's alpha channel with
only the standard library is not worth the code); everything else here is
plain Python, per this workspace's own bar for reaching past the standard
library.

    python assets/pet/slice.py <sheet.png> --out-dir assets/pet/strips

Exits non zero, and prints one line per empty cell, when the sheet is the
wrong size or a cell has nothing drawn in it, so a bad sheet from the
image model is caught here instead of shipped to the desktop.
"""

from __future__ import annotations

import argparse
import sys
from pathlib import Path

from PIL import Image

CELL_SIZE = 64
COLUMNS = 8
STATES = ["idle", "thinking", "tool", "waiting", "done", "error"]
ROWS = len(STATES)
SHEET_WIDTH = CELL_SIZE * COLUMNS
SHEET_HEIGHT = CELL_SIZE * ROWS


class SheetError(Exception):
    """Raised when a sheet cannot be sliced: wrong size or an empty cell."""


def cell_box(row: int, column: int) -> tuple[int, int, int, int]:
    """The `(left, top, right, bottom)` box `Image.crop` takes for one cell,
    per the row/column formula `README.md` gives: `x = column * 64`,
    `y = row * 64`."""
    left = column * CELL_SIZE
    top = row * CELL_SIZE
    return (left, top, left + CELL_SIZE, top + CELL_SIZE)


def is_empty_cell(cell: Image.Image) -> bool:
    """A cell with nothing drawn in it: fully transparent when the sheet
    carries alpha, or a single flat colour when it does not (a sheet with no
    alpha channel has no way to mark "nothing here" except a flat fill)."""
    if cell.mode in ("RGBA", "LA"):
        alpha = cell.getchannel("A")
        return alpha.getextrema() == (0, 0)
    colours = cell.convert("RGB").getcolors(maxcolors=CELL_SIZE * CELL_SIZE)
    return colours is not None and len(colours) == 1


def validate_grid(sheet: Image.Image) -> None:
    """Raises `SheetError` when the sheet is not exactly six rows by eight
    64 px columns; a sheet of any other size is not this contract's grid."""
    if sheet.size != (SHEET_WIDTH, SHEET_HEIGHT):
        raise SheetError(
            f"sheet is {sheet.size[0]}x{sheet.size[1]}, "
            f"expected {SHEET_WIDTH}x{SHEET_HEIGHT} "
            f"({ROWS} rows by {COLUMNS} columns of {CELL_SIZE}px)"
        )


def find_empty_cells(sheet: Image.Image) -> list[tuple[str, int]]:
    """Every `(state, column)` pair whose cell has nothing drawn in it, in
    grid order."""
    empty: list[tuple[str, int]] = []
    for row, state in enumerate(STATES):
        for column in range(COLUMNS):
            cell = sheet.crop(cell_box(row, column))
            if is_empty_cell(cell):
                empty.append((state, column))
    return empty


def write_strips(sheet: Image.Image, out_dir: Path) -> list[Path]:
    """One PNG per state, each the row's eight frames left to right
    (`state.png`, 512 by 64), the shape the desktop's frame timer reads a
    state's animation from without knowing the full sheet's layout."""
    out_dir.mkdir(parents=True, exist_ok=True)
    written = []
    for row, state in enumerate(STATES):
        top = row * CELL_SIZE
        strip = sheet.crop((0, top, SHEET_WIDTH, top + CELL_SIZE))
        path = out_dir / f"{state}.png"
        strip.save(path)
        written.append(path)
    return written


def slice_sheet(sheet_path: Path, out_dir: Path) -> list[Path]:
    """Validates `sheet_path` against the grid contract and writes its per
    state strips to `out_dir`. Raises `SheetError` on a bad sheet; writes
    nothing in that case."""
    with Image.open(sheet_path) as sheet:
        sheet.load()
        validate_grid(sheet)
        empty = find_empty_cells(sheet)
        if empty:
            lines = "\n".join(f"  {state} frame {column}" for state, column in empty)
            raise SheetError(f"{len(empty)} empty cell(s):\n{lines}")
        return write_strips(sheet, out_dir)


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("sheet", type=Path, help="the generated sprite sheet PNG")
    parser.add_argument(
        "--out-dir",
        type=Path,
        default=Path("assets/pet/strips"),
        help="directory to write the per state strips into",
    )
    args = parser.parse_args(argv)
    try:
        written = slice_sheet(args.sheet, args.out_dir)
    except SheetError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    for path in written:
        print(path)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
