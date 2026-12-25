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

from PIL import ImageChops, ImageGrab, ImageStat
from playwright.sync_api import sync_playwright
from pywinauto import mouse

from window import Window, browser_processes, click_tray, message_page, press, tray_window, user32, windows_of

exe, shots = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve()
shots.mkdir(parents=True, exist_ok=True)
PORT = 9333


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


def diagnose():
    print("App exit code:", app.poll(), "windows:", windows_of(app.pid), "message:", window.message())
    window.describe()
    subprocess.run(["powershell", "-NoProfile", "-Command",
                    "Get-CimInstance Win32_Process -Filter \"name='msedgewebview2.exe'\" | % CommandLine"])
    ImageGrab.grab(all_screens=True).save(shots / "failure.png")


def on_screen(window):
    cloaked = wt.DWORD()
    ctypes.windll.dwmapi.DwmGetWindowAttribute(window, 14, ctypes.byref(cloaked), 4)
    return user32.IsWindowVisible(window) and not cloaked.value


def check_first_frame(pid):
    """The first thing on screen must already be the finished mailbox."""
    end = time.time() + 20
    while not next(filter(on_screen, windows_of(pid)), None):
        assert time.time() < end, "no window appeared"
        time.sleep(0.005)
    # Windows fades new windows in, which takes a moment.
    time.sleep(0.25)
    first = window.picture().convert("L")
    time.sleep(3)
    last = window.picture().convert("L")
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


def memory(pid):
    query = f"(Get-Process -Id {pid}).PrivateMemorySize64"
    return int(subprocess.run(["powershell", "-NoProfile", "-Command", query], capture_output=True, text=True).stdout) >> 20


local = Path(tempfile.mkdtemp(prefix="swiftbox-drive-"))
old = local / "Letterbox" / "mail.db"
seed(old)
before = hashlib.sha256(old.read_bytes()).digest()
env = {**os.environ, "LOCALAPPDATA": str(local), "SWIFTBOX_DEBUG_PORT": str(PORT)}
app = subprocess.Popen([exe], env=env)
window = Window(app.pid)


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


def red(picture):
    """How much of it has the color of unread mail."""
    red, green, blue = picture.convert("RGB").split()
    others = ImageChops.lighter(green, blue)
    return sum(ImageChops.subtract(red, others).histogram()[80:])


def row_picture(part):
    box = next(e[2] for e in window.all("ListItem") if part in e[1])
    return ImageGrab.grab((box.left, box.top, box.right, box.bottom))


def shot(name):
    window.picture().save(shots / f"{name}.png")


