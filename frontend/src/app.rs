use leptos::prelude::*;
use leptos_router::{
    StaticSegment,
    components::{ParentRoute, Route, Router, Routes},
};

use crate::api;
use crate::components::console_layout::ConsoleShell;
use crate::components::toast::{ToastContainer, ToastManager};
use crate::components::topbar::Topbar;
use crate::i18n::{I18n, K};
use crate::pages::about::AboutPage;
use crate::pages::apikeys::ApiKeysPage;
use crate::pages::docs::DocsPage;
use crate::pages::home::Home;
use crate::pages::logs::LogsPage;
use crate::pages::models::ModelsPage;
use crate::pages::not_found::NotFoundPage;
use crate::pages::overview::Overview;
use crate::pages::providers::ProvidersPage;
use crate::storage;

fn prefers_dark_scheme() -> bool {
    web_sys::window()
        .and_then(|w| w.match_media("(prefers-color-scheme: dark)").ok().flatten())
        .is_some_and(|mql| mql.matches())
}

fn system_lang() -> &'static str {
    match web_sys::window()
        .and_then(|w| w.navigator().language())
        .as_deref()
    {
        Some(l) if l.starts_with("zh") => "zh",
        Some(l) if l.starts_with("en") => "en",
        _ => "zh",
    }
}

#[component]
pub fn App() -> impl IntoView {
    let initial_lang =
        storage::get_item(storage::LANG_KEY).unwrap_or_else(|| system_lang().to_string());
    let i18n = I18n::new(&initial_lang);
    provide_context(i18n.clone());

    let toast_manager = ToastManager::new();
    provide_context(toast_manager);
    // Captured here rather than looked up when the 401 arrives: by then the
    // request is running in an async task the reactive owner was never
    // propagated into, so `use_context` would find nothing.
    let i18n_for_401 = i18n.clone();
    api::on_unauthorized(move || toast_manager.error(i18n_for_401.t_untracked(K::ApiKeyExpired)));

    let stored_theme = match storage::get_item(storage::THEME_KEY).as_deref() {
        Some("dark") => Some(true),
        Some("light") => Some(false),
        _ => None,
    };
    let theme = RwSignal::new(stored_theme);
    // Falls back to the OS preference once at startup; only an explicit
    // toggle writes the preference to storage.
    let dark = Memo::new(move |_| theme.get().unwrap_or_else(prefers_dark_scheme));
    provide_context(theme);
    provide_context(dark);

    let i18n_clone = i18n.clone();
    Effect::new(move |_| {
        // Sync <html lang> with current language
        let lang = i18n_clone.lang();
        if let Some(doc) = web_sys::window().and_then(|w| w.document())
            && let Some(html) = doc.document_element()
        {
            let _ = html.set_attribute("lang", if lang == "zh" { "zh-CN" } else { "en" });
            // The dark class must live on <html> (not a child div) so the
            // body background picks it up via the .dark variant.
            if dark.get() {
                let _ = html.class_list().add_1("dark");
            } else {
                let _ = html.class_list().remove_1("dark");
            }
        }
    });

    view! {
        // The `.dark` class lives on <html> (set by the effect below) and the
        // Tailwind dark variant matches its descendants, so this wrapper needs
        // no class of its own.
        <div>
            <Router>
                <Topbar dark=dark theme=theme />
                <main class="min-h-[calc(100vh-3.5rem)]">
                    <Routes fallback=|| view! { <NotFoundPage /> }>
                        <Route path=StaticSegment("") view=Home />
                        <Route path=StaticSegment("docs") view=DocsPage />
                        <Route path=StaticSegment("about") view=AboutPage />
                        <ParentRoute path=StaticSegment("console") view=ConsoleShell>
                            <Route path=StaticSegment("") view=Overview />
                            <Route path=StaticSegment("overview") view=Overview />
                            <Route path=StaticSegment("providers") view=ProvidersPage />
                            <Route path=StaticSegment("apikeys") view=ApiKeysPage />
                            <Route path=StaticSegment("logs") view=LogsPage />
                            <Route path=StaticSegment("models") view=ModelsPage />
                        </ParentRoute>
                    </Routes>
                </main>
            </Router>
            <ToastContainer />
        </div>
    }
}
