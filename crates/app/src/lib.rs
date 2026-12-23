//! ClownNotes client: one GPUI application for desktop and the browser.

mod accounts;
mod admin;
mod app;
mod board;
mod comments;
mod embeds;
#[cfg(not(target_family = "wasm"))]
mod drive;
#[cfg(not(target_family = "wasm"))]
mod folders;
#[cfg(not(target_family = "wasm"))]
mod google;
#[cfg(target_os = "android")]
mod google_android;
mod graph;
mod history;
mod ime;
mod importer;
mod inbox;
#[cfg(not(target_family = "wasm"))]
mod local;
mod login;
mod media;
mod net;
mod page;
mod people;
mod peers;
#[cfg(target_os = "android")]
mod phone;
mod publish;
mod rich;
mod share;
mod shared;
mod switcher;
mod tasks;
#[cfg(not(target_family = "wasm"))]
mod sync;
mod theme;
mod trash;
mod ui;
mod workspace;

use std::borrow::Cow;

use gpui_kit::*;

fn launch(cx: &mut App) {
    // The browser has no system fonts, so the same faces are bundled for
    // every platform and the app looks identical everywhere. They are added
    // before the kit starts, which already lays out text: on Android none of
    // GPUI's fallback families is installed, and IBM Plex Sans (its
    // ".ZedSans") is the one that keeps a missing family from panicking.
    cx.text_system()
        .add_fonts(vec![
            // One file per weight: the text system picks the nearest face and
            // cannot vary the weight of a variable font.
            Cow::Borrowed(include_bytes!("../fonts/Inter-Regular.ttf").as_slice()),
            Cow::Borrowed(include_bytes!("../fonts/Inter-Italic.ttf").as_slice()),
            Cow::Borrowed(include_bytes!("../fonts/Inter-Medium.ttf").as_slice()),
            Cow::Borrowed(include_bytes!("../fonts/Inter-SemiBold.ttf").as_slice()),
            Cow::Borrowed(include_bytes!("../fonts/Inter-Bold.ttf").as_slice()),
            Cow::Borrowed(include_bytes!("../fonts/JetBrainsMono-Regular.ttf").as_slice()),
            Cow::Borrowed(include_bytes!("../fonts/IBMPlexSans-Regular.ttf").as_slice()),
        ])
        .expect("bundled fonts load");
    gpui_kit::init(cx);
    rich::bind_keys(cx);
    workspace::bind_keys(cx);
    switcher::bind_keys(cx);
    // In a browser, Ctrl+V has to stay with the browser: it then hands the
    // clipboard over in its own paste event, which needs no permission.
    // Handling the key ourselves means asking for the clipboard, and the
    // browser answers that with a prompt.
    #[cfg(target_family = "wasm")]
    cx.bind_keys([
        KeyBinding::new("ctrl-v", NoAction, Some("Input")),
        KeyBinding::new("cmd-v", NoAction, Some("Input")),
    ]);
    let options = WindowOptions {
        titlebar: Some(TitlebarOptions { title: Some("ClownNotes".into()), ..Default::default() }),
        ..Default::default()
    };
    gpui_kit::open_window(options, cx, |window, cx| {
        theme::apply(window, cx);
        cx.new(|cx| app::ClownApp::new(window, cx))
    })
    .detach_and_log_err(cx);
    cx.activate(true);
}

// The desktop build embeds only the kit's most common icons; these are the
// others the app uses. The browser build fetches any icon by name.
#[cfg(not(target_family = "wasm"))]
gpui_kit::assets::icon_assets!(
    ExtraIcons,
    [
        Ban, Baseline, Bold, CalendarDays, Check, ChevronDown, ClipboardPaste, Clock, Code, CopyPlus, Download, Eraser, ExternalLink, FileInput, FileText, FileUp, Film, Hand, HardDrive,
        Heading1, Heading2, Heading3, Heading4, Heading5, Heading6, Image, ImagePlus, Italic, Link, List, ListOrdered,
        ListTodo, LocateFixed, MessageSquare, MessageSquarePlus, Minus, MousePointer2, Music, Paperclip, Pencil, Pilcrow, Play, RotateCcw, Share2, Sigma, SquareCode, StickyNote,
        Strikethrough, SunMoon, TextQuote, Trash, Underline, Unlink, Upload, Waypoints, Workflow
    ]
);

