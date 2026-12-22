//! Installation and updates with Velopack. Does nothing for an exe that was not installed.
//!
//! The installation has a folder of its own, which is replaced by updates and deleted by the
//! uninstaller. Mail data must never live there.

/// Where installed copies look for updates: the files of the newest GitHub release. Any web
/// folder with the files that vpk makes works too.
#[cfg_attr(not(windows), allow(dead_code))]
const FEED: &str = "https://github.com/jonasbo/swiftbox/releases/latest/download";

#[cfg(windows)]
pub use win::{apply, begin, install, version, watch};

#[cfg(windows)]
mod win {
    use std::{sync::OnceLock, thread, time::Duration};
    use velopack::{
        Error, UpdateCheck, UpdateManager, VelopackApp,
        sources::{HttpSource, NoneSource},
    };

    const INTERVAL: Duration = Duration::from_secs(4 * 60 * 60);

    /// Must run before anything else. The installer and uninstaller start the exe for a moment,
    /// and then this does not return. Tells whether an update was just installed or tried.
    pub fn begin() -> bool {
        let mut restarted = false;
        VelopackApp::build()
            // Would stop a copy that is already running. See `apply`.
            .set_auto_apply_on_startup(false)
            .on_restarted(|_| restarted = true)
            .on_before_uninstall_fast_callback(|_| crate::platform::forget_startup())
            .run();
        restarted
    }

    fn local() -> Result<UpdateManager, Error> {
        UpdateManager::new(NoneSource {}, None, None)
    }

    pub fn version() -> &'static str {
        static VERSION: OnceLock<String> = OnceLock::new();
        VERSION.get_or_init(|| {
            local().map_or(env!("CARGO_PKG_VERSION").into(), |m| m.get_current_version_as_string())
        })
    }

    /// Installs an update from an earlier run. If true, this process must end now, and the new
    /// version starts with the same arguments.
    pub fn apply(quiet: bool) -> bool {
        start(quiet, std::env::args().skip(1).collect()).is_ok_and(|started| started)
    }

    /// Installs the downloaded update once this process has ended, and starts swiftbox again.
    pub fn install() -> Result<(), String> {
        match start(false, Vec::new()) {
            Ok(true) => Ok(()),
            Ok(false) => Err("The update is no longer there. SwiftBox will download it again.".into()),
            Err(e) => Err(format!("The update could not be installed.\n\n{e}")),
        }
    }

    fn start(quiet: bool, arguments: Vec<String>) -> Result<bool, Error> {
        let manager = local()?;
        let Some(update) = manager.get_update_pending_restart() else { return Ok(false) };
        manager.wait_exit_then_apply_updates(update, quiet, true, arguments)?;
        Ok(true)
    }

    /// Downloads updates now and every few hours, and reports each version once it is ready.
    pub fn watch(ready: impl Fn(String) + Send + 'static) {
        // Lets tests/windows/install.py serve its own updates.
        let feed = std::env::var("SWIFTBOX_FEED").unwrap_or(super::FEED.into());
        let Ok(manager) = UpdateManager::new(HttpSource::new(feed), None, None) else { return };
        thread::spawn(move || {
            loop {
                // Without a connection the next round tries again.
                if let Ok(UpdateCheck::UpdateAvailable(update)) = manager.check_for_updates()
                    && manager.download_updates(&update, None).is_ok()
                {
                    ready(update.TargetFullRelease.Version.clone());
                }
                thread::sleep(INTERVAL);
            }
        });
    }
}

#[cfg(not(windows))]
pub use dev::*;

#[cfg(not(windows))]
mod dev {
    pub fn begin() -> bool {
        false
    }
    pub fn version() -> &'static str {
        env!("CARGO_PKG_VERSION")
    }
    pub fn apply(_quiet: bool) -> bool {
        false
    }
    pub fn install() -> Result<(), String> {
        Err("It needs Windows.".into())
    }
    pub fn watch(_ready: impl Fn(String) + Send + 'static) {}
}
