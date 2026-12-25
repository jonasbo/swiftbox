"""Drives the built exe on Windows: import from the original app, reader, theme, tray, startup, exit.

Usage: python drive.py swiftbox.exe screenshot-folder
Uses only made-up mail in a temporary folder. No account is contacted.
"""

import atexit
import ctypes
import ctypes.wintypes as wt
import hashlib
import json
import os
import sqlite3
import subprocess
import sys
import tempfile
import time
import winreg
from pathlib import Path

from PIL import ImageChops, ImageGrab
from playwright.sync_api import sync_playwright

exe, shots = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve()
shots.mkdir(parents=True, exist_ok=True)
user32 = ctypes.windll.user32
user32.SetProcessDPIAware()
last_error = None


class Blob(ctypes.Structure):
    _fields_ = [("size", wt.DWORD), ("data", ctypes.POINTER(ctypes.c_char))]


def protect(value):
    """Encrypts like the original app: JSON under Windows user protection."""
    raw = json.dumps(value).encode()
    source, target = Blob(len(raw), ctypes.create_string_buffer(raw, len(raw))), Blob()
    assert ctypes.windll.crypt32.CryptProtectData(
        ctypes.byref(source), None, None, None, None, 1, ctypes.byref(target))
    return ctypes.string_at(target.data, target.size)


def seed(file):
    file.parent.mkdir(parents=True)
    db = sqlite3.connect(file)
    db.executescript("""
        CREATE TABLE data (owner TEXT,k TEXT,v BLOB,PRIMARY KEY(owner,k));
        CREATE TABLE mail (owner TEXT,id TEXT,t INTEGER,addr TEXT,v BLOB,seen INTEGER DEFAULT 0,PRIMARY KEY(owner,id));
    """)
    account = {"Key": "k", "Email": "me@example.com", "Google": False, "Client": "x", "Secret": "",
               "Demo": False, "PersonalOnly": True, "Imap": False}
    rule = {"Key": "*|ads@example.org", "Address": "ads@example.org", "Scope": "*", "Count": 7}
    html = ("<h1>Hello</h1><script>document.title='bad'</script><p>Read <a href='https://example.org/page'>the page</a>.</p>"
            "<img alt=dot src='cid:dot'><img alt=far src='https://example.org/x.png' onerror='alert(1)'>")
    preview = {"Text": html, "Html": True, "Partial": False,
               "Files": [{"Id": "A", "Name": "report.pdf", "Size": 2048, "Encoding": "", "Cid": None, "Type": "application/pdf"}]}
    for owner, key, value in [("accounts", "k", account), ("rules", rule["Key"], rule), ("k", "preview/1", preview),
                              ("settings", "badgeColor", 0xC50F1F), ("settings", "theme", 1)]:
        db.execute("INSERT INTO data VALUES(?,?,?)", (owner, key, protect(value)))
    now = int(time.time() * 1000)
    for i, (name, spam) in enumerate([("Mira Chen", False), ("Prize Desk", True)], 1):
        mail = {"Owner": "k", "Id": str(i), "Name": name, "Address": f"a{i}@example.org",
                "Subject": f"Subject {i}", "Time": now - i * 60000, "Spam": spam}
        db.execute("INSERT INTO mail VALUES('k',?,?,?,?,0)", (str(i), mail["Time"], mail["Address"], json.dumps(mail).encode()))
    db.commit()
    db.close()


def wait(what, check, seconds=20):
    end = time.time() + seconds
    while time.time() < end:
        if value := check():
            print("OK", what, flush=True)
            return value
        time.sleep(0.2)
    diagnose()
    raise SystemExit(f"FAILED: {what}")


def texts(window):
    found = []

    @ctypes.WINFUNCTYPE(wt.BOOL, wt.HWND, wt.LPARAM)
    def visit(child, _):
        text = ctypes.create_unicode_buffer(500)
        user32.GetWindowTextW(child, text, 500)
        found.append(text.value)
        return True

    user32.EnumChildWindows(window, visit, 0)
    return found


