#!/usr/bin/env python3
"""Offline checks for the render-HUD driver and X11 capture: no game, no display, no GPU."""
import os
import shutil
import struct
import sys
import tempfile
import zlib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))
from tools import png_exact, render_hud_mega, render_vanilla_capture  # noqa: E402
from tools.test_frame_identity_parity import write_png  # noqa: E402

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


def png_parts(data):
    """The `(kind, body)` chunks of a PNG, in order."""
    parts, at = [], 8
    while at < len(data):
        length, kind = struct.unpack('>I4s', data[at:at + 8])
        parts.append((kind, data[at + 8:at + 8 + length]))
        at += 12 + length
    return parts


def assemble(parts, bad_crc=None):
    """PNG bytes from `(kind, body)` chunks, with the CRC of chunk `bad_crc` deliberately wrong."""
    out = bytearray(b'\x89PNG\r\n\x1a\n')
    for index, (kind, body) in enumerate(parts):
        crc = zlib.crc32(kind + body) & 0xFFFFFFFF
        if index == bad_crc:
            crc ^= 0xFFFFFFFF
        out += struct.pack('>I', len(body)) + kind + body + struct.pack('>I', crc)
    return bytes(out)


def comparison_problems(folder, size=(854, 480)):
    """compare_exact passes identical PNGs, fails a 24-step shift of every pixel, and writes a diff."""
    folder = Path(folder)
    width, height = size
    same, copy, shifted = folder / 'same.png', folder / 'copy.png', folder / 'shifted.png'
    write_png(same, width, height, picture(width, height))
    write_png(copy, width, height, picture(width, height))
    write_png(shifted, width, height, picture(width, height, 24))
    problems = []
    if not render_hud_mega.compare_exact(same, copy, folder / 'diff-none.png', size)['ok']:
        problems.append('byte-identical captures compared as different')
    result = render_hud_mega.compare_exact(same, shifted, folder / 'diff-shift.png', size)
    if result['ok']:
        problems.append('a 24-step shift of every pixel compared as identical')
    elif not (folder / 'diff-shift.png').is_file():
        problems.append('a differing comparison wrote no diff image')
    return problems


def frame_problems(folder):
    """A complete frame passes, while empty, truncated and corrupt containers of complete scanlines are refused."""
    folder = Path(folder)
    width, height = render_hud_mega.SIZE
    problems = []
    good = folder / 'good.png'
    write_png(good, width, height, picture(width, height))
    if render_hud_mega.frame_problem(good) is not None:
        problems.append(f'a complete frame was refused: {render_hud_mega.frame_problem(good)}')
    if png_exact.decode(good)[:3] != (width, height, 3):
        problems.append('a complete frame did not decode as three bytes per pixel')

    def raw_png(path, idat):
        def chunk(kind, body):
            return struct.pack('>I', len(body)) + kind + body + struct.pack('>I', zlib.crc32(kind + body) & 0xFFFFFFFF)
        path.write_bytes(b'\x89PNG\r\n\x1a\n'
                         + chunk(b'IHDR', struct.pack('>IIBBBBB', width, height, 8, 2, 0, 0, 0))
                         + (b'' if idat is None else chunk(b'IDAT', idat)) + chunk(b'IEND', b''))

    empty_a, empty_b = folder / 'empty-a.png', folder / 'empty-b.png'
    raw_png(empty_a, zlib.compress(b''))
    raw_png(empty_b, zlib.compress(b''))
    short = folder / 'short.png'
    raw_png(short, zlib.compress(b'\0' * (width * 3 + 1) * (height - 1)))
    missing = folder / 'missing-idat.png'
    raw_png(missing, None)
    for path in (empty_a, short, missing):
        if render_hud_mega.frame_problem(path) is None:
            problems.append(f'{path.name} passed frame validation')
    result = render_hud_mega.compare_exact(empty_a, empty_b, folder / 'diff-empty.png')
    if result['ok']:
        problems.append('two empty frames compared as identical')
    return problems + strict_container_problems(folder, good)


