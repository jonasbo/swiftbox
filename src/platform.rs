//! The few things that need Windows itself. Other systems get stand-ins, so the app can be
//! developed and tested there. They do not protect credentials, so accounts are refused.

#[cfg(windows)]
pub use win::*;

#[cfg(not(windows))]
pub use dev::*;

#[cfg(windows)]
mod win {
    use crate::error::{Error, Result};
    use raw_window_handle::{
        DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, Win32WindowHandle, WindowHandle,
    };
    use std::ptr::{null, null_mut};
    use windows_sys::{
        Win32::{
            Foundation::*,
            Graphics::Dwm::{DWMWA_CLOAK, DwmSetWindowAttribute},
            Security::{
                Authorization::ConvertSidToStringSidW, Cryptography::*, GetTokenInformation, TOKEN_QUERY,
                TOKEN_USER, TokenUser,
            },
            System::{RemoteDesktop::ProcessIdToSessionId, Threading::*},
            UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow},
        },
        core::{BOOL, w},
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
    /// `show` runs on its own thread whenever another copy is launched.
    pub fn single_instance(show: impl Fn() + Send + 'static) -> bool {
        // SAFETY: plain handle calls. Both handles live as long as the process.
        unsafe {
            let event = CreateEventW(null(), 0, 0, w!("Local\\swiftbox.Show.v1"));
            let mutex = CreateMutexW(null(), 1, w!("Local\\swiftbox.Owner.v1"));
            if mutex.is_null() || GetLastError() == ERROR_ALREADY_EXISTS {
                AllowSetForegroundWindow(ASFW_ANY);
                SetEvent(event);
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

    /// Keeps a window off the screen while it already draws as if it were visible.
    pub fn cloak(window: isize, cloaked: bool) {
        let value: BOOL = cloaked.into();
        // SAFETY: Windows checks the handle and reads four bytes.
        unsafe { DwmSetWindowAttribute(window as HWND, DWMWA_CLOAK as u32, (&raw const value).cast(), 4) };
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
    use crate::error::Result;

    pub const SECURE: bool = false;

    pub fn protect(data: &[u8]) -> Result<Vec<u8>> {
        Ok(data.into())
    }
    pub fn unprotect(data: &[u8]) -> Result<Vec<u8>> {
        Ok(data.into())
    }
    pub fn single_instance(_show: impl Fn() + Send + 'static) -> bool {
        true
    }
    pub fn companion_pipe() -> Option<String> {
        None
    }
    pub async fn write_pipe(_name: &str, _data: &[u8]) -> std::io::Result<()> {
        Ok(())
    }
}
