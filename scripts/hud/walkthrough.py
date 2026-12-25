#!/usr/bin/env python3
"""Walk through the desktop board on a virtual display: one picture per step.

    scripts/hud/walkthrough.py OUT --board target/release/vissue-hud

The board runs with `--offline` over a tracker this script writes, with invented
projects and dates around today. Every step presses keys, as a person would.
`OUT` gets a picture per step, `NN-STEP.png`, and `timings.json`, with the
milliseconds from the last key press of a step to the first changed picture.

A picture is a copy of the board's own window and of nothing else. A step that
leaves the picture as it was, or that ends in an empty one, keeps no picture and
fails the walk, and so does a board that stops: the exit status is 1. A step
slower than the bar is marked and does not fail the walk, since a busy machine
is slow too.

Needs Xvfb, libX11 and libXtst. The board draws on the CPU, so no graphics card
is asked for. The display, the home directory and the sockets are private to the
run.
"""
import argparse
import contextlib
import ctypes
import datetime
import json
import os
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import time
import zlib
from ctypes import POINTER, byref, c_char_p, c_int, c_long, c_ubyte, c_uint, c_ulong, c_void_p
from pathlib import Path
from typing import NamedTuple

BAR_MS = 100
PATIENCE_S = 5.0
# Longer than a caret stays on or off, so a blink is not taken for a change.
STILL_S = 0.6
TYPING_S = 0.02
# Text has soft edges, so a painted board holds hundreds of colours. A window
# that shows its background alone holds one.
FEWEST_COLOURS = 16
APP_IDS = ("me.rgoswami.vissue-hud", "me.rgoswami.vissue-hud.window")

# Enough projects to overfill the first page, and lamps in more than one.
SMALL_PROJECTS = {
    "almanac": ["Print the tide table on one page", "Name the source of every sunrise"],
    "bell-buoy": ["Weigh the clapper", "Paint the buoy before the ice", "Replace the buoy lamp"],
    "breakwater": ["Measure the gap at the north end"],
    "chart-room": ["File the charts by coast", "Mark the wrecks found this year"],
    "coal-store": [],
    "ferry": ["Post the winter times", "Call the harbour when the ferry is late"],
    "harbour-master-correspondence": ["Answer the letter about the mooring fees"],
    "keepers-garden": ["Move the beans out of the wind"],
    "pilot-boat": ["Fit a stern lamp", "Teach the new pilot the south passage"],
    "signal-mast": ["Splice the halyard"],
    "slipway": [],
    "tide-gauge": ["Clean the float", "Compare the gauge with the almanac"],
    "weather-glass": ["Read the glass at six"],
}


class Step(NamedTuple):
    """One picture: its name, the way to it, and what it shows.

    An item of `keys` is a key by its X11 name, or text to type. The last key is
    the timed one. `command` is a flag for a second `vissue-hud`, which is what a
    key binding of the desktop runs. `ends` is what the step waits for: a changed
    `picture`, a `new window`, or `no window`.
    """

    name: str
    shows: str
    keys: tuple = ()
    command: str = ""
    ends: str = "picture"


STEPS = [
    Step("projects", "the project list, most ready tickets first", ends="new window"),
    Step("ready", "the first project: what is ready, and the ticket under the cursor", ("Return",)),
    Step("list", "every ticket of the project, children under their parent", ("2",)),
    Step("list-only", "the same list without the open ticket", ("z",)),
    Step("list-end", "the last ticket of the list, reached by key", ("z", *"jjjjjjjj")),
    Step("tree", "the second ticket, with its children in the tree", ("k",) * 7),
    Step("child", "one of the children: claimed, due soon, with a longer text", ("j",)),
    Step("related", "tickets near this one, and why", ("Return",)),
    Step("notes", "the logbook of the ticket", ("Return",)),
    Step("recall", "what the ticket stands on: its plan, its inputs, their deeds", ("Return",)),
    Step("note-field", "an empty field for a note", ("n",)),
    Step("note-typed", "the note as typed", ("Keeper agrees, order by hour",)),
    Step("note-saved", "the note in the logbook", ("Return",)),
    Step("confirm", "the question before a ticket is closed", ("D",)),
    Step("add-field", "an empty field for a new ticket", ("n", "a")),
    Step("add-typed", "the title as typed", ("Oil the lamp door",)),
    Step("add-saved", "the new ticket in the list", ("Return",)),
    Step("agenda", "what is due or planned in the next two weeks", ("4",)),
    Step("claims", "who holds what", ("3",)),
    Step("find-field", "the search field, inside a project", ("1", "slash")),
    Step("find-typed", "the tickets of the project that match", ("horn",)),
    Step("find-left", "the project list again", ("Escape", "Escape", "Escape")),
    Step("last-project", "the cursor on the last project", ("j",) * len(SMALL_PROJECTS)),
    Step("search-field", "the search field, over every project", ("slash",)),
    Step("search-typed", "the matching tickets of every project", ("lamp",)),
    Step("help", "the keys", ("Return", "question")),
    Step("commands", "the list of actions", ("colon",)),
    Step("commands-typed", "the actions that match", ("note",)),
    Step("search-left", "the project list, with the search gone", ("Escape", "Escape")),
    Step("hidden", "nothing: the board waits for a summons", ("Escape",), ends="no window"),
    Step("shown", "the board as it was left", command="--toggle", ends="new window"),
    Step("window", "the board in a window of its own", ("P",), ends="new window"),
]


