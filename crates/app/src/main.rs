fn main() {
    #[cfg(not(target_family = "wasm"))]
    clown_app::run_native();
}
