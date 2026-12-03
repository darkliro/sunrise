#!/usr/bin/env python3
"""Offline proof of the render-HUD tools' comparison and X11 capture: no game, no display, no GPU.

The driver's comparison is `tools/test_frame_identity_parity.py`'s exact `compare`: byte-identical
captures must pass and a 24-step shift of every pixel must fail with a diff image.  The driver must
refuse unknown, duplicate and empty scene names and a sample of zero.  The X11 helper must decode the
`XImage` it is handed from that image's own bits per pixel, byte order and channel masks, and must
allocate its output path rather than sharing a fixed one.

Run by tools/parity.py (it globs tools/test_*_parity.py) and by tests/test_render_hud.py:

    python3 tools/test_render_hud_parity.py
"""
import struct
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from tools import render_hud_mega, render_vanilla_capture  # noqa: E402
from tools.test_frame_identity_parity import compare, write_png  # noqa: E402

LSB_FIRST = render_vanilla_capture.LSB_FIRST
MSB_FIRST = render_vanilla_capture.MSB_FIRST


def picture(width, height, shift=0):
    """Rows of RGB bytes: a gradient below 232 in every channel, so a shifted copy differs by exactly 24."""
    rows = []
    for y in range(height):
        row = bytearray()
        for x in range(width):
            row += bytes((((3 * x) % 227 + shift), ((5 * y) % 227 + shift), ((x + y) % 227 + shift)))
        rows.append(row)
    return rows


def comparison_problems(folder, size=(854, 480)):
    """The exact comparator passes identical PNGs, fails a 24-step shift of every pixel, and writes a diff."""
    folder = Path(folder)
    width, height = size
    same, copy, shifted = folder / 'same.png', folder / 'copy.png', folder / 'shifted.png'
    write_png(same, width, height, picture(width, height))
    write_png(copy, width, height, picture(width, height))
    write_png(shifted, width, height, picture(width, height, 24))
    problems = []
    if compare(same, copy, folder / 'diff-none.png') is not None:
        problems.append('byte-identical captures compared as different')
    if compare(same, shifted, folder / 'diff-shift.png') is None:
        problems.append('a 24-step shift of every pixel compared as identical')
    elif not (folder / 'diff-shift.png').is_file():
        problems.append('a differing comparison wrote no diff image')
    return problems


def scene_problems():
    """The scene set refuses unknown, duplicate and empty names, and a sample of zero or more than selected."""
    problems = []
    refused = {'unknown': ('nope', 1), 'duplicate': ('day_water,day_water', 2), 'empty': ('', 1),
               'sample zero': (None, 0), 'sample above the selection': ('day_water', 2)}
    for what, (raw, sample) in refused.items():
        try:
            render_hud_mega.resolve_scenes(raw, sample)
        except ValueError:
            continue
        problems.append(f'{what} scenes were accepted')
    sample = render_hud_mega.resolve_scenes(None, 6)
    if len(sample) != 6:
        problems.append(f'--sample 6 selected {len(sample)} scenes')
    if len(set(sample)) != len(sample):
        problems.append(f'--sample 6 selected a scene twice: {sample}')
    if any(name not in render_hud_mega.SCENES for name in sample):
        problems.append(f'--sample 6 selected an unknown scene: {sample}')
    return problems


def decode_problems():
    """The X11 decoder reads each tested depth, byte order and mask set from the image's own metadata."""
    decode = render_vanilla_capture.decode
    problems = []
    cases = (
        ('32-bit LSB BGRX', bytes((30, 20, 10, 0)), 4, 32, LSB_FIRST, 0xFF0000, 0x00FF00, 0x0000FF,
         bytes((10, 20, 30))),
        ('32-bit MSB XRGB', bytes((0, 10, 20, 30)), 4, 32, MSB_FIRST, 0xFF0000, 0x00FF00, 0x0000FF,
         bytes((10, 20, 30))),
        ('16-bit LSB 565', struct.pack('<H', 0xF81F), 2, 16, LSB_FIRST, 0xF800, 0x07E0, 0x001F,
         bytes((255, 0, 255))),
        ('16-bit MSB 555', struct.pack('>H', 0x7FFF), 2, 16, MSB_FIRST, 0x7C00, 0x03E0, 0x001F,
         bytes((255, 255, 255))),
    )
    for what, raw, stride, bits, order, red, green, blue, want in cases:
        got = decode(raw, 1, 1, stride, bits, order, red, green, blue)
        if got != want:
            problems.append(f'{what}: decoded {tuple(got)}, expected {tuple(want)}')
    refused_masks = (('no red mask', (0, 0x00FF00, 0x0000FF)),
                     ('a mask with holes', (0x0F0F00, 0x00FF00, 0x0000FF)))
    for what, masks in refused_masks:
        try:
            decode(bytes(4), 1, 1, 4, 32, LSB_FIRST, *masks)
        except render_vanilla_capture.CaptureError:
            continue
        problems.append(f'{what} was accepted')
    return problems


def output_problems():
    """The capture allocates a private output path when none is given and refuses a symbolic link."""
    problems = []
    with tempfile.TemporaryDirectory(prefix='hud-capture-') as folder:
        folder = Path(folder)
        allocated = render_vanilla_capture.output_path(None)
        if allocated.name != 'capture.png' or not allocated.parent.name.startswith('sunrise-vanilla-capture-'):
            problems.append(f'the allocated output is {allocated}')
        target = folder / 'target.png'
        target.write_bytes(b'')
        link = folder / 'link.png'
        link.symlink_to(target)
        try:
            render_vanilla_capture.output_path(link)
        except render_vanilla_capture.CaptureError:
            pass
        else:
            problems.append('a symbolic link output path was accepted')
    return problems


def problems(size=(854, 480)):
    """Everything this proof checks, as sentences; empty means it passed."""
    with tempfile.TemporaryDirectory(prefix='hud-parity-') as folder:
        found = comparison_problems(folder, size)
    return found + scene_problems() + decode_problems() + output_problems()


def main():
    found = problems()
    for problem in found:
        print(problem)
    print('render_hud: exact comparison, scene set and X11 decode checks passed' if not found
          else f'render_hud: {len(found)} problems')
    return 1 if found else 0


if __name__ == '__main__':
    sys.exit(main())