class Unmet(Exception):
    """A step did not do what it is there to show."""


class Stopped(Exception):
    """The board, or the display under it, is gone."""


def write_tracker(root):
    """Write the invented tracker, with its dates counted from today.

    In `lantern.org`, `@-3` stands for the day three days ago.
    """

    def day(offset):
        date = datetime.date.today() + datetime.timedelta(days=int(offset))
        return date.strftime("%Y-%m-%d %a")

    lantern = Path(__file__).with_name("lantern.org").read_text()
    projects = {"lantern": lantern}
    for name, titles in SMALL_PROJECTS.items():
        tickets = [lantern.partition("\n\n")[0].replace("lantern", name)]
        for number, title in enumerate(titles, 1):
            tickets.append(
                f"* TODO [#B] {title} :task:\n"
                ":PROPERTIES:\n"
                f":ID:         {name}-{number:04d}\n"
                f":CREATED:    [@-{number}]\n"
                ":TYPE:       task\n"
                ":END:"
            )
        projects[name] = "\n\n".join(tickets) + "\n"
    for name, text in projects.items():
        directory = root / "Software" / name
        directory.mkdir(parents=True)
        (directory / "issues.org").write_text(re.sub(r"@([+-]\d+)", lambda found: day(found[1]), text))


def fields(kind, names):
    return [(name, kind) for name in names.split()]


class Attributes(ctypes.Structure):
    """`XWindowAttributes`."""

    _fields_ = [
        *fields(c_int, "x y width height border_width depth"),
        *fields(c_void_p, "visual"),
        *fields(c_ulong, "root"),
        *fields(c_int, "window_class bit_gravity win_gravity backing_store"),
        *fields(c_ulong, "backing_planes backing_pixel"),
        *fields(c_int, "save_under"),
        *fields(c_ulong, "colormap"),
        *fields(c_int, "map_installed map_state"),
        *fields(c_long, "all_event_masks your_event_mask do_not_propagate_mask"),
        *fields(c_int, "override_redirect"),
        *fields(c_void_p, "screen"),
    ]


class Image(ctypes.Structure):
    """The head of `XImage`, up to the last field read here."""

    _fields_ = [
        *fields(c_int, "width height xoffset format"),
        *fields(c_void_p, "data"),
        *fields(c_int, "byte_order bitmap_unit bitmap_bit_order bitmap_pad"),
        *fields(c_int, "depth bytes_per_line bits_per_pixel"),
    ]


class ClassHint(ctypes.Structure):
    """`XClassHint`. winit writes the app id into both names."""

    _fields_ = fields(c_void_p, "instance app_id")


def library(name, calls):
    """Load a C library and declare the calls made into it: result, then arguments."""
    loaded = ctypes.CDLL(name)
    for call, (result, *arguments) in calls.items():
        getattr(loaded, call).restype = result
        getattr(loaded, call).argtypes = arguments
    return loaded


