#!/usr/bin/env python3
"""Capture a window on the Xvfb this run started, as a PNG one exact comparator reads."""
import argparse
import ctypes
import ctypes.util
import os
import re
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
# 🤖 Agent: The displays this tool never starts or connects to: the desktop and the reserved capture display.
RESERVED_DISPLAYS = (0, 99)
PNG_SIGNATURE = b'\x89PNG\r\n\x1a\n'
COOKIE_NAME = b'MIT-MAGIC-COOKIE-1'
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
    """A local `:N` display's number; :0, :99, a host name and a non-numeric value are refused."""
    match = re.fullmatch(r':(\d+)', name.strip())
    if match is None:
        raise CaptureError(f'display {name!r}: a local virtual display such as :78 is required')
    number = int(match.group(1))
    if number in RESERVED_DISPLAYS:
        raise CaptureError(f'display :{number} is reserved (the desktop is :0); start a private Xvfb')
    return number


def socket_path(number: int) -> Path:
    return Path(f'/tmp/.X11-unix/X{number}')


def lock_path(number: int) -> Path:
    return Path(f'/tmp/.X{number}-lock')


def lock_pid(number: int):
    """The pid the display's lock names, or None when there is no readable lock."""
    try:
        return int(lock_path(number).read_text().split()[0])
    except (OSError, ValueError, IndexError):
        return None


def claimed(number: int) -> bool:
    """Whether a socket or lock already claims the display, checked before any Xvfb is started for it."""
    return socket_path(number).exists() or lock_path(number).exists()


def free_display_number(start: int = 1, stop: int = 200):
    """The first number this run can claim, never a reserved display and never one already claimed."""
    for number in range(start, stop):
        if number not in RESERVED_DISPLAYS and not claimed(number):
            return number
    return None


def auth_file(folder: Path) -> Path:
    """A new Xauthority file holding one random wildcard cookie, so only this run's Xvfb accepts it."""
    cookie = os.urandom(16)
    entry = (struct.pack('>H', 0xFFFF) + struct.pack('>H', 0) + struct.pack('>H', 0)
             + struct.pack('>H', len(COOKIE_NAME)) + COOKIE_NAME
             + struct.pack('>H', len(cookie)) + cookie)
    path = folder / 'Xauthority'
    path.write_bytes(entry)
    path.chmod(0o600)
    return path


_LIBX11 = None


def xlib():
    """libX11, loaded and given its signatures once; every X call in this tool goes through it."""
    global _LIBX11
    if _LIBX11 is not None:
        return _LIBX11
    library = ctypes.util.find_library('X11')
    if not library:
        raise CaptureError('libX11 was not found; install the X11 client library')
    try:
        lib = ctypes.CDLL(library)
    except OSError as error:
        raise CaptureError(f'libX11 could not be loaded: {error}') from error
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
    _LIBX11 = lib
    return lib


def open_display(name: str, auth: Path):
    """XOpenDisplay that presents only this run's cookie; None when the display does not accept it."""
    lib = xlib()
    previous = os.environ.get('XAUTHORITY')
    os.environ['XAUTHORITY'] = str(auth)
    try:
        return lib.XOpenDisplay(name.encode())
    finally:
        if previous is None:
            os.environ.pop('XAUTHORITY', None)
        else:
            os.environ['XAUTHORITY'] = previous


def reap(process, timeout: float = 10):
    """Wait for a process, killing it after `timeout`; an interrupt during the wait kills it and waits again."""
    for _ in range(6):
        try:
            process.wait(timeout)
            return
        except subprocess.TimeoutExpired:
            process.kill()
            timeout = 5
        except KeyboardInterrupt:
            process.kill()
            timeout = 5
    try:
        process.wait(5)
    except (subprocess.TimeoutExpired, KeyboardInterrupt):
        pass


def verify_owned_display(name: str, owner_pid, auth) -> str:
    """`name`, after proving that `owner_pid`'s Xvfb holds its lock and socket and knows `auth`."""
    number = display_number(name)
    if owner_pid is None or auth is None:
        raise CaptureError(f'display {name}: pass the --owner-pid and --auth of the Xvfb that owns it')
    try:
        owner_pid = int(owner_pid)
    except (TypeError, ValueError) as error:
        raise CaptureError(f'display {name}: owner pid {owner_pid!r} is not a number') from error
    if not socket_path(number).exists():
        raise CaptureError(f'display {name}: no X socket; start the Xvfb this capture should read')
    if lock_pid(number) != owner_pid:
        raise CaptureError(f'display {name} is not owned by pid {owner_pid}')
    try:
        owner = Path(f'/proc/{owner_pid}/comm').read_text().strip()
    except OSError as error:
        raise CaptureError(f'display {name}: cannot read its owning process: {error}') from error
    if owner != 'Xvfb':
        raise CaptureError(f'display {name} is owned by {owner}, not Xvfb; use a private Xvfb')
    return name


