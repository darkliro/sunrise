#!/usr/bin/env python3
"""Capture a window on a verified private Xvfb display as a PNG for one exact comparator."""
import argparse
import ctypes
import ctypes.util
import os
import re
import select
import shutil
import struct
import subprocess
import sys
import tempfile
import time
import zlib
from pathlib import Path

ZPIXMAP = 2
LSB_FIRST, MSB_FIRST = 0, 1
IS_VIEWABLE = 2
# 🤖 Agent: Xlib's own names for the errors the handler records.
X_ERRORS = {1: 'BadRequest', 2: 'BadValue', 3: 'BadWindow', 4: 'BadPixmap', 5: 'BadAtom', 6: 'BadCursor',
            7: 'BadFont', 8: 'BadMatch', 9: 'BadDrawable', 10: 'BadAccess', 11: 'BadAlloc', 12: 'BadColor',
            13: 'BadGC', 14: 'BadIDChoice', 15: 'BadName', 16: 'BadLength', 17: 'BadImplementation'}


class CaptureError(RuntimeError):
    """A display, window, image or output path this capture cannot use."""


class XWindowAttributes(ctypes.Structure):
    _fields_ = [
        ("x", ctypes.c_int), ("y", ctypes.c_int),
        ("width", ctypes.c_int), ("height", ctypes.c_int),
        ("border_width", ctypes.c_int), ("depth", ctypes.c_int),
        ("visual", ctypes.c_void_p), ("root", ctypes.c_ulong),
        ("class_", ctypes.c_int), ("bit_gravity", ctypes.c_int),
        ("win_gravity", ctypes.c_int), ("backing_store", ctypes.c_int),
        ("backing_planes", ctypes.c_ulong), ("backing_pixel", ctypes.c_ulong),
        ("save_under", ctypes.c_int), ("colormap", ctypes.c_ulong),
        ("map_installed", ctypes.c_int), ("map_state", ctypes.c_int),
        ("all_event_masks", ctypes.c_long), ("your_event_mask", ctypes.c_long),
        ("do_not_propagate_mask", ctypes.c_long), ("override_redirect", ctypes.c_int),
        ("screen", ctypes.c_void_p),
    ]


class XImage(ctypes.Structure):
    _fields_ = [
        ("width", ctypes.c_int), ("height", ctypes.c_int),
        ("xoffset", ctypes.c_int), ("format", ctypes.c_int),
        ("data", ctypes.POINTER(ctypes.c_char)),
        ("byte_order", ctypes.c_int), ("bitmap_unit", ctypes.c_int),
        ("bitmap_bit_order", ctypes.c_int), ("bitmap_pad", ctypes.c_int),
        ("depth", ctypes.c_int), ("bytes_per_line", ctypes.c_int),
        ("bits_per_pixel", ctypes.c_int), ("red_mask", ctypes.c_ulong),
        ("green_mask", ctypes.c_ulong), ("blue_mask", ctypes.c_ulong),
    ]


class XErrorEvent(ctypes.Structure):
    _fields_ = [("type", ctypes.c_int), ("display", ctypes.c_void_p), ("resource_id", ctypes.c_ulong),
                ("serial", ctypes.c_ulong), ("error_code", ctypes.c_ubyte),
                ("request_code", ctypes.c_ubyte), ("minor_code", ctypes.c_ubyte)]


# 🤖 Agent: The handler records errors instead of letting Xlib's default exit the process on them.
X_ERRORS_SEEN = []


def _record_error(display, event):
    error = ctypes.cast(event, ctypes.POINTER(XErrorEvent)).contents
    X_ERRORS_SEEN.append(X_ERRORS.get(error.error_code, f'X error {error.error_code}'))
    return 0


ERROR_HANDLER = ctypes.CFUNCTYPE(ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p)(_record_error)
ERROR_HANDLER_TYPE = type(ERROR_HANDLER)


def error_text(errors):
    """The X errors recorded since a mark, for a message; a call that failed without one says so."""
    return ', '.join(errors) if errors else 'no X error recorded'


