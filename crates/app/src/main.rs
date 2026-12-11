// Release builds on Windows start without a console window.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

fn main() {
    #[cfg(not(any(target_family = "wasm", target_os = "android")))]
    clown_app::run_native();
}