class Display:
    """The virtual display: key presses in, the pixels of one window out."""

    def __init__(self, name):
        display, window, number = c_void_p, c_ulong, POINTER(c_ulong)
        self.x11 = library(
            "libX11.so.6",
            {
                "XOpenDisplay": (display, c_char_p),
                "XDefaultRootWindow": (window, display),
                "XSetErrorHandler": (c_void_p, c_void_p),
                "XSync": (c_int, display, c_int),
                "XFree": (c_int, c_void_p),
                "XQueryTree": (c_int, display, window, number, number, POINTER(number), POINTER(c_uint)),
                "XGetWindowAttributes": (c_int, display, window, POINTER(Attributes)),
                "XGetClassHint": (c_int, display, window, POINTER(ClassHint)),
                "XSetInputFocus": (c_int, display, window, c_int, c_ulong),
                "XStringToKeysym": (c_ulong, c_char_p),
                "XKeysymToKeycode": (c_ubyte, display, c_ulong),
                "XkbKeycodeToKeysym": (c_ulong, display, c_ubyte, c_uint, c_uint),
                "XGetImage": (POINTER(Image), display, window, *[c_int] * 2, *[c_uint] * 2, c_ulong, c_int),
                "XDestroyImage": (c_int, POINTER(Image)),
            },
        )
        self.xtest = library(
            "libXtst.so.6",
            {
                "XTestFakeKeyEvent": (c_int, display, c_uint, c_int, c_ulong),
                "XTestFakeMotionEvent": (c_int, display, c_int, c_int, c_int, c_ulong),
            },
        )
        # A window can close between two calls. The second call then returns
        # nothing, where Xlib by itself would end this process.
        self.on_error = ctypes.CFUNCTYPE(c_int, c_void_p, c_void_p)(lambda _display, _error: 0)
        self.x11.XSetErrorHandler(self.on_error)
        self.handle = self.x11.XOpenDisplay(name.encode())
        if not self.handle:
            raise Stopped(f"the display {name} does not open")
        self.root = self.x11.XDefaultRootWindow(self.handle)
        # The pointer waits in a corner, where it does not light up a row.
        self.xtest.XTestFakeMotionEvent(self.handle, -1, 0, 0, 0)

    def board_window(self):
        """The window in view that carries an app id of the board, or None."""
        root, parent, count, children = c_ulong(), c_ulong(), c_uint(), POINTER(c_ulong)()
        self.x11.XQueryTree(self.handle, self.root, byref(root), byref(parent), byref(children), byref(count))
        windows = children[: count.value]
        if children:
            self.x11.XFree(children)
        return next((window for window in windows if self.in_view(window) and self.app_id(window) in APP_IDS), None)

    def in_view(self, window):
        """The attributes of a window that is on the display, or None."""
        viewable, seen = 2, Attributes()
        found = self.x11.XGetWindowAttributes(self.handle, window, byref(seen))
        return seen if found and seen.map_state == viewable else None

    def app_id(self, window):
        hint = ClassHint()
        if not self.x11.XGetClassHint(self.handle, window, byref(hint)):
            return None
        app_id = ctypes.string_at(hint.app_id).decode()
        self.x11.XFree(hint.instance)
        self.x11.XFree(hint.app_id)
        return app_id

    def focus(self, window):
        """Give the window the keyboard. A desktop does this, and a bare display does not."""
        revert_to_parent = 2
        self.x11.XSetInputFocus(self.handle, window, revert_to_parent, 0)
        self.x11.XSync(self.handle, 0)

    def picture(self, window):
        """Width, height and pixels, four bytes each: blue, green, red, unused. None without a window."""
        seen = self.in_view(window)
        if seen is None:
            return None
        every_plane, z_pixmap = ctypes.c_ulong(-1).value, 2
        image = self.x11.XGetImage(self.handle, window, 0, 0, seen.width, seen.height, every_plane, z_pixmap)
        if not image:
            return None
        head = image.contents
        pixels = ctypes.string_at(head.data, head.bytes_per_line * head.height)
        layout = (head.bits_per_pixel, head.bytes_per_line)
        self.x11.XDestroyImage(image)
        if layout != (32, 4 * seen.width):
            raise Stopped(f"cannot read pixels of {layout[0]} bits, {layout[1]} bytes to a line")
        return seen.width, seen.height, pixels

    def strokes(self, keys):
        """The keysyms of `keys`, one by one. An item without an X11 name is text."""
        for item in keys:
            named = self.x11.XStringToKeysym(item.encode())
            yield from [named] if named else map(ord, item)

    def press(self, keysym):
        """Press and release the key that types `keysym`, with Shift where it takes one."""
        shift = self.x11.XKeysymToKeycode(self.handle, self.x11.XStringToKeysym(b"Shift_L"))
        code = self.x11.XKeysymToKeycode(self.handle, keysym)
        if not code:
            raise Stopped(f"the display has no key for {keysym:#x}")
        plain = self.x11.XkbKeycodeToKeysym(self.handle, code, 0, 0) == keysym
        held = [code] if plain else [shift, code]
        for down, codes in ((1, held), (0, reversed(held))):
            for one in codes:
                self.xtest.XTestFakeKeyEvent(self.handle, one, down, 0)
        self.x11.XSync(self.handle, 0)