#[cfg(not(target_family = "wasm"))]
struct AppAssets;

#[cfg(not(target_family = "wasm"))]
impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        match ExtraIcons.load(path)? {
            Some(bytes) => Ok(Some(bytes)),
            None => gpui_kit::assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = gpui_kit::assets::Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

#[cfg(not(any(target_family = "wasm", target_os = "android")))]
pub fn run_native() {
    gpui_kit::application().with_assets(AppAssets).run(launch);
}

/// Android: `android-activity` calls this on its own thread once the
/// library is loaded. GPUI's platform comes from gpui-mobile; `run` blocks
/// for the life of the activity and calls `launch` once the native window
/// exists.
#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: android_activity::AndroidApp) {
    use gpui_mobile::android::jni;
    android_logger::init_once(
        android_logger::Config::default().with_max_level(log::LevelFilter::Info).with_tag("clownnotes"),
    );
    jni::install_panic_hook();
    // GPUI cannot start a second time in a process. A recreated activity
    // (a change the manifest cannot declare) may begin here before the old
    // one's exit below ends the process: leave quietly, and MainActivity's
    // RestartActivity opens the app in a new process.
    static STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if STARTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        log::info!("android_main: GPUI already ran in this process, exiting");
        end_process();
    }
    // A panic ends the process: GPUI cannot start again in it, and a process
    // without its UI thread would leave the next start of the app stuck.
    let log_panic = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log_panic(info);
        std::process::abort();
    }));
    if let Some(files) = app.internal_data_path() {
        folders::set_android_files_dir(files);
    }
    let _platform = jni::init_platform(&app);
    let Some(shared) = jni::shared_platform() else {
        log::error!("android_main: no platform");
        return;
    };
    Application::with_platform(shared.into_rc()).with_assets(AppAssets).run(launch);
    // The activity is gone. GPUI belongs to the thread that started it and
    // cannot start again in this process, so end the process: the next
    // start of the app gets a new one.
    log::info!("android_main: activity destroyed, exiting");
    end_process();
}

/// Ends the process without running the C library's exit handlers: the
/// graphics driver's own (on the emulator, EGL tearing its display down)
/// abort when the surface they used is already gone, which Android reports
/// as a crash. Nothing of ours needs them: local notes were written when the
/// activity paused.
#[cfg(target_os = "android")]
fn end_process() -> ! {
    unsafe extern "C" {
        fn _exit(status: std::ffi::c_int) -> !;
    }
    // SAFETY: `_exit` ends the process at once; nothing runs after it.
    unsafe { _exit(0) }
}

#[cfg(target_family = "wasm")]
mod web_entry {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;
    use wasm_bindgen::prelude::*;

    thread_local! {
        static APPLICATION: RefCell<Option<ApplicationHandle>> = const { RefCell::new(None) };
    }

    /// Starts the app. `origin` is the page's origin; icons are fetched from
    /// `{origin}/assets/icons/`.
    #[wasm_bindgen]
    pub fn run(origin: String) -> Result<(), JsValue> {
        use gpui_kit::web::{CanvasFontFallback, WebBackendPreference, WebPlatform};

        console_error_panic_hook::set_once();
        let _ = console_log::init_with_level(log::Level::Info);
        gpui_kit::platform::web_init();
        crate::ime::install();

        let platform = Rc::new(WebPlatform::new_with_backend_and_font_fallback(
            false,
            WebBackendPreference::Auto,
            CanvasFontFallback::EmojiAndCjk,
        ));
        let http_client = Arc::new(platform.fetch_http_client());
        let app = Application::with_platform(platform)
            .with_http_client(http_client)
            .with_assets(gpui_kit::assets::Assets::new(origin));
        APPLICATION.with(|slot| *slot.borrow_mut() = Some(app.run_embedded(launch)));
        Ok(())
    }
}
