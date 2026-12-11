//! Where the app keeps its settings and notes: the system's folders on
//! desktop, the app's private files directory on Android (where `dirs` has
//! no answer). Each returns the parent of the app's own `clownnotes` folder.

use std::path::PathBuf;

#[cfg(target_os = "android")]
static ANDROID_FILES: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Android: the activity's files directory, set once at start.
#[cfg(target_os = "android")]
pub fn set_android_files_dir(path: PathBuf) {
    let _ = ANDROID_FILES.set(path);
}

/// The folder for settings.
pub fn config_dir() -> Option<PathBuf> {
    #[cfg(target_os = "android")]
    return ANDROID_FILES.get().cloned();
    #[cfg(not(target_os = "android"))]
    dirs::config_dir()
}

/// The folder for notes and other data.
pub fn data_dir() -> Option<PathBuf> {
    #[cfg(target_os = "android")]
    return ANDROID_FILES.get().cloned();
    #[cfg(not(target_os = "android"))]
    dirs::data_dir()
}
