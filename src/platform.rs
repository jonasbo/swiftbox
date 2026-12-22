//! The few things that need Windows itself. Other systems get stand-ins, so the app can be
//! developed and tested there. They do not protect credentials, so accounts are refused.

#[cfg(windows)]
pub use win::*;

#[cfg(not(windows))]
pub use dev::*;

/// What Slint does not report about the window.
#[derive(Clone, Copy)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum WindowEvent {
    Minimized,
    /// The new size of its contents, in physical pixels.
    Resized {
        width: u32,
        height: u32,
        maximized: bool,
    },
}

#[cfg(windows)]
mod win {
    use super::WindowEvent;
    use crate::error::{Error, Result};
    use raw_window_handle::{
        DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawWindowHandle, Win32WindowHandle,
        WindowHandle,
    };
    use std::ptr::{null, null_mut};
    use windows_sys::{
        Win32::{
            Foundation::*,
            Security::{
                Authorization::ConvertSidToStringSidW, Cryptography::*, GetTokenInformation, TOKEN_QUERY,
                TOKEN_USER, TokenUser,
            },
            System::{Registry::*, RemoteDesktop::ProcessIdToSessionId, Threading::*},
            UI::{
                HiDpi::GetDpiForSystem,
                Input::KeyboardAndMouse::{GetFocus, SetFocus},
                Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
                WindowsAndMessaging::*,
            },
        },
        core::w,
    };

    pub const SECURE: bool = true;

    /// Encrypts for the current Windows user.
    pub fn protect(data: &[u8]) -> Result<Vec<u8>> {
        dpapi(data, |input, output| unsafe {
            CryptProtectData(input, null(), null(), null(), null(), CRYPTPROTECT_UI_FORBIDDEN, output)
        })
    }

    pub fn unprotect(data: &[u8]) -> Result<Vec<u8>> {
        dpapi(data, |input, output| unsafe {
            CryptUnprotectData(input, null_mut(), null(), null(), null(), CRYPTPROTECT_UI_FORBIDDEN, output)
        })
    }

    fn dpapi(
        data: &[u8],
        call: impl FnOnce(*const CRYPT_INTEGER_BLOB, *mut CRYPT_INTEGER_BLOB) -> i32,
    ) -> Result<Vec<u8>> {
        let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
        let mut output = CRYPT_INTEGER_BLOB { cbData: 0, pbData: null_mut() };
        if call(&input, &mut output) == 0 {
            return Err(Error::new("Windows could not protect or read the saved data."));
        }
        // SAFETY: on success the call returns a buffer of this length that we must free.
        unsafe {
            let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
            LocalFree(output.pbData.cast());
            Ok(bytes)
        }
    }

    /// Makes this the only running copy. Otherwise asks the running copy to show its window.
    /// `show` runs on its own thread whenever another copy is launched. A `quiet` copy just ends.
    pub fn single_instance(quiet: bool, show: impl Fn() + Send + 'static) -> bool {
        // SAFETY: plain handle calls. Both handles live as long as the process.
        unsafe {
            let event = CreateEventW(null(), 0, 0, w!("Local\\swiftbox.Show.v1"));
            let mutex = CreateMutexW(null(), 1, w!("Local\\swiftbox.Owner.v1"));
            if mutex.is_null() || GetLastError() == ERROR_ALREADY_EXISTS {
                if !quiet {
                    AllowSetForegroundWindow(ASFW_ANY);
                    SetEvent(event);
                }
                return false;
            }
            let event = event as usize;
            std::thread::spawn(move || {
                while WaitForSingleObject(event as HANDLE, INFINITE) == WAIT_OBJECT_0 {
                    show();
                }
            });
            true
        }
    }

    const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    /// Where Windows keeps the user's choices from Task Manager and Settings.
    const APPROVED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
    const NAME: &str = "swiftbox";

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    fn check(status: WIN32_ERROR) -> Result<()> {
        match status {
            ERROR_SUCCESS => Ok(()),
            _ => Err(Error::new("Windows did not save the setting.")),
        }
    }