def empty(picture):
    """Whether the picture holds too few colours to show anything. A sample of it tells."""
    return len(set(memoryview(picture[2]).cast("I")[::7])) < FEWEST_COLOURS


def write_png(path, picture):
    width, height, pixels = picture
    rgb = bytearray(3 * width * height)
    rgb[0::3], rgb[1::3], rgb[2::3] = pixels[2::4], pixels[1::4], pixels[0::4]
    lines = b"".join(b"\0" + rgb[at : at + 3 * width] for at in range(0, len(rgb), 3 * width))

    def chunk(kind, body):
        return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body))

    size = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    path.write_bytes(
        b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", size) + chunk(b"IDAT", zlib.compress(lines, 9)) + chunk(b"IEND", b"")
    )


class Board:
    """The running board, seen through its window."""

    def __init__(self, program, environment, display, log, arguments):
        self.program, self.environment, self.display = program, environment, display
        self.window = None
        self.started = time.perf_counter()
        self.process = subprocess.Popen([program, *arguments], env=environment, stdout=log, stderr=log)

    def alive(self):
        if self.process.poll() is not None:
            raise Stopped(f"the board stopped with status {self.process.returncode}")

    def look(self):
        """The picture in the board's window now."""
        self.alive()
        picture = self.display.picture(self.window)
        if picture is None:
            raise Stopped("the window of the board is gone")
        return picture

    def wait(self, started, done, otherwise):
        """The seconds from `started` until `done()` is true.

        They include the last look at the window, which takes a few milliseconds.
        """
        while time.perf_counter() - started < PATIENCE_S:
            self.alive()
            if done():
                return time.perf_counter() - started
            time.sleep(0.001)
        raise Unmet(otherwise)

    def settle(self):
        """Wait until nothing new appears.

        Returns when the picture that stays came, and that picture. When a caret
        blinks there are two that stay, and the one with the caret is the first: a
        field that opens shows it at once.
        """
        came = time.perf_counter()
        known, since, deadline = [(came, self.look())], [], came + PATIENCE_S
        while time.perf_counter() - known[-1][0] < STILL_S:
            picture = self.look()
            if all(picture != old for _, old in known):
                known, since = [known[-1], (time.perf_counter(), picture)], []
            if picture not in since:
                since.append(picture)
            if known[-1][0] > deadline:
                raise Unmet(f"the picture still changes after {PATIENCE_S:.0f} s")
            time.sleep(0.01)
        stay = [(came, picture) for came, picture in known if picture in since]
        return stay[0][0], [picture for _, picture in stay]

    def new_window(self):
        """Whether another window of the board is painted. If so, it takes the keyboard."""
        window = self.display.board_window()
        if window in (None, self.window):
            return False
        picture = self.display.picture(window)
        if picture is None or empty(picture):
            return False
        self.window = window
        self.display.focus(window)
        return True

    def no_window(self):
        if self.display.board_window() is not None:
            return False
        self.window = None
        return True

    def take(self, step):
        """Do one step.

        Returns the seconds to the first and to the last change, and the picture.
        """
        started, before = self.started, []
        if step.keys:
            *lead, timed = self.display.strokes(step.keys)
            for stroke in lead:
                self.display.press(stroke)
                time.sleep(TYPING_S)
            _, before = self.settle()
            started = time.perf_counter()
            self.display.press(timed)
        elif step.command:
            started = time.perf_counter()
            subprocess.run([self.program, step.command], env=self.environment, check=True, timeout=PATIENCE_S)

        if step.ends == "no window":
            return self.wait(started, self.no_window, "the window is still there"), None, None
        if step.ends == "new window":
            first = self.wait(started, self.new_window, "no painted window came")
        else:
            first = self.wait(started, lambda: self.look() not in before, "the picture did not change")
        changed, shown = self.settle()
        if step.ends == "picture" and all(picture in before for picture in shown):
            raise Unmet("the picture changed and went back")
        if empty(shown[0]):
            raise Unmet("the picture is empty")
        return first, max(first, changed - started), shown[0]


