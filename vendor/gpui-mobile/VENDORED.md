# gpui-mobile (vendored)

Android platform layer for GPUI, from
<https://github.com/itsbalamurali/gpui-mobile> at
`391d8b5bf9803020cf6eba09c5d0758d21fd17f5` (2026-12-10), used under its
Apache-2.0 licence option (`LICENSE-APACHE`).

ClownNotes changes, each marked "ClownNotes" in the code:

- Built on gpui-pre 0.3.16 (upstream pins 0.3.12) and accesskit_android 0.9.
- No packages are on by default; the app turns on the ones it uses.
- Only the `rlib` crate type: the app crate builds the shared library.