with sync_playwright() as playwright:
    wait("the import is announced", lambda: window.text("were copied to SwiftBox"), 40)
    shot("1-import")
    window.click("Close")
    wait("mail was imported", lambda: len(window.rows()) == 2)
    assert [r.endswith(", spam") for r in window.rows()] == [False, True], window.rows()
    assert all(r.startswith("Unread, ") for r in window.rows()), window.rows()
    wait("unread titles are colored", lambda: red(row_picture("Mira")) > 30)
    assert not window.message()

    window.click("Unread, Mira Chen")
    page = wait("the message opens", lambda: message_page(playwright, PORT), 40)
    page.get_by_role("heading", name="Hello").wait_for()
    assert page.locator("img, script").count() == 0
    print("OK message is shown without images", flush=True)
    place = wait("the message is in the window", window.message)
    left, top, right, bottom = window.area()
    assert left + 300 < place[0] < place[2] <= right and top + 150 < place[1] < place[3] <= bottom, place
    assert window.find("Save attachment report.pdf  ·  2 KB")
    shot("2-reader")
    page.get_by_text("the page").click(no_wait_after=True)
    wait("links ask first", lambda: window.text("https://example.org/page"))
    assert not window.message(), "the message covers the question"
    shot("3-link")
    window.click("Cancel")
    wait("the message is back", window.message)
    window.click("Load images")
    wait("images load on request", lambda: page.locator("img").count() == 2)
    assert page.locator("img[alt=far]").get_attribute("src") == "https://example.org/x.png"
    assert page.locator("img[alt=dot]").get_attribute("src") is None
    # There is no sign-in, so the read flag cannot be sent and must come back.
    wait("failed read change is rolled back", lambda: sum(r.startswith("Unread") for r in window.rows()) == 2)

    # The browser has the keyboard after a click in the message. The list must get it back.
    mouse.click(coords=((place[0] + place[2]) // 2, place[3] - 20))
    window.click("Unread, Mira Chen")
    press("{DOWN}")
    wait("the arrow keys move through the list", lambda: window.text("a2@example.org"))
    press("^f")
    press("PRIZE 2")
    wait("search narrows the list", lambda: len(window.rows()) == 1)
    shot("4-search")
    press("{ESC}")
    wait("the whole list is back", lambda: len(window.rows()) == 2)
    window.click("Move to trash: Subject 2")
    wait("deleting shows at once", lambda: len(window.rows()) == 1)
    shot("5-undo")
    window.click("Undo")
    wait("undo brings it back", lambda: len(window.rows()) == 2)

    window.click("Settings")
    assert not window.message(), "the message covers the settings"
    bright = ImageStat.Stat(window.picture().convert("L")).mean[0]
    window.click("Dark")
    wait("dark theme", lambda: ImageStat.Stat(window.picture().convert("L")).mean[0] < 60 < bright)
    assert not window.checked("Start with Windows")
    assert window.checked("Show a Windows notification")
    window.click("Start with Windows")
    wait("starting with Windows is registered", lambda: startup_command() == f'"{exe}" --tray')
    wait("the checkbox follows", lambda: window.checked("Start with Windows"))
    shot("6-settings")
    window.click("Auto trash")
    wait("rules are listed", lambda: window.text("7 removed") and window.text("This address only"))
    shot("7-rules")
    window.click("Clean up")
    window.click("example.org", "CheckBox")
    window.click("Trash 2 messages")
    wait("cleaning up asks first", lambda: window.text("Trash at least 2 messages?"))
    shot("8-clean")
    window.click("Move to trash")
    # There is no sign-in, so nothing can move and the mail must come back.
    wait("the result is shown", lambda: window.text("Moved 0 messages to trash"))
    window.click("Mail")
    wait("failed cleanup is rolled back", lambda: len(window.rows()) == 2)
    window.click("Unread, Mira Chen")
    wait("the message is visible again", window.message)
    wait("the message is dark too", lambda: ImageStat.Stat(ImageGrab.grab(window.message()).convert("L")).mean[0] < 60)
    shot("9-dark")
    print("Memory with window:", memory(app.pid), "MB, plus the browser", flush=True)

    user32.ShowWindow(window.handle, 6)
    wait("minimizing closes the window", lambda: not windows_of(app.pid))
    wait("the browser processes end", lambda: browser_processes(local) == 0)
    assert app.poll() is None
    wait("the icon is in the notification area", lambda: tray_window(app.pid))
    print("Memory in tray:", memory(app.pid), "MB", flush=True)

    second = subprocess.Popen([exe], env=env)
    check_first_frame(app.pid)
    assert second.wait(10) == 0
    wait("launching again reopens the window", lambda: windows_of(app.pid))
    wait("mail is back", lambda: len(window.rows()) == 2)
    window.click("Unread, Mira Chen")
    wait("messages open in the new window", lambda: message_page(playwright, PORT) and window.message())
    shot("10-reopened")

    user32.ShowWindow(window.handle, 6)
    wait("minimizing again closes the window", lambda: not windows_of(app.pid))
    # tray_window only finds an icon with number 1.
    wait("the icon is back with the same number", lambda: tray_window(app.pid))
    assert subprocess.Popen([exe], env=env).wait(10) == 0
    wait("the window opens once more", lambda: windows_of(app.pid))
    user32.PostMessageW(window.handle, 0x10, 0, 0)
    assert app.wait(20) == 0
    print("OK closing the window exits", flush=True)

app = subprocess.Popen(startup_command(), env=env)
window = Window(app.pid)
time.sleep(5)
assert app.poll() is None and not windows_of(app.pid) and browser_processes(local) == 0
assert subprocess.Popen(startup_command(), env=env).wait(10) == 0
time.sleep(1)
assert not windows_of(app.pid) and tray_window(app.pid)
print("OK Windows starts it in the tray, without a window", flush=True)
print("Tray icon numbers Windows remembers:", tray_numbers(), flush=True)
assert len(tray_numbers()) <= 1, "Windows sees more than one tray icon"
click_tray(tray_window(app.pid))
wait("clicking the icon opens the window", lambda: windows_of(app.pid))
wait("the icon goes away", lambda: not tray_window(app.pid))
wait("mail is listed", lambda: len(window.rows()) == 2)
window.click("Settings")
wait("the choice is kept", lambda: window.checked("Start with Windows"))
window.click("Start with Windows")
wait("starting with Windows is removed", lambda: startup_command() is None)
user32.PostMessageW(window.handle, 0x10, 0, 0)
assert app.wait(20) == 0

assert hashlib.sha256(old.read_bytes()).digest() == before
print("OK the original database is unchanged")
