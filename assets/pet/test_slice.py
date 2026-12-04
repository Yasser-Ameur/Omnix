"""Unit tests for `slice.py`, against a synthetic sheet built in a temp dir
so no real generated art is needed to prove the slicer works."""

from __future__ import annotations

import sys
import tempfile
import unittest
from pathlib import Path

from PIL import Image

# `python -m unittest assets/pet/test_slice.py` never adds this file's own
# directory to `sys.path` the way running it directly would, so `slice.py`
# next door is otherwise unimportable by that exact gate command.
sys.path.insert(0, str(Path(__file__).resolve().parent))

import slice as slicer  # noqa: E402


def make_sheet(fill_every_cell: bool = True) -> Image.Image:
    """A 512 by 384 RGBA sheet matching the grid contract: every cell drawn
    solid opaque red, or the first cell left fully transparent when
    `fill_every_cell` is `False`, to exercise the empty cell check."""
    sheet = Image.new("RGBA", (slicer.SHEET_WIDTH, slicer.SHEET_HEIGHT), (0, 0, 0, 0))
    for row in range(slicer.ROWS):
        for column in range(slicer.COLUMNS):
            if not fill_every_cell and row == 0 and column == 0:
                continue
            box = slicer.cell_box(row, column)
            cell = Image.new("RGBA", (slicer.CELL_SIZE, slicer.CELL_SIZE), (200, 40, 40, 255))
            sheet.paste(cell, box)
    return sheet


class SliceSheetTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.tmp_path = Path(self.tmp.name)

    def test_a_well_formed_sheet_writes_one_strip_per_state(self) -> None:
        sheet_path = self.tmp_path / "sheet.png"
        make_sheet().save(sheet_path)
        out_dir = self.tmp_path / "strips"

        written = slicer.slice_sheet(sheet_path, out_dir)

        self.assertEqual(len(written), len(slicer.STATES))
        for state, path in zip(slicer.STATES, written):
            self.assertEqual(path, out_dir / f"{state}.png")
            with Image.open(path) as strip:
                self.assertEqual(strip.size, (slicer.SHEET_WIDTH, slicer.CELL_SIZE))

    def test_a_sheet_of_the_wrong_size_is_rejected_before_any_cell_is_read(self) -> None:
        sheet_path = self.tmp_path / "sheet.png"
        Image.new("RGBA", (100, 100), (0, 0, 0, 0)).save(sheet_path)

        with self.assertRaises(slicer.SheetError):
            slicer.slice_sheet(sheet_path, self.tmp_path / "strips")
        self.assertFalse((self.tmp_path / "strips").exists())

    def test_an_empty_cell_is_reported_by_state_and_frame(self) -> None:
        sheet_path = self.tmp_path / "sheet.png"
        make_sheet(fill_every_cell=False).save(sheet_path)

        with self.assertRaises(slicer.SheetError) as ctx:
            slicer.slice_sheet(sheet_path, self.tmp_path / "strips")
        self.assertIn("idle", str(ctx.exception))
        self.assertIn("frame 0", str(ctx.exception))

    def test_nothing_is_written_when_a_cell_is_empty(self) -> None:
        sheet_path = self.tmp_path / "sheet.png"
        make_sheet(fill_every_cell=False).save(sheet_path)
        out_dir = self.tmp_path / "strips"

        with self.assertRaises(slicer.SheetError):
            slicer.slice_sheet(sheet_path, out_dir)
        self.assertFalse(out_dir.exists())

    def test_a_flat_cell_with_no_alpha_channel_counts_as_empty(self) -> None:
        sheet = Image.new("RGB", (slicer.SHEET_WIDTH, slicer.SHEET_HEIGHT), (10, 10, 10))
        for row in range(slicer.ROWS):
            for column in range(slicer.COLUMNS):
                if row == 2 and column == 3:
                    continue
                box = slicer.cell_box(row, column)
                cell = Image.new("RGB", (slicer.CELL_SIZE, slicer.CELL_SIZE), (200, 40, 40))
                sheet.paste(cell, box)
        sheet_path = self.tmp_path / "sheet.png"
        sheet.save(sheet_path)

        with self.assertRaises(slicer.SheetError) as ctx:
            slicer.slice_sheet(sheet_path, self.tmp_path / "strips")
        self.assertIn("tool", str(ctx.exception))
        self.assertIn("frame 3", str(ctx.exception))


if __name__ == "__main__":
    unittest.main()