def channel_shifts(red, green, blue):
    """Each mask's shift and its value at the first set bit, or CaptureError for a mask with holes."""
    shifts = []
    for name, mask in zip(('red', 'green', 'blue'), (red, green, blue)):
        if not mask:
            raise CaptureError(f'the window visual has no {name} mask')
        if mask & (mask + (mask & -mask)):
            raise CaptureError(f'the {name} mask {mask:#x} is not one run of bits')
        shift = (mask & -mask).bit_length() - 1
        shifts.append((shift, mask >> shift))
    return shifts


def decode(raw, width, height, stride, bits_per_pixel, byte_order, red, green, blue):
    """RGB for a window's pixels, from the XImage's own depth, byte order and channel masks."""
    step, remainder = divmod(bits_per_pixel, 8)
    if remainder or step not in (2, 3, 4):
        raise CaptureError(f'{bits_per_pixel} bits per pixel is not one this decoder reads')
    if byte_order not in (LSB_FIRST, MSB_FIRST):
        raise CaptureError(f'unknown XImage byte order {byte_order}')
    if stride < width * step:
        raise CaptureError(f'a row of {stride} bytes is short for {width} pixels of {step} bytes')
    if len(raw) < stride * height:
        raise CaptureError(f'{len(raw)} bytes is short for {height} rows of {stride} bytes')
    order = 'little' if byte_order == LSB_FIRST else 'big'
    shifts = channel_shifts(red, green, blue)
    out = bytearray(width * height * 3)
    for y in range(height):
        line = raw[y * stride:(y + 1) * stride]
        for x in range(width):
            at = x * step
            pixel = int.from_bytes(line[at:at + step], order)
            to = (y * width + x) * 3
            for channel, (shift, top) in enumerate(shifts):
                out[to + channel] = (((pixel >> shift) & top) * 255 + top // 2) // top
    return bytes(out)


def display_number(name: str) -> int:
    """A local `:N` display's number; `:0`, a host name and a non-numeric value are refused."""
    match = re.fullmatch(r':(\d+)', name.strip())
    if match is None:
        raise CaptureError(f'display {name!r}: a local virtual display such as :78 is required')
    number = int(match.group(1))
    if number == 0:
        raise CaptureError('display :0 is the desktop; start a private Xvfb and pass its display')
    return number


def verify_private_display(name: str) -> str:
    """`name`, after proving a local Xvfb owns its socket and lock; anything else is refused."""
    number = display_number(name)
    socket_path = Path(f'/tmp/.X11-unix/X{number}')
    lock_path = Path(f'/tmp/.X{number}-lock')
    if not socket_path.exists() or not lock_path.is_file():
        raise CaptureError(f'display {name}: no X socket and lock; start it with Xvfb -displayfd')
    try:
        pid = int(lock_path.read_text().split()[0])
        owner = Path(f'/proc/{pid}/comm').read_text().strip()
    except (OSError, ValueError, IndexError) as error:
        raise CaptureError(f'display {name}: cannot read its owning process: {error}') from error
    if owner != 'Xvfb':
        raise CaptureError(f'display {name} is owned by {owner}, not Xvfb; use a private Xvfb')
    return name


class PrivateDisplay:
    """An Xvfb this process starts, on `requested`'s number or one Xvfb picks; never a desktop display."""

    def __init__(self, requested: str | None = None, screen: str = '1280x1024x24'):
        self.process = None
        self.name = None
        if requested is None:
            self._start_chosen(screen)
        else:
            self._start_number(display_number(requested), screen)

    def _start_number(self, number: int, screen: str):
        name = f':{number}'
        if Path(f'/tmp/.X{number}-lock').exists() or Path(f'/tmp/.X11-unix/X{number}').exists():
            raise CaptureError(f'display {name} is already in use; omit --display to let Xvfb pick one')
        try:
            self.process = subprocess.Popen(
                ['Xvfb', name, '-screen', '0', screen, '-nolisten', 'tcp', '+extension', 'GLX', '-noreset'],
                stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT)
        except OSError as error:
            raise CaptureError(f'Xvfb could not start: {error}') from error
        self._wait_for_number(number, name)

    def _wait_for_number(self, number: int, name: str):
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            if self.process.poll() is not None:
                break
            if Path(f'/tmp/.X11-unix/X{number}').exists():
                self.name = name
                return
            time.sleep(0.05)
        self.close()
        raise CaptureError(f'Xvfb did not report a ready display {name} within 30 seconds')

    def _start_chosen(self, screen: str):
        read_fd, write_fd = os.pipe()
        with os.fdopen(read_fd, 'rb', buffering=0) as ready, os.fdopen(write_fd, 'wb') as notify:
            try:
                self.process = subprocess.Popen(
                    ['Xvfb', '-displayfd', str(notify.fileno()), '-screen', '0', screen,
                     '-nolisten', 'tcp', '+extension', 'GLX', '-noreset'],
                    pass_fds=(notify.fileno(),), stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT)
            except OSError as error:
                raise CaptureError(f'Xvfb could not start: {error}') from error
            notify.close()
            try:
                if not select.select([ready], [], [], 30)[0]:
                    raise CaptureError('Xvfb did not report a ready display within 30 seconds')
                number = ready.readline().strip()
                if not number.isdigit():
                    raise CaptureError('Xvfb exited without reporting a ready display')
                self.name = ':' + number.decode('ascii')
            except BaseException:
                self.close()
                raise
        if self.name == ':0':
            self.close()
            self._start_any_above_zero(screen)

    def _start_any_above_zero(self, screen: str):
        for number in range(1, 200):
            if Path(f'/tmp/.X{number}-lock').exists() or Path(f'/tmp/.X11-unix/X{number}').exists():
                continue
            try:
                self._start_number(number, screen)
                return
            except CaptureError:
                continue
        raise CaptureError('Xvfb could not start on any display above :0')

    def close(self):
        process, self.process = self.process, None
        if process is None:
            return
        if process.poll() is None:
            process.terminate()
        try:
            process.wait(10)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


class X:
    def __init__(self, display: str):
        display = verify_private_display(display)
        library = ctypes.util.find_library('X11')
        if not library:
            raise CaptureError('libX11 was not found; install the X11 client library')
        try:
            self.lib = ctypes.CDLL(library)
        except OSError as error:
            raise CaptureError(f'libX11 could not be loaded: {error}') from error
        lib = self.lib
        lib.XOpenDisplay.restype = ctypes.c_void_p
        lib.XOpenDisplay.argtypes = [ctypes.c_char_p]
        lib.XDefaultRootWindow.restype = ctypes.c_ulong
        lib.XDefaultRootWindow.argtypes = [ctypes.c_void_p]
        lib.XQueryTree.argtypes = [ctypes.c_void_p, ctypes.c_ulong,
                                   ctypes.POINTER(ctypes.c_ulong), ctypes.POINTER(ctypes.c_ulong),
                                   ctypes.POINTER(ctypes.POINTER(ctypes.c_ulong)),
                                   ctypes.POINTER(ctypes.c_uint)]
        lib.XGetWindowAttributes.argtypes = [ctypes.c_void_p, ctypes.c_ulong,
                                             ctypes.POINTER(XWindowAttributes)]
        lib.XGetImage.restype = ctypes.POINTER(XImage)
        lib.XGetImage.argtypes = [ctypes.c_void_p, ctypes.c_ulong, ctypes.c_int, ctypes.c_int,
                                  ctypes.c_uint, ctypes.c_uint, ctypes.c_ulong, ctypes.c_int]
        lib.XDestroyImage.argtypes = [ctypes.POINTER(XImage)]
        lib.XFree.argtypes = [ctypes.c_void_p]
        lib.XSetErrorHandler.argtypes = [ERROR_HANDLER_TYPE]
        lib.XSetErrorHandler.restype = ctypes.c_void_p
        lib.XCloseDisplay.argtypes = [ctypes.c_void_p]
        self.dpy = lib.XOpenDisplay(display.encode())
        if not self.dpy:
            raise CaptureError(f'cannot open display {display}')
        # 🤖 Agent: Installed before the first window call, so a bad window is an error value, not an exit.
        lib.XSetErrorHandler(ERROR_HANDLER)

    def attributes(self, window: int):
        attributes = XWindowAttributes()
        mark = len(X_ERRORS_SEEN)
        if not self.lib.XGetWindowAttributes(self.dpy, window, ctypes.byref(attributes)):
            raise CaptureError(f'window {window:#x}: ' + error_text(X_ERRORS_SEEN[mark:]))
        return attributes

    def windows(self):
        """Every top-level window as `(id, width, height, mapped)`."""
        root = self.lib.XDefaultRootWindow(self.dpy)
        parent, root_return = ctypes.c_ulong(), ctypes.c_ulong()
        children, count = ctypes.POINTER(ctypes.c_ulong)(), ctypes.c_uint()
        mark = len(X_ERRORS_SEEN)
        if not self.lib.XQueryTree(self.dpy, root, ctypes.byref(parent), ctypes.byref(root_return),
                                   ctypes.byref(children), ctypes.byref(count)):
            raise CaptureError('XQueryTree: ' + error_text(X_ERRORS_SEEN[mark:]))
        try:
            out = []
            for i in range(count.value):
                attributes = XWindowAttributes()
                if not self.lib.XGetWindowAttributes(self.dpy, children[i], ctypes.byref(attributes)):
                    # 🤖 Agent: A window destroyed between the query and this read is not a candidate.
                    continue
                out.append((int(children[i]), attributes.width, attributes.height,
                            attributes.map_state == IS_VIEWABLE))
            return out
        finally:
            self.lib.XFree(children)

    def grab(self, window: int):
        """The window's pixels, in its own size, as RGB bytes; the image is freed on every path."""
        attributes = self.attributes(window)
        if attributes.map_state != IS_VIEWABLE:
            raise CaptureError(f'window {window:#x} is not viewable (map state {attributes.map_state})')
        width, height = attributes.width, attributes.height
        if width <= 0 or height <= 0:
            raise CaptureError(f'window {window:#x} is {width}x{height}')
        mark = len(X_ERRORS_SEEN)
        image = self.lib.XGetImage(self.dpy, window, 0, 0, width, height,
                                   ctypes.c_ulong(-1).value, ZPIXMAP)
        if not image:
            raise CaptureError(f'XGetImage on window {window:#x}: ' + error_text(X_ERRORS_SEEN[mark:]))
        try:
            im = image.contents
            if im.format != ZPIXMAP:
                raise CaptureError(f'window {window:#x}: image format {im.format}, not ZPIXMAP')
            if im.xoffset:
                raise CaptureError(f'window {window:#x}: image starts at x offset {im.xoffset}')
            if (im.width, im.height) != (width, height):
                raise CaptureError(f'window {window:#x}: image is {im.width}x{im.height}, window {width}x{height}')
            raw = ctypes.string_at(im.data, im.bytes_per_line * height)
            rgb = decode(raw, width, height, im.bytes_per_line, im.bits_per_pixel, im.byte_order,
                         im.red_mask, im.green_mask, im.blue_mask)
        finally:
            self.lib.XDestroyImage(image)
        return rgb, width, height

    def close(self):
        self.lib.XCloseDisplay(self.dpy)


def choose_window(x: X, display: str, window: int | None, size):
    """The window to capture: the explicit one, or the only mapped top-level window of `size`."""
    windows = x.windows()
    if window is not None:
        found = next((w for w in windows if w[0] == window), None)
        if found is None:
            raise CaptureError(f'window {window:#x} is not a top-level window of {display}')
        if not found[3]:
            raise CaptureError(f'window {window:#x} is not viewable')
        if size is not None and (found[1], found[2]) != size:
            raise CaptureError(f'window {window:#x} is {found[1]}x{found[2]}, --size asks for {size[0]}x{size[1]}')
        return window
    matches = [w for w in windows if w[3] and (w[1], w[2]) == size]
    if not matches:
        seen = ', '.join(f'{w[0]:#x} {w[1]}x{w[2]}' for w in windows if w[3]) or 'none'
        raise CaptureError(f'no mapped {size[0]}x{size[1]} window on {display} (mapped: {seen}); pass --window ID')
    if len(matches) > 1:
        seen = ', '.join(f'{w[0]:#x}' for w in matches)
        raise CaptureError(f'{len(matches)} mapped {size[0]}x{size[1]} windows on {display} ({seen}); '
                           'pass --window ID')
    return matches[0][0]


def png_bytes(rgb: bytes, width: int, height: int) -> bytes:
    """RGBA, the form the game's own screenshots are written in, so one comparator reads both."""

    def chunk(kind: bytes, data: bytes) -> bytes:
        body = kind + data
        return struct.pack('>I', len(data)) + body + struct.pack('>I', zlib.crc32(body) & 0xFFFFFFFF)

    rows = []
    for y in range(height):
        line = bytearray(b'\x00')
        for x in range(width):
            at = (y * width + x) * 3
            line += rgb[at:at + 3] + b'\xff'
        rows.append(bytes(line))
    return (b'\x89PNG\r\n\x1a\n'
            + chunk(b'IHDR', struct.pack('>IIBBBBB', width, height, 8, 6, 0, 0, 0))
            + chunk(b'IDAT', zlib.compress(b''.join(rows), 6))
            + chunk(b'IEND', b''))


def output_path(path) -> Path:
    """The requested path, or a fresh file in a private temporary folder; a symbolic link is refused."""
    if path is None:
        return Path(tempfile.mkdtemp(prefix='sunrise-vanilla-capture-')) / 'capture.png'
    path = Path(path)
    if path.is_symlink():
        raise CaptureError(f'{path} is a symbolic link; pick another output path')
    return path


def write_png(path: Path, rgb: bytes, width: int, height: int) -> Path:
    """Write `rgb` as the PNG at `path`, beside it and renamed, so a failed write leaves no half file."""
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    data = png_bytes(rgb, width, height)
    descriptor, temporary = tempfile.mkstemp(prefix=path.name + '.', dir=str(path.parent))
    try:
        with os.fdopen(descriptor, 'wb') as stream:
            stream.write(data)
        os.replace(temporary, path)
    except BaseException:
        Path(temporary).unlink(missing_ok=True)
        raise
    return path


def parse_size(text: str):
    try:
        width, height = (int(value) for value in text.lower().split('x'))
    except ValueError:
        raise CaptureError(f'--size {text}: WIDTHxHEIGHT, e.g. 854x480')
    if width <= 0 or height <= 0:
        raise CaptureError(f'--size {text}: both sides must be positive')
    return width, height


def capture(display: str, out: Path, size, window: int | None = None) -> Path:
    x = X(display)
    try:
        chosen = choose_window(x, display, window, size)
        rgb, width, height = x.grab(chosen)
    finally:
        x.close()
    if size is not None and (width, height) != tuple(size):
        raise CaptureError(f'captured {width}x{height}, --size asks for {size[0]}x{size[1]}')
    write_png(out, rgb, width, height)
    return out


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('display', nargs='?', default=None, help='X display, e.g. :78')
    parser.add_argument('path', nargs='?', default=None, help='output PNG')
    parser.add_argument('--display', dest='display_opt', default=None)
    parser.add_argument('--out', type=Path, default=None)
    parser.add_argument('--size', default=None, help='window size to find, WIDTHxHEIGHT (default: 854x480)')
    parser.add_argument('--window', type=lambda value: int(value, 0),
                        help='window id (0x… or decimal), instead of finding it by size')
    args = parser.parse_args(argv)
    display = args.display_opt or args.display or ':78'
    out, allocated = None, args.out is None and args.path is None
    try:
        size = parse_size(args.size) if args.size is not None else (None if args.window is not None else (854, 480))
        out = output_path(args.out or (Path(args.path) if args.path else None))
        print(capture(display, out, size, args.window))
    except (CaptureError, OSError) as error:
        if allocated and out is not None:
            shutil.rmtree(out.parent, ignore_errors=True)
        print(error, file=sys.stderr)
        return 2
    return 0


if __name__ == '__main__':
    sys.exit(main())