    /// Writes text below HKEY_CURRENT_USER and creates the key if needed.
    pub fn set_registry(key: &str, name: &str, value: &str) -> Result<()> {
        let value = wide(value);
        let size = size_of_val(&value[..]) as u32;
        // SAFETY: all strings end with a zero and the size matches the buffer.
        check(unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                wide(key).as_ptr(),
                wide(name).as_ptr(),
                REG_SZ,
                value.as_ptr().cast(),
                size,
            )
        })
    }

    fn delete_registry(key: &str, name: &str) -> Result<()> {
        // SAFETY: both strings end with a zero.
        match unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, wide(key).as_ptr(), wide(name).as_ptr()) } {
            ERROR_FILE_NOT_FOUND => Ok(()),
            status => check(status),
        }
    }

    fn read_registry(key: &str, name: &str, kind: REG_ROUTINE_FLAGS) -> Option<Vec<u8>> {
        let mut data = vec![0u8; 4096];
        let mut size = data.len() as u32;
        // SAFETY: the strings end with a zero and the size matches the buffer.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                wide(key).as_ptr(),
                wide(name).as_ptr(),
                kind,
                null_mut(),
                data.as_mut_ptr().cast(),
                &mut size,
            )
        };
        data.truncate(size as usize);
        (status == ERROR_SUCCESS).then_some(data)
    }

    fn startup_command() -> Result<String> {
        let exe = std::env::current_exe().map_err(|e| Error::new(e.to_string()))?;
        Ok(format!("\"{}\" {}", exe.display(), crate::TRAY_ARGUMENT))
    }

    /// Whether the startup entry is for this exe and not for another copy.
    fn registered() -> bool {
        let Ok(command) = startup_command() else { return false };
        let expected: Vec<u8> = wide(&command).into_iter().flat_map(u16::to_le_bytes).collect();
        read_registry(RUN, NAME, RRF_RT_REG_SZ) == Some(expected)
    }

    /// Whether Windows starts this exe at sign-in. Also off if it was disabled in Task Manager.
    pub fn startup() -> bool {
        // The first byte is odd for disabled entries.
        let disabled = read_registry(APPROVED, NAME, RRF_RT_REG_BINARY)
            .is_some_and(|state| state.first().is_some_and(|b| b & 1 == 1));
        !disabled && registered()
    }

    pub fn set_startup(on: bool) -> Result<()> {
        if !on {
            return delete_registry(RUN, NAME);
        }
        set_registry(RUN, NAME, &startup_command()?)?;
        delete_registry(APPROVED, NAME)
    }

    /// Removes the entry when this copy is uninstalled.
    pub fn forget_startup() {
        if registered() {
            let _ = delete_registry(RUN, NAME);
            let _ = delete_registry(APPROVED, NAME);
        }
    }

    /// Whether the app can work from the notification area.
    pub const TRAY: bool = true;

    fn handle(window: &slint::Window) -> Option<HWND> {
        match window.window_handle().window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(handle) => Some(handle.hwnd.get() as HWND),
            _ => None,
        }
    }

    /// Reports events of the native window and returns its handle, or nothing if it does not
    /// exist yet. `report` must not wait for the main thread. Watching it again changes nothing.
    pub fn watch(window: &slint::Window, report: fn(WindowEvent)) -> Option<isize> {
        let window = handle(window)?;
        // SAFETY: the handle belongs to this thread, and the function pointer lives forever.
        unsafe { SetWindowSubclass(window, Some(watcher), 1, report as usize) };
        Some(window as isize)
    }

    unsafe extern "system" fn watcher(
        window: HWND,
        message: u32,
        w: WPARAM,
        l: LPARAM,
        id: usize,
        report: usize,
    ) -> LRESULT {
        // SAFETY: `watch` passed this function pointer, and Windows the rest.
        unsafe {
            let report: fn(WindowEvent) = std::mem::transmute(report);
            match message {
                WM_SIZE if w == SIZE_MINIMIZED as usize => report(WindowEvent::Minimized),
                WM_SIZE => report(WindowEvent::Resized {
                    width: l as u32 & 0xFFFF,
                    height: l as u32 >> 16,
                    maximized: w == SIZE_MAXIMIZED as usize,
                }),
                // The message is a window of its own. It would keep the keyboard after a click here.
                WM_LBUTTONDOWN | WM_RBUTTONDOWN if GetFocus() != window => {
                    SetFocus(window);
                }
                WM_NCDESTROY => {
                    RemoveWindowSubclass(window, Some(watcher), id);
                }
                _ => {}
            }
            DefSubclassProc(window, message, w, l)
        }
    }

    /// Puts a window in front of the others, also when it was minimized.
    pub fn bring_to_front(window: &slint::Window) {
        window.set_minimized(false);
        if let Some(window) = handle(window) {
            // SAFETY: Windows checks the handle.
            unsafe { SetForegroundWindow(window) };
        }
    }

    /// The size of the primary screen in pixels.
    pub fn screen_size() -> Option<(u32, u32)> {
        // SAFETY: only reads numbers, 0 on failure.
        let size = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        (size.0 > 0 && size.1 > 0).then_some((size.0 as u32, size.1 as u32))
    }

    /// Physical pixels per logical one on that screen.
    pub fn screen_scale() -> f32 {
        // SAFETY: only reads a number.
        unsafe { GetDpiForSystem() as f32 / 96.0 }
    }

    /// The pipe AWESOM-O 3000 listens on for this user and session.
    pub fn companion_pipe() -> Option<String> {
        // SAFETY: buffers are sized as documented and the SID string is copied before freeing.
        unsafe {
            let mut token = null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return None;
            }
            let mut buffer = [0u64; 32];
            let mut size = 0;
            let ok = GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                size_of_val(&buffer) as u32,
                &mut size,
            );
            CloseHandle(token);
            if ok == 0 {
                return None;
            }
            let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
            let mut text = null_mut();
            if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 {
                return None;
            }
            let length = (0..).take_while(|&i| *text.add(i) != 0).count();
            let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
            LocalFree(text.cast());
            let mut session = 0;
            if ProcessIdToSessionId(GetCurrentProcessId(), &mut session) == 0 {
                return None;
            }
            Some(format!(r"\\.\pipe\Awesomo3000.v1.{sid}.{session}"))
        }
    }

    pub async fn write_pipe(name: &str, data: &[u8]) -> std::io::Result<()> {
        use tokio::{io::AsyncWriteExt, net::windows::named_pipe::ClientOptions};
        const IDENTIFICATION: u32 = 0x10000;
        let mut pipe = ClientOptions::new().read(false).security_qos_flags(IDENTIFICATION).open(name)?;
        pipe.write_all(data).await?;
        pipe.flush().await
    }

    /// Lets file dialogs belong to the main window.
    pub struct Owner(std::num::NonZeroIsize);

    impl Owner {
        pub fn new(window: isize) -> Option<Self> {
            std::num::NonZeroIsize::new(window).map(Self)
        }
    }

    impl HasWindowHandle for Owner {
        fn window_handle(&self) -> std::result::Result<WindowHandle<'_>, HandleError> {
            // SAFETY: Windows checks the handle itself and rejects one that is gone.
            Ok(unsafe { WindowHandle::borrow_raw(Win32WindowHandle::new(self.0).into()) })
        }
    }

    impl HasDisplayHandle for Owner {
        fn display_handle(&self) -> std::result::Result<DisplayHandle<'_>, HandleError> {
            Ok(DisplayHandle::windows())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn protected_data_round_trips() {
            let secret = protect(b"secret").unwrap();
            assert!(!secret.windows(6).any(|w| w == b"secret"));
            assert_eq!(unprotect(&secret).unwrap(), b"secret");
            assert!(unprotect(b"junk").is_err());
        }

        #[tokio::test]
        async fn pipe_carries_the_signal() {
            use tokio::{io::AsyncReadExt, net::windows::named_pipe::ServerOptions};
            assert!(companion_pipe().unwrap().contains(".v1.S-1-"));
            let name = format!(r"\\.\pipe\swiftbox-test-{}", std::process::id());
            let mut server = ServerOptions::new().access_outbound(false).create(&name).unwrap();
            write_pipe(&name, b"hello").await.unwrap();
            server.connect().await.ok();
            let mut data = [0; 5];
            server.read_exact(&mut data).await.unwrap();
            assert_eq!(&data, b"hello");
        }
    }
}

#[cfg(not(windows))]
mod dev {
    use super::WindowEvent;
    use crate::error::Result;

    pub const TRAY: bool = false;

    pub fn watch(_window: &slint::Window, _report: fn(WindowEvent)) -> Option<isize> {
        Some(0)
    }
    pub fn bring_to_front(window: &slint::Window) {
        window.set_minimized(false);
    }
    pub fn screen_size() -> Option<(u32, u32)> {
        None
    }
    pub fn screen_scale() -> f32 {
        1.0
    }

    pub const SECURE: bool = false;

    pub fn protect(data: &[u8]) -> Result<Vec<u8>> {
        Ok(data.into())
    }
    pub fn unprotect(data: &[u8]) -> Result<Vec<u8>> {
        Ok(data.into())
    }
    pub fn startup() -> bool {
        false
    }
    pub fn set_startup(_on: bool) -> Result<()> {
        Err(crate::error::Error::new("It needs Windows."))
    }
    pub fn single_instance(_quiet: bool, _show: impl Fn() + Send + 'static) -> bool {
        true
    }
    pub fn companion_pipe() -> Option<String> {
        None
    }
    pub async fn write_pipe(_name: &str, _data: &[u8]) -> std::io::Result<()> {
        Ok(())
    }
}