def diagnose():
    for window in windows_of(app.pid):
        print("Window texts:", texts(window))
    print("App exit code:", app.poll(), "windows:", windows_of(app.pid), "last error:", last_error)
    subprocess.run(["powershell", "-NoProfile", "-Command",
                    "Get-CimInstance Win32_Process -Filter \"name='msedgewebview2.exe'\" | % CommandLine"])
    ImageGrab.grab(all_screens=True).save(shots / "failure.png")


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


def on_screen(window):
    cloaked = wt.DWORD()
    ctypes.windll.dwmapi.DwmGetWindowAttribute(window, 14, ctypes.byref(cloaked), 4)
    return user32.IsWindowVisible(window) and not cloaked.value


def picture(window):
    # Leave out the title bar, which Windows animates by itself.
    area = wt.RECT()
    user32.GetClientRect(window, ctypes.byref(area))
    corner = wt.POINT(0, 0)
    user32.ClientToScreen(window, ctypes.byref(corner))
    return ImageGrab.grab((corner.x, corner.y, corner.x + area.right, corner.y + area.bottom)).convert("L")


def check_first_frame(pid):
    """The first thing on screen must already be the finished mailbox."""
    end = time.time() + 20
    while not (window := next(filter(on_screen, windows_of(pid)), None)):
        assert time.time() < end, "no window appeared"
        time.sleep(0.005)
    # Windows fades new windows in, which takes a moment.
    time.sleep(0.25)
    first = picture(window)
    time.sleep(3)
    last = picture(window)
    first.save(shots / "first-frame.png")
    last.save(shots / "last-frame.png")
    changed = 1.0
    if first.size == last.size:
        histogram = ImageChops.difference(first, last).histogram()
        changed = sum(histogram[25:]) / sum(histogram)
    drawn = 1 - max(last.histogram()) / (last.width * last.height)
    print(f"First frame differs from the finished window in {changed:.2%} of pixels, {drawn:.2%} drawn", flush=True)
    assert drawn > 0.01, "the finished window is empty"
    assert changed < 0.005, "the window appeared before it was ready"


def browser_processes(folder):
    query = f"@(Get-CimInstance Win32_Process -Filter \"name='msedgewebview2.exe'\" | ? CommandLine -like '*{folder.name}*').Count"
    return int(subprocess.run(["powershell", "-NoProfile", "-Command", query], capture_output=True, text=True).stdout)


def tray_numbers():
    """The numbers under which Windows remembers tray icons of the exe, one entry in Settings each."""
    found = []
    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, r"Control Panel\NotifyIconSettings") as icons:
            for i in range(winreg.QueryInfoKey(icons)[0]):
                with winreg.OpenKey(icons, winreg.EnumKey(icons, i)) as icon:
                    try:
                        if winreg.QueryValueEx(icon, "ExecutablePath")[0].lower().endswith(exe.name.lower()):
                            found.append(winreg.QueryValueEx(icon, "UID")[0])
                    except FileNotFoundError:
                        pass
    except FileNotFoundError:
        pass
    return found


class IconIdentifier(ctypes.Structure):
    _fields_ = [("size", wt.DWORD), ("window", wt.HWND), ("number", wt.UINT), ("guid", ctypes.c_byte * 16)]


def tray_icon(pid):
    """The window behind the tray icon of the process, if Windows knows its icon as number 1."""
    window = None
    while window := user32.FindWindowExW(None, wt.HWND(window), "tray_icon_app", None):
        owner = wt.DWORD()
        user32.GetWindowThreadProcessId(wt.HWND(window), ctypes.byref(owner))
        if owner.value == pid:
            icon = IconIdentifier(ctypes.sizeof(IconIdentifier), window, 1)
            result = ctypes.windll.shell32.Shell_NotifyIconGetRect(ctypes.byref(icon), ctypes.byref(wt.RECT()))
            return window if result >= 0 else None


def memory(pid):
    query = f"(Get-Process -Id {pid}).PrivateMemorySize64"
    return int(subprocess.run(["powershell", "-NoProfile", "-Command", query], capture_output=True, text=True).stdout) >> 20


local = Path(tempfile.mkdtemp(prefix="swiftbox-drive-"))
old = local / "Letterbox" / "mail.db"
seed(old)
before = hashlib.sha256(old.read_bytes()).digest()
env = {**os.environ, "LOCALAPPDATA": str(local), "SWIFTBOX_DEBUG_PORT": "9333"}
started = time.time()
app = subprocess.Popen([exe], env=env)


