# gpui-mobile (vendored)

Android platform layer for GPUI, from
<https://github.com/itsbalamurali/gpui-mobile> at
`391d8b5bf9803020cf6eba09c5d0758d21fd17f5` (2026-12-10), used under its
Apache-2.0 licence option (`LICENSE-APACHE`).

ClownNotes changes, each marked "ClownNotes" in the code:

- Built on gpui-pre 0.3.16 (upstream pins 0.3.12) and accesskit_android 0.9.
- No packages are on by default; the app turns on the ones it uses.
- Only the `rlib` crate type: the app crate builds the shared library.
- Hardware keys (also `adb shell input`) go to key bindings first and type
  their character into the focused input when no binding takes them, as
  GPUI's X11 backend does (`window.rs`, `on_input` and the key bridge).
- `PlatformAtlas::remove_where` / `texture_bytes` on the fallback atlas.
- The soft keyboard is asked for explicitly once its input proxy is laid
  out, and asked for again when a tap leaves a text input focused
  (`GpuiInputActivity.java`, `jni.rs` `reveal_keyboard_android`,
  `window.rs` `set_input_handler`).
- A new window takes the system's light/dark mode at once, and again on
  resume, not only after a configuration change (`jni.rs`,
  `refresh_appearance`).
- Back that closes the soft keyboard no longer also sends the app an
  Escape (`text_input.rs`, `drain`): the next Back does.
- `open_url` opens addresses with the system (`url_launcher`), and hands
  `file://` addresses to the activity's `gpuiOpenFile` (`platform.rs`).
- A soft-keyboard deletion with nothing to delete in the focused input's
  text (Backspace at the start of an empty line in the editor) becomes a
  Backspace or Delete key press, so the app's binding joins the lines
  (`text_input.rs`, `drain`).
- A resize (turning the phone) repaints the whole window and asks for the
  frame itself, as a new surface does; before, the old frame stayed in a
  corner of the turned window (`window.rs` `handle_resize`).

Related: `vendor/gpui-pre-wgpu` picks one graphics API per Android window
(Vulkan, or OpenGL ES on the emulator and on devices without Vulkan); see
the `android` module at the end of its `wgpu_context.rs`.