@contextlib.contextmanager
def ended(process):
    """End the process on the way out, however the block ends."""
    try:
        yield process
    finally:
        process.terminate()
        try:
            process.wait(5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


@contextlib.contextmanager
def virtual_display(xvfb, log):
    """Start the virtual display and yield its name."""
    ready, tell = os.pipe()
    command = [xvfb, "-displayfd", str(tell), "-screen", "0", "1280x900x24", "-nolisten", "tcp"]
    process = subprocess.Popen(command, pass_fds=[tell], stdout=log, stderr=log)
    os.close(tell)
    with ended(process), os.fdopen(ready) as number:
        name = number.readline().strip()
        if not name:
            raise Stopped(f"{xvfb} did not start")
        yield f":{name}"


def private_environment(home, display):
    """Search paths, language and fonts of the person who runs this, and nothing else of theirs."""
    kept = {name: os.environ[name] for name in ("PATH", "LANG", "LD_LIBRARY_PATH") if name in os.environ}
    runtime = home / "run"
    runtime.mkdir(mode=0o700)
    # The board has no font of its own, and without these it may find a serif alone.
    for fonts in (".fonts", ".local/share/fonts", ".config/fontconfig"):
        if (Path.home() / fonts).is_dir():
            (home / fonts).parent.mkdir(parents=True, exist_ok=True)
            (home / fonts).symlink_to(Path.home() / fonts)
    return kept | {
        "HOME": str(home),
        "XDG_RUNTIME_DIR": str(runtime),
        "DISPLAY": display,
        "WINIT_X11_SCALE_FACTOR": "1",
        "ICED_BACKEND": "tiny-skia",
        "RUST_BACKTRACE": "1",
        "VISSUE_AGENT": "juno",
        "VISSUE_HUD_TRAY": "0",
        "VISSUE_HUD_NOTIFY": "0",
    }


def walk(board, out):
    """Take every step, keep its picture, and return one entry per step."""
    entries = []
    for number, step in enumerate(STEPS, 1):
        entry = {"step": step.name, "shows": step.shows, "keys": step.keys, "ms": None, "picture": None}
        entries.append(entry)
        try:
            first, last, picture = board.take(step)
        except Unmet as problem:
            entry["error"] = str(problem)
            continue
        except Stopped as problem:
            entry["error"] = str(problem)
            break
        entry["ms"] = round(1000 * first, 1)
        if picture:
            entry["settled_ms"] = round(1000 * last, 1)
            entry["picture"] = f"{number:02d}-{step.name}.png"
            write_png(out / entry["picture"], picture)
        # The first step is the start of the program, which no key press waits for.
        entry["over_bar"] = number > 1 and entry["ms"] > BAR_MS
    return entries


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("out", type=Path, metavar="OUT", help="a new or empty directory")
    parser.add_argument("--board", default="target/release/vissue-hud", help="the board to walk through")
    parser.add_argument("--xvfb", default="Xvfb", help="the virtual display program")
    args = parser.parse_args()
    programs = {name: shutil.which(name) for name in (args.board, args.xvfb)}
    for name, path in programs.items():
        if not path:
            parser.error(f"{name} is not a program on this machine")
    if args.out.exists() and any(args.out.iterdir()):
        parser.error(f"{args.out} is not empty, and an old picture must not pass for a new one")
    args.out.mkdir(parents=True, exist_ok=True)

    with tempfile.TemporaryDirectory(prefix="vissue-hud-") as scratch, tempfile.TemporaryFile("w+") as log:
        home = Path(scratch)
        write_tracker(home / "tracker")
        arguments = ["--foreground", "--offline", "--root", str(home / "tracker"), "--prefix", "Software"]
        try:
            with virtual_display(programs[args.xvfb], log) as name:
                environment = private_environment(home, name)
                board = Board(os.path.abspath(programs[args.board]), environment, Display(name), log, arguments)
                with ended(board.process):
                    entries = walk(board, args.out)
        except Stopped as problem:
            entries = [{"step": "start", "ms": None, "picture": None, "error": str(problem)}]
        log.seek(0)
        said = log.read()

    report = {"bar_ms": BAR_MS, "steps": entries}
    (args.out / "timings.json").write_text(json.dumps(report, indent=2) + "\n")
    for entry in entries:
        took = "" if entry["ms"] is None else f"{entry['ms']:.1f} ms"
        remark = entry.get("error") or ("over the bar" if entry["over_bar"] else "")
        print(f"{entry['step']:<16}{took:>10}  {remark}".rstrip())
    failed = [entry["step"] for entry in entries if "error" in entry]
    if failed:
        print(f"failed: {', '.join(failed)}\nthe display and the board said:\n{said}", file=sys.stderr)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