RUN = r"Software\Microsoft\Windows\CurrentVersion\Run"


def startup_command():
    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, RUN) as key:
            return winreg.QueryValueEx(key, "swiftbox")[0]
    except FileNotFoundError:
        return None


def restore_startup(command):
    # A fresh Windows user may not have the key yet.
    with winreg.CreateKeyEx(winreg.HKEY_CURRENT_USER, RUN, access=winreg.KEY_SET_VALUE) as key:
        if command:
            winreg.SetValueEx(key, "swiftbox", 0, winreg.REG_SZ, command)
        elif startup_command():
            winreg.DeleteValue(key, "swiftbox")


# A real installation on this computer keeps its choice.
atexit.register(restore_startup, startup_command())
restore_startup(None)


def connect(playwright):
    def attempt():
        try:
            browser = playwright.chromium.connect_over_cdp("http://127.0.0.1:9333")
            return next((p for c in browser.contexts for p in c.pages if "swiftbox" in p.url), None)
        except Exception as e:
            global last_error
            last_error = e
            return None
    page = wait("page is running", attempt, 40)
    page.set_default_timeout(10000)
    # Playwright pretends a light system otherwise.
    page.emulate_media(color_scheme="null")
    return page


with sync_playwright() as playwright:
    page = connect(playwright)
    page.get_by_text("were copied to SwiftBox").wait_for()
    page.screenshot(path=shots / "1-import.png")
    page.get_by_role("button", name="Close").click()
    wait("mail was imported", lambda: page.locator(".row").count() == 2)
    assert page.locator(".row .spam").count() == 1
    assert page.evaluate("getComputedStyle(document.documentElement).getPropertyValue('--badge')") == "#c50f1f"
    assert page.locator(".row .badge:not(.spam)").count() == 0
    colors = page.locator(".row").first.evaluate("row => ['.title', '.name'].map(s => getComputedStyle(row.querySelector(s)).color)")
    assert colors[0] != colors[1], colors
    print("OK unread titles are colored", flush=True)

    page.locator(".row", has_text="Mira").click()
    reader = page.frame_locator("#frame")
    reader.get_by_role("heading", name="Hello").wait_for()
    assert reader.locator("img, script").count() == 0
    print("OK message is shown without images", flush=True)
    page.locator("#files").click()
    page.get_by_text("report.pdf  ·  2 KB").wait_for()
    page.keyboard.press("Escape")
    page.screenshot(path=shots / "2-reader.png")
    reader.get_by_text("the page").click()
    page.get_by_text("Open in browser?").wait_for()
    page.get_by_text("https://example.org/page").wait_for()
    page.get_by_role("button", name="Cancel").click()
    print("OK links ask first", flush=True)
    page.locator("#images").click()
    wait("images load on request", lambda: reader.locator("img").count() == 2)
    assert reader.locator("img[alt=far]").get_attribute("src") == "https://example.org/x.png"
    assert reader.locator("img[alt=dot]").get_attribute("src") is None
    assert page.evaluate("document.title") == "SwiftBox"
    # There is no sign-in, so the read flag cannot be sent and must come back.
    wait("failed read change is rolled back", lambda: page.locator(".row.unread").count() == 2)

    page.keyboard.press("Control+f")
    page.keyboard.type("PRIZE 2")
    wait("search narrows the list", lambda: page.locator(".row").count() == 1)
    page.screenshot(path=shots / "3-search.png")
    page.keyboard.press("Escape")
    wait("the whole list is back", lambda: page.locator(".row").count() == 2)
    page.locator(".row", has_text="Prize").get_by_title("Move to trash").click()
    wait("deleting shows at once", lambda: page.locator(".row").count() == 1)
    page.screenshot(path=shots / "4-undo.png")
    page.locator("#undoButton").click()
    wait("undo brings it back", lambda: page.locator(".row").count() == 2)

    page.locator("#menuButton").click()
    page.locator("#settingsItem").click()
    page.locator("select").select_option("Dark")
    wait("dark theme", lambda: page.evaluate("matchMedia('(prefers-color-scheme: dark)').matches"))
    startup = page.get_by_label("Start with Windows")
    assert not startup.is_checked()
    assert page.get_by_label("Windows notification").is_checked()
    startup.click()
    wait("starting with Windows is registered", lambda: startup_command() == f'"{exe}" --tray')
    page.screenshot(path=shots / "5-settings.png")
    page.get_by_role("button", name="Done").click()
    page.locator("#menuButton").click()
    page.locator("#cleanupItem").click()
    page.get_by_text("7 removed").wait_for()
    page.get_by_text("This address only").wait_for()
    page.screenshot(path=shots / "6-cleanup.png")
    page.get_by_role("button", name="Close").click()
    page.locator("#menuButton").click()
    page.locator("#inboxItem").click()
    page.locator(".entries .entry", has_text="example.org").click()
    page.get_by_role("button", name="Trash 2 messages").click()
    page.get_by_text("Trash at least 2 messages?").wait_for()
    page.screenshot(path=shots / "7-inbox.png")
    page.get_by_role("button", name="Move to trash", exact=True).last.click()
    # There is no sign-in, so nothing can move and the mail must come back.
    page.get_by_text("Moved 0 messages to trash").wait_for()
    wait("failed cleanup is rolled back", lambda: page.locator(".row").count() == 2)
    page.get_by_role("button", name="Close").click()
    print("Memory with window:", memory(app.pid), "MB, plus the browser", flush=True)

    window = wait("window is visible", lambda: windows_of(app.pid))[0]
    user32.ShowWindow(window, 6)
    wait("minimizing closes the window", lambda: not windows_of(app.pid))
    wait("the browser processes end", lambda: browser_processes(local) == 0)
    assert app.poll() is None
    icon = wait("the tray icon is there", lambda: tray_icon(app.pid))
    print("Memory in tray:", memory(app.pid), "MB", flush=True)

    second = subprocess.Popen([exe], env=env)
    check_first_frame(app.pid)
    assert second.wait(10) == 0
    window = wait("launching again reopens the window", lambda: windows_of(app.pid))[0]
    page = connect(playwright)
    wait("mail is back", lambda: page.locator(".row").count() == 2)
    page.screenshot(path=shots / "8-reopened.png")

    assert icon, "no tray icon"
    user32.ShowWindow(window, 6)
    wait("minimizing again closes the window", lambda: not windows_of(app.pid))
    wait("the same tray icon is back", lambda: tray_icon(app.pid) == icon)
    assert subprocess.Popen([exe], env=env).wait(10) == 0
    window = wait("the window opens once more", lambda: windows_of(app.pid))[0]
    connect(playwright)
    user32.PostMessageW(window, 0x10, 0, 0)
    assert app.wait(20) == 0
    print("OK closing the window exits", flush=True)

    app = subprocess.Popen(startup_command(), env=env)
    time.sleep(5)
    assert app.poll() is None and not windows_of(app.pid) and browser_processes(local) == 0
    assert subprocess.Popen(startup_command(), env=env).wait(10) == 0
    time.sleep(1)
    assert not windows_of(app.pid)
    print("OK Windows starts it in the tray, without a window", flush=True)
    wait("the tray icon has the same number", lambda: tray_icon(app.pid))
    print("Tray icon numbers Windows remembers:", tray_numbers(), flush=True)
    assert len(tray_numbers()) <= 1, "Windows sees more than one tray icon"
    assert subprocess.Popen([exe], env=env).wait(10) == 0
    window = wait("launching opens the window from the tray", lambda: windows_of(app.pid))[0]
    page = connect(playwright)
    wait("mail is listed", lambda: page.locator(".row").count() == 2)
    page.locator("#menuButton").click()
    page.locator("#settingsItem").click()
    startup = page.get_by_label("Start with Windows")
    assert startup.is_checked()
    startup.click()
    wait("starting with Windows is removed", lambda: startup_command() is None)
    page.get_by_role("button", name="Done").click()
    user32.PostMessageW(window, 0x10, 0, 0)
    assert app.wait(20) == 0

assert hashlib.sha256(old.read_bytes()).digest() == before
print("OK the original database is unchanged")
