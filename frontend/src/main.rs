mod api;
mod app;
mod components;
mod i18n;
mod pages;
mod storage;
mod time_utils;

use app::*;
use leptos::{logging, mount};

pub fn main() {
    // Debug only: in a release bundle the hook's trap handler and its
    // formatted backtraces are dead weight in the wasm binary, and a release
    // panic should not be reaching users in the first place.
    #[cfg(debug_assertions)]
    console_error_panic_hook::set_once();
    logging::log!("Ait - Unified management of LLM providers, models, and API keys");
    mount::mount_to_body(App);
}
