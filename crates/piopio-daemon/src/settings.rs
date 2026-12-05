//! App-wide settings, kept in the database: whether the daemon starts at
//! login, keeps running with no window, warns before quitting, and
//! hides pictures until clicked, shrinks photos before sending, and how
//! large a received file is fetched without asking.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};

use crate::store::Store;

static SETTINGS: OnceLock<Arc<Settings>> = OnceLock::new();

/// Received files up to this many MB are fetched without asking, unless
/// changed.
pub const AUTO_DOWNLOAD_MB: u32 = 20;

pub struct Settings {
    store: Store,
    start_at_login: AtomicBool,
    run_in_background: AtomicBool,
    warn_on_quit: AtomicBool,
    hide_images: AtomicBool,
    compress_images: AtomicBool,
    auto_download_mb: AtomicU32,
}

/// The settings, once [`load`] has run.
pub fn get() -> Option<&'static Arc<Settings>> {
    SETTINGS.get()
}

pub async fn load(store: Store) -> Arc<Settings> {
    let flag = |v: Option<String>| v.is_none_or(|v| v == "true");
    let settings = Arc::new(Settings {
        start_at_login: AtomicBool::new(flag(store.setting("start-at-login").await.ok().flatten())),
        run_in_background: AtomicBool::new(flag(
            store.setting("run-in-background").await.ok().flatten(),
        )),
        warn_on_quit: AtomicBool::new(flag(store.setting("warn-on-quit").await.ok().flatten())),
        // Off unless chosen.
        hide_images: AtomicBool::new(
            store.setting("hide-images").await.ok().flatten().as_deref() == Some("true"),
        ),
        compress_images: AtomicBool::new(flag(
            store.setting("compress-images").await.ok().flatten(),
        )),
        auto_download_mb: AtomicU32::new(
            store
                .setting("auto-download-mb")
                .await
                .ok()
                .flatten()
                .and_then(|v| v.parse().ok())
                .unwrap_or(AUTO_DOWNLOAD_MB),
        ),
        store,
    });
    let _ = SETTINGS.set(settings.clone());
    settings
}

impl Settings {
    pub fn start_at_login(&self) -> bool {
        // Starting at login only makes sense when running in the background.
        self.start_at_login.load(Ordering::SeqCst) && self.run_in_background()
    }

    pub fn run_in_background(&self) -> bool {
        self.run_in_background.load(Ordering::SeqCst)
    }

    pub fn warn_on_quit(&self) -> bool {
        self.warn_on_quit.load(Ordering::SeqCst)
    }

    pub fn hide_images(&self) -> bool {
        self.hide_images.load(Ordering::SeqCst)
    }

    pub async fn set_hide_images(&self, on: bool) {
        self.hide_images.store(on, Ordering::SeqCst);
        let _ = self.store.set_setting("hide-images", on.to_string()).await;
    }

    /// Received files up to this many MB are fetched without asking; 0
    /// for none.
    pub fn auto_download_mb(&self) -> u32 {
        self.auto_download_mb.load(Ordering::SeqCst)
    }

    pub async fn set_auto_download_mb(&self, mb: u32) {
        self.auto_download_mb.store(mb, Ordering::SeqCst);
        let _ = self
            .store
            .set_setting("auto-download-mb", mb.to_string())
            .await;
    }

    pub fn compress_images(&self) -> bool {
        self.compress_images.load(Ordering::SeqCst)
    }

    pub async fn set_compress_images(&self, on: bool) {
        self.compress_images.store(on, Ordering::SeqCst);
        let _ = self
            .store
            .set_setting("compress-images", on.to_string())
            .await;
    }

    pub async fn set_warn_on_quit(&self, on: bool) {
        self.warn_on_quit.store(on, Ordering::SeqCst);
        let _ = self.store.set_setting("warn-on-quit", on.to_string()).await;
    }

    pub async fn set_start_at_login(&self, on: bool) {
        self.start_at_login.store(on, Ordering::SeqCst);
        let _ = self
            .store
            .set_setting("start-at-login", on.to_string())
            .await;
    }

    pub async fn set_run_in_background(&self, on: bool) {
        self.run_in_background.store(on, Ordering::SeqCst);
        let _ = self
            .store
            .set_setting("run-in-background", on.to_string())
            .await;
    }
}