def strict_container_problems(folder, good):
    """A PNG whose scanlines are complete but whose container is broken is refused by decode, validation and compare."""
    folder = Path(folder)
    parts = png_parts(good.read_bytes())
    width, height = render_hud_mega.SIZE
    problems = []

    def refuses(what, data):
        path = folder / f'container-{what}.png'
        path.write_bytes(data)
        try:
            png_exact.decode(path)
        except (ValueError, OSError, struct.error, zlib.error):
            pass
        else:
            problems.append(f'{what} passed the strict decoder')
        if render_hud_mega.frame_problem(path) is None:
            problems.append(f'{what} passed frame validation')
        if render_hud_mega.compare_exact(path, good, folder / f'diff-{what}.png')['ok']:
            problems.append(f'{what} compared equal to a valid frame')

    header = list(parts[0])
    fields = list(struct.unpack('>IIBBBBB', header[1]))
    for name, index, value in (('compression', 4, 1), ('filter', 5, 1), ('interlace', 6, 1)):
        broken = list(fields)
        broken[index] = value
        refuses(f'ihdr-{name}', assemble([(b'IHDR', struct.pack('>IIBBBBB', *broken))] + parts[1:]))
    refuses('bad-idat-crc', assemble(parts, bad_crc=next(i for i, (kind, _) in enumerate(parts) if kind == b'IDAT')))
    refuses('missing-iend', assemble([part for part in parts if part[0] != b'IEND']))
    refuses('bytes-after-iend', assemble(parts) + b'junk')
    trailing = list(parts)
    trailing[-2] = (b'IDAT', trailing[-2][1] + b'junk')
    refuses('bytes-after-zlib', assemble(trailing))
    short_stream = list(parts)
    short_stream[-2] = (b'IDAT', zlib.compress(b'\0' * (width * 3 + 1) * (height - 1)))
    refuses('short-stream', assemble(short_stream))
    return problems


def isolation_problems():
    """Both entry points refuse the desktop, the reserved display and any display an owned Xvfb does not back."""
    problems = []
    for name in (':0', ':99', 'localhost:1', '77', ':0.0'):
        try:
            render_vanilla_capture.display_number(name)
        except render_vanilla_capture.CaptureError:
            continue
        problems.append(f'display {name!r} was accepted')
    if render_vanilla_capture.display_number(':78') != 78:
        problems.append('display :78 did not parse to 78')
    for name in (':0', ':99'):
        try:
            render_vanilla_capture.PrivateDisplay(name)
        except render_vanilla_capture.CaptureError:
            pass
        else:
            problems.append(f'the driver accepted --display {name}')
    try:
        render_vanilla_capture.verify_owned_display(':0', os.getpid(), Path('/nonexistent/Xauthority'))
    except render_vanilla_capture.CaptureError:
        pass
    else:
        problems.append('the helper verified display :0')
    number = render_vanilla_capture.free_display_number()
    if number is None:
        problems.append('no free display number to prove ownership against')
    else:
        try:
            render_vanilla_capture.verify_owned_display(f':{number}', 1, Path('/nonexistent/Xauthority'))
        except render_vanilla_capture.CaptureError:
            pass
        else:
            problems.append(f'the helper verified unowned display :{number}')
    return problems


def scene_problems():
    """The scene set refuses unknown, duplicate and empty names, and defaults to every scene."""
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
    default = render_hud_mega.resolve_scenes(None, None)
    if default != list(render_hud_mega.SCENES):
        problems.append(f'the default sample is not every scene: {default}')
    for scene in ('night_lights', 'menu'):
        if scene not in default:
            problems.append(f'the default sample skips {scene}')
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
            problems.append(f'{what}: decoded {tuple(got)}, expected tuple({tuple(want)})')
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
        try:
            if allocated.name != 'capture.png' or not allocated.parent.name.startswith('sunrise-vanilla-capture-'):
                problems.append(f'the allocated output is {allocated}')
        finally:
            shutil.rmtree(allocated.parent, ignore_errors=True)
        if allocated.parent.exists():
            problems.append(f'the allocated output folder {allocated.parent} was left behind')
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
        found = comparison_problems(folder, size) + frame_problems(folder)
    return found + scene_problems() + decode_problems() + output_problems() + isolation_problems()


def main():
    found = problems()
    for problem in found:
        print(problem)
    print('render_hud: comparison, container, scene, display, decode and output checks passed' if not found
          else f'render_hud: {len(found)} problems')
    return 1 if found else 0


if __name__ == '__main__':
    sys.exit(main())
