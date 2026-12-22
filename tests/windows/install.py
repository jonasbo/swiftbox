"""Installs, updates and uninstalls the built app on Windows.

Usage: python install.py screenshot-folder
Run it from the repository after a release build, with vpk installed. It uses the real installation
and data folders, so it only runs where swiftbox was never used. Updates come from this computer.
"""

import functools
import http.server
import os
import subprocess
import sys
import tempfile
import threading
import time
import winreg
from pathlib import Path

from playwright.sync_api import sync_playwright

shots = Path(sys.argv[1]).resolve()
shots.mkdir(parents=True, exist_ok=True)
local = Path(os.environ["LOCALAPPDATA"])
root, data = local / "jonasbo.swiftbox", local / "swiftbox"
assert not root.exists() and not data.exists(), "swiftbox is already used on this computer"
exe = root / "current" / "swiftbox.exe"
# Not in target, which CI keeps between runs: vpk refuses a version that was packed before.
releases = Path(tempfile.mkdtemp(prefix="swiftbox-releases-"))


class Quiet(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *_):
        pass


server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(Quiet, directory=releases))
threading.Thread(target=server.serve_forever, daemon=True).start()
env = {**os.environ, "SWIFTBOX_DEBUG_PORT": "9334", "SWIFTBOX_FEED": f"http://127.0.0.1:{server.server_port}"}


def wait(what, check, seconds=60):
    end = time.time() + seconds
    while time.time() < end:
        if value := check():
            print("OK", what, flush=True)
            return value
        time.sleep(0.3)
    log = root / "velopack.log"
    print(log.read_text(errors="replace")[-6000:] if log.exists() else "no Velopack log")
    raise SystemExit(f"FAILED: {what}")


def pack(version):
    subprocess.run(["pwsh", "-NoProfile", "-File", "pack.ps1", "-Version", version, "-Output", releases], check=True)


def installed(version):
    file = root / "current" / "sq.version"
    return file.exists() and f"<version>{version}</version>" in file.read_text(encoding="utf-8-sig")


def processes():
    query = f"@(Get-Process swiftbox -ErrorAction Ignore | ? Path -eq '{exe}').Id"
    return subprocess.run(["powershell", "-NoProfile", "-Command", query], capture_output=True, text=True).stdout.split()


def downloaded(version):
    return any((root / "packages").glob(f"*{version}-full.nupkg"))


def startup_command():
    try:
        with winreg.OpenKey(winreg.HKEY_CURRENT_USER, r"Software\Microsoft\Windows\CurrentVersion\Run") as key:
            return winreg.QueryValueEx(key, "swiftbox")[0]
    except FileNotFoundError:
        return None


def connect(playwright):
    def attempt():
        try:
            browser = playwright.chromium.connect_over_cdp("http://127.0.0.1:9334")
            return next((p for c in browser.contexts for p in c.pages if "swiftbox" in p.url), None)
        except Exception:
            return None
    page = wait("page is running", attempt)
    page.set_default_timeout(20000)
    return page


pack("90.0.0")
subprocess.run([next(releases.glob("*Setup.exe")), "--silent"], check=True, timeout=120)
wait("the app is installed", lambda: installed("90.0.0") and exe.exists())
assert not data.exists(), "installing must not touch the data folder"

with sync_playwright() as playwright:
    pack("90.0.1")
    app = subprocess.Popen([exe], env=env)
    page = connect(playwright)
    page.locator("#menuButton").click()
    page.locator("#settingsItem").click()
    page.get_by_text("SwiftBox 90.0.0").wait_for()
    page.get_by_label("Start with Windows").click()
    wait("starting with Windows is registered", lambda: startup_command() == f'"{exe}" --tray')
    page.get_by_role("button", name="Done").click()
    page.locator("#update").wait_for(timeout=60000)
    page.screenshot(path=shots / "update.png")
    page.locator("#update").click()
    wait("the app closes for the update", lambda: app.poll() is not None)
    wait("the update is installed", lambda: installed("90.0.1"))
    wait("the new version opens", processes)
    page = connect(playwright)
    page.locator("#menuButton").click()
    page.locator("#settingsItem").click()
    page.get_by_text("SwiftBox 90.0.1").wait_for()
    assert page.get_by_label("Start with Windows").is_checked()
    print("OK starting with Windows survives the update", flush=True)
    subprocess.run(["taskkill", "/F", "/IM", "swiftbox.exe"], check=True)
    wait("the app has ended", lambda: not processes())

pack("90.0.2")
# Exactly what Windows runs at sign-in.
app = subprocess.Popen(startup_command(), env=env)
wait("the next update is downloaded", lambda: downloaded("90.0.2"))
assert subprocess.Popen(startup_command(), env=env).wait(20) == 0
time.sleep(3)
assert app.poll() is None and installed("90.0.1")
print("OK a second start leaves the running app alone", flush=True)
app.kill()
app.wait()
subprocess.Popen(startup_command(), env=env)
wait("the next start installs the update", lambda: installed("90.0.2"))
wait("the new version runs", processes)

assert (data / "mail.db").exists()
subprocess.run([root / "Update.exe", "--silent", "uninstall"], check=True, timeout=120)
wait("the app is uninstalled", lambda: not exe.exists() and not processes())
assert startup_command() is None
assert (data / "mail.db").exists()
print("OK uninstalling keeps the mail data and removes the startup entry")