class PrivateDisplay:
    """One Xvfb this process starts, on a number it claims first and a cookie only it knows."""

    def __init__(self, requested: str | None = None, screen: str = '1280x1024x24', attempts: int = 20):
        self.process = None
        self.name = None
        self.pid = None
        self.auth = None
        self.folder = Path(tempfile.mkdtemp(prefix='sunrise-xvfb-'))
        try:
            self.auth = auth_file(self.folder)
            if requested is None:
                self._start_free(screen, attempts)
            else:
                number = display_number(requested)
                if claimed(number):
                    raise CaptureError(f'display :{number} is already claimed; omit --display to claim a free one')
                self._start(number, screen)
        except BaseException:
            self.close()
            raise

    def _start_free(self, screen: str, attempts: int):
        """Start on a free number, trying another when a racing launcher claims it between the check and the start."""
        last = None
        for _ in range(attempts):
            number = free_display_number()
            if number is None:
                raise CaptureError('no free display number between :1 and :199')
            try:
                self._start(number, screen)
                return
            except CaptureError as error:
                last = error
        raise CaptureError(f'Xvfb could not claim a free display: {last}')

    def _start(self, number: int, screen: str):
        try:
            self.process = subprocess.Popen(
                ['Xvfb', f':{number}', '-auth', str(self.auth), '-screen', '0', screen,
                 '-nolisten', 'tcp', '+extension', 'GLX', '-noreset'],
                stdout=subprocess.DEVNULL, stderr=subprocess.STDOUT)
        except OSError as error:
            raise CaptureError(f'Xvfb could not start: {error}') from error
        self.pid = self.process.pid
        self.name = f':{number}'
        try:
            self._wait_ready(number)
        except BaseException:
            self._stop()
            raise

    def _wait_ready(self, number: int):
        """Socket, lock pid and child checked in one pass, then proved by an authenticated connection."""
        deadline = time.monotonic() + 30
        while time.monotonic() < deadline:
            if self.process.poll() is not None:
                raise CaptureError(f'Xvfb exited before display :{number} was ready')
            if socket_path(number).exists() and lock_pid(number) == self.pid:
                display = open_display(f':{number}', self.auth)
                if not display:
                    raise CaptureError(f'display :{number} did not accept this run\'s cookie')
                xlib().XCloseDisplay(display)
                return
            time.sleep(0.05)
        raise CaptureError(f'Xvfb did not report a ready display :{number} within 30 seconds')

    def _stop(self):
        """Reap the Xvfb this object started, once, whatever state it is in."""
        process, self.process = self.process, None
        self.name = self.pid = None
        if process is not None:
            if process.poll() is None:
                process.terminate()
            reap(process, 10)

    def close(self):
        """Stop this run's Xvfb and remove its cookie folder; safe to call more than once."""
        try:
            self._stop()
        finally:
            shutil.rmtree(self.folder, ignore_errors=True)
            self.auth = None


class X:
    """An Xlib connection to a display this run started, proved by that display's pid and cookie."""

    def __init__(self, display: str, owner_pid, auth):
        self.display = verify_owned_display(display, owner_pid, auth)
        self.lib = xlib()
        self.dpy = open_display(self.display, auth)
        if not self.dpy:
            raise CaptureError(f'display {self.display} refused this run\'s cookie')
        # 🤖 Agent: Installed before the first window call, so a bad window is an error value, not an exit.
        self.lib.XSetErrorHandler(ERROR_HANDLER)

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
        """Close the Xlib connection, once; a disconnect that fails has nothing left to clean."""
        dpy, self.dpy = getattr(self, 'dpy', None), None
        if dpy is None:
            return
        try:
            self.lib.XCloseDisplay(dpy)
        except OSError:
            pass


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
    return (PNG_SIGNATURE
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


def capture(display: str, out: Path, size, owner_pid, auth, window: int | None = None) -> Path:
    """Capture `window` or the one window of `size` on `display`, which `owner_pid` and `auth` must own."""
    x = X(display, owner_pid, auth)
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
    parser.add_argument('display', nargs='?', default=None, help='X display this run started, e.g. :78')
    parser.add_argument('path', nargs='?', default=None, help='output PNG')
    parser.add_argument('--display', dest='display_opt', default=None)
    parser.add_argument('--owner-pid', type=int, default=None, help="the pid of the Xvfb that owns it")
    parser.add_argument('--auth', type=Path, default=None, help="that Xvfb's Xauthority cookie file")
    parser.add_argument('--out', type=Path, default=None)
    parser.add_argument('--size', default=None, help='window size to find, WIDTHxHEIGHT (default: 854x480)')
    parser.add_argument('--window', type=lambda value: int(value, 0),
                        help='window id (0x… or decimal), instead of finding it by size')
    args = parser.parse_args(argv)
    display = args.display_opt or args.display
    if not display:
        parser.error('pass the display this run started, e.g. :78')
    if args.owner_pid is None or args.auth is None:
        parser.error('--owner-pid and --auth prove the display belongs to this run')
    allocated = args.out is None and args.path is None
    out, captured = None, False
    try:
        size = parse_size(args.size) if args.size is not None else (None if args.window is not None else (854, 480))
        out = output_path(args.out or (Path(args.path) if args.path else None))
        print(capture(display, out, size, args.owner_pid, args.auth, args.window))
        captured = True
        return 0
    except (CaptureError, OSError) as error:
        print(error, file=sys.stderr)
        return 2
    finally:
        # 🤖 Agent: An interrupt or a disconnect must not leave the allocated folder behind; a requested path stays.
        if allocated and out is not None and not captured:
            shutil.rmtree(out.parent, ignore_errors=True)


if __name__ == '__main__':
    sys.exit(main())
