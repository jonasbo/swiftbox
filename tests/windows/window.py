"""Finds and operates the controls of the SwiftBox window, the way a screen reader and a mouse do."""

import ctypes
import ctypes.wintypes as wt
import subprocess
import time

from PIL import ImageGrab
from _ctypes import COMError
from pywinauto import mouse
from pywinauto.keyboard import send_keys
from pywinauto.uia_element_info import UIAElementInfo

user32 = ctypes.windll.user32
user32.FindWindowExW.argtypes = wt.HWND, wt.HWND, wt.LPCWSTR, wt.LPCWSTR
user32.FindWindowExW.restype = wt.HWND
user32.SetProcessDPIAware()
CONTROLS = "Button", "CheckBox", "ListItem", "Edit"


def windows_of(pid):
    found = []

    @ctypes.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)
    def visit(window, _):
        owner = wt.DWORD()
        user32.GetWindowThreadProcessId(window, ctypes.byref(owner))
        title = ctypes.create_unicode_buffer(64)
        user32.GetWindowTextW(window, title, 64)
        if owner.value == pid and title.value == "SwiftBox" and user32.IsWindowVisible(window):
            found.append(window)
        return True

    user32.EnumWindows(visit, 0)
    return found


def tray_window(pid):
    """The hidden window behind the icon in the notification area, once Windows shows that icon."""

    class Icon(ctypes.Structure):
        _fields_ = [("size", wt.DWORD), ("window", wt.HWND), ("id", wt.UINT), ("guid", ctypes.c_byte * 16)]

    window, owner = None, wt.DWORD()
    while window := user32.FindWindowExW(None, window, "SlintSystemTrayWindow", None):
        user32.GetWindowThreadProcessId(window, ctypes.byref(owner))
        icon = Icon(ctypes.sizeof(Icon), window, 1)
        if owner.value == pid and ctypes.windll.shell32.Shell_NotifyIconGetRect(ctypes.byref(icon), ctypes.byref(wt.RECT())) == 0:
            return window
    return None


def click_tray(window):
    """What Windows sends for a click on the icon, which may be hidden behind the arrow."""
    user32.PostMessageW(window, 0x8001, 1, 0x202)


def browser_processes(folder):
    query = f"@(Get-CimInstance Win32_Process -Filter \"name='msedgewebview2.exe'\" | ? CommandLine -like '*{folder.name}*').Count"
    return int(subprocess.run(["powershell", "-NoProfile", "-Command", query], capture_output=True, text=True).stdout)


class Window:
    """The visible window of a process. Names match by their start."""

    def __init__(self, pid):
        self.pid = pid

    @property
    def handle(self):
        found = windows_of(self.pid)
        return found[0] if found else None

    def all(self, *kinds):
        """Everything of these kinds as (kind, name, rectangle, element), without the title bar."""
        found, top = [], self.area()[1]
        try:
            root = UIAElementInfo(self.handle) if self.handle else None
            for kind in kinds if root else ():
                for e in root.descendants(control_type=kind):
                    if e.rectangle.bottom > top:
                        found.append((kind, e.name or "", e.rectangle, e))
        except COMError:
            # Something went away while looking.
            return []
        return found

    def find(self, name, *kinds):
        return next((e for e in self.all(*(kinds or CONTROLS)) if e[1].startswith(name)), None)

    def text(self, part):
        """Text anywhere in the window that contains this."""
        return next((e[1] for e in self.all("Text") if part in e[1]), None)

    def rows(self):
        """The names of the listed messages."""
        return [e[1] for e in self.all("ListItem")]

    def checked(self, name):
        element = self.find(name, "CheckBox")[3].element
        # UIA_ToggleToggleStatePropertyId
        return element.GetCurrentPropertyValue(30086) == 1

    def area(self):
        area, corner = wt.RECT(), wt.POINT(0, 0)
        user32.GetClientRect(self.handle, ctypes.byref(area))
        user32.ClientToScreen(self.handle, ctypes.byref(corner))
        return corner.x, corner.y, corner.x + area.right, corner.y + area.bottom

    def picture(self):
        """Its contents, without the title bar, which Windows animates by itself."""
        return ImageGrab.grab(self.area())

    def click(self, name, *kinds, seconds=20):
        """Clicks with the mouse once the control is there and enabled, scrolling to it if needed."""
        end = time.time() + seconds
        while time.time() < end:
            found = self.find(name, *kinds)
            if found and found[3].enabled:
                box = found[2]
                x, y = (box.left + box.right) // 2, (box.top + box.bottom) // 2
                left, top, right, bottom = self.area()
                if top + 60 < y < bottom - 4 or found[0] != "CheckBox" and top < y < bottom:
                    mouse.move((x, y))
                    time.sleep(0.1)
                    mouse.click(coords=(x, y))
                    time.sleep(0.2)
                    return
                mouse.scroll(((left + right) // 2, (top + bottom) // 2), -2 if y >= bottom - 4 else 2)
            time.sleep(0.2)
        self.describe(); __import__("__main__").__dict__.get("diagnose", lambda: 0)()
        raise SystemExit(f"FAILED: nothing to click named {name}")

    def message(self):
        """Where the web view with the open message is, or nothing while it is hidden."""
        found = []

        @ctypes.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)
        def visit(child, _):
            name = ctypes.create_unicode_buffer(64)
            user32.GetClassNameW(child, name, 64)
            if name.value.startswith("Chrome_WidgetWin") and user32.IsWindowVisible(child):
                box = wt.RECT()
                user32.GetWindowRect(child, ctypes.byref(box))
                if box.right > box.left and box.bottom > box.top:
                    found.append((box.left, box.top, box.right, box.bottom))
            return True

        if self.handle:
            user32.EnumChildWindows(self.handle, visit, 0)
        return found[0] if found else None

    def describe(self):
        for kind, name, box, element in self.all(*CONTROLS, "Text"):
            print(" ", kind, repr(name), (box.left, box.top, box.right, box.bottom), "" if element.enabled else "disabled")


def press(keys):
    send_keys(keys, with_spaces=True, pause=0.03)
    time.sleep(0.2)


def message_page(playwright, port):
    """The page of the open message, through the browser's debugging port."""
    try:
        browser = playwright.chromium.connect_over_cdp(f"http://127.0.0.1:{port}")
    except Exception:
        return None
    page = next((p for c in browser.contexts for p in c.pages if "swiftbox.localhost/reader" in p.url), None)
    if page:
        page.set_default_timeout(10000)
        # Playwright pretends a light system otherwise.
        page.emulate_media(color_scheme="null")
    return page
