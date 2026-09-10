use leptos::prelude::*;

use crate::api::{self, ApiError, PaginatedResponse, ProxyLogEntryResponse};
use crate::components::error_display::ErrorCard;
use crate::components::modal::ModalShell;
use crate::components::skeleton::logs_table_skeleton;
use crate::components::style::{
    CLASS_BORDER_B, CLASS_BTN_PRIMARY, CLASS_CARD, CLASS_DETAIL_DIVIDER, CLASS_DETAIL_VALUE,
    CLASS_DETAIL_VALUE_MONO, CLASS_DETAIL_VALUE_PLAIN, CLASS_INPUT, CLASS_PAGE_TITLE,
    CLASS_PILL_BLUE, CLASS_PILL_GREEN, CLASS_PILL_RED, CLASS_TEXT_MUTED,
};
use crate::components::table::DetailRow;
use crate::components::table::timestamp_str;
use crate::components::use_page_title;
use crate::time_utils::{date_str_to_ts, midnight_ts, now_timestamp, ts_to_date_str};
use crate::{t, ts};

/// Total time is shown in one neutral colour: it varies with the model and the
/// prompt, so a threshold here would mark normal slow models as failures. Time
/// to first token is the one that has a threshold.
fn ttft_pill(ttft_s: f64) -> &'static str {
    if ttft_s < 3.0 {
        CLASS_PILL_GREEN
    } else {
        CLASS_PILL_RED
    }
}

fn grey_pill() -> &'static str {
    "bg-gray-100 text-gray-600 dark:bg-ink-700 dark:text-ink-300"
}

fn latency_s(ms: i64) -> f64 {
    (ms as f64) / 1000.0
}

#[component]
fn PaginationBar(
    page: RwSignal<u64>,
    total_signal: Signal<u64>,
    per_page: RwSignal<u64>,
) -> impl IntoView {
    let input_ref = NodeRef::<leptos::html::Input>::new();

    let goto_page = move |p: u64| {
        let t = total_signal.get_untracked();
        let pp = per_page.get_untracked();
        if p >= 1 && p <= t.div_ceil(pp).max(1) {
            page.set(p);
        }
    };

    let on_per_page_change = move |ev: leptos::ev::Event| {
        if let Ok(p) = event_target_value(&ev).parse::<u64>() {
            // Batched: two separate writes made the resource fetch twice and
            // relied on the second request aborting the first.
            batch(|| {
                per_page.set(p);
                page.set(1);
            });
        }
    };

    let select_cls = "w-16 text-center px-1 py-1 text-sm rounded border border-gray-300 \
        dark:border-ink-600 bg-white dark:bg-ink-800 text-gray-900 dark:text-ink-100 \
        outline-none focus:ring-2 focus:ring-indigo-500 focus:border-indigo-500";

    let on_keydown = move |ev: leptos::ev::KeyboardEvent| {
        if ev.key() == "Enter" {
            if let Ok(p) = event_target_value(&ev).parse::<u64>() {
                goto_page(p);
            }
            let _ = input_ref
                .get_untracked()
                .map(|el| el.set_value(&page.get_untracked().to_string()));
        }
    };

    let on_blur = move |ev: leptos::ev::FocusEvent| {
        if let Ok(p) = event_target_value(&ev).parse::<u64>() {
            goto_page(p);
        }
        let cur = page.get_untracked();
        let _ = input_ref
            .get_untracked()
            .map(|el| el.set_value(&cur.to_string()));
    };

    move || {
        let t = total_signal.get();
        let pp = per_page.get();
        let total_pages = t.div_ceil(pp).max(1);
        let cur = page.get();
        let is_first = cur == 1;
        let is_last = cur == total_pages;

        view! {
            <div class=format!(
                "flex items-center justify-between px-6 py-4 border-t border-gray-100 dark:border-ink-700 text-sm {}",
                CLASS_TEXT_MUTED,
            )>
                <div>
                    {move || {
                        let t = total_signal.get();
                        let pp = per_page.get();
                        let start = (cur - 1) * pp + 1;
                        let end = (start + pp - 1).min(t);
                        if t == 0 {
                            String::new()
                        } else {
                            crate::i18n::use_i18n()
                                .t_replace(
                                    crate::i18n::K::PaginationRange,
                                    &[
                                        ("start", &start.to_string()),
                                        ("end", &end.to_string()),
                                        ("total", &t.to_string()),
                                    ],
                                )
                        }
                    }}
                </div>
                <div class="flex items-center gap-2">
                    <span class=format!("mr-1 {}", CLASS_TEXT_MUTED)>{t!(PerPage)}</span>
                    <select id="filter-per-page" class=select_cls on:change=on_per_page_change>
                        <option value="10" selected=move || per_page.get() == 10>
                            "10"
                        </option>
                        <option value="20" selected=move || per_page.get() == 20>
                            "20"
                        </option>
                        <option value="50" selected=move || per_page.get() == 50>
                            "50"
                        </option>
                    </select>
                    <div class="flex items-center gap-1">
                        <button
                            class=if is_first {
                                "px-2 py-1 text-sm rounded text-gray-300 dark:text-ink-600 cursor-not-allowed"
                            } else {
                                "px-2 py-1 text-sm rounded text-gray-600 dark:text-ink-300 hover:bg-gray-100 dark:hover:bg-ink-800 cursor-pointer"
                            }
                            disabled=is_first
                            title=t!(FirstPage)
                            on:click=move |_| goto_page(1)
                        >
                            <i class="fas fa-angles-left"></i>
                        </button>
                        <button
                            class=if is_first {
                                "px-2 py-1 text-sm rounded text-gray-300 dark:text-ink-600 cursor-not-allowed"
                            } else {
                                "px-2 py-1 text-sm rounded text-gray-600 dark:text-ink-300 hover:bg-gray-100 dark:hover:bg-ink-800 cursor-pointer"
                            }
                            disabled=is_first
                            title=t!(PreviousPage)
                            on:click=move |_| goto_page(cur - 1)
                        >
                            <i class="fas fa-chevron-left"></i>
                        </button>
                        <input
                            node_ref=input_ref
                            id="filter-page"
                            class="w-10 text-center px-1 py-1 text-sm rounded border border-gray-300 dark:border-ink-600 bg-white dark:bg-ink-800 text-gray-900 dark:text-ink-100 outline-none"
                            prop:value=move || page.get().to_string()
                            on:keydown=on_keydown
                            on:blur=on_blur
                        />
                        <span class=format!(
                            "text-sm {}",
                            CLASS_TEXT_MUTED,
                        )>{" / "}{total_pages}</span>
                        <button
                            class=if is_last {
                                "px-2 py-1 text-sm rounded text-gray-300 dark:text-ink-600 cursor-not-allowed"
                            } else {
                                "px-2 py-1 text-sm rounded text-gray-600 dark:text-ink-300 hover:bg-gray-100 dark:hover:bg-ink-800 cursor-pointer"
                            }
                            disabled=is_last
                            title=t!(NextPage)
                            on:click=move |_| goto_page(cur + 1)
                        >
                            <i class="fas fa-chevron-right"></i>
                        </button>
                        <button
                            class=if is_last {
                                "px-2 py-1 text-sm rounded text-gray-300 dark:text-ink-600 cursor-not-allowed"
                            } else {
                                "px-2 py-1 text-sm rounded text-gray-600 dark:text-ink-300 hover:bg-gray-100 dark:hover:bg-ink-800 cursor-pointer"
                            }
                            disabled=is_last
                            title=t!(LastPage)
                            on:click=move |_| goto_page(total_pages)
                        >
                            <i class="fas fa-angles-right"></i>
                        </button>
                    </div>
                </div>
            </div>
        }
    }
}

#[component]
pub fn LogsPage() -> impl IntoView {
    use_page_title(move || format!("{} - Ait", t!(LogQuery)()));

    let page = RwSignal::new(1u64);
    let per_page = RwSignal::new(10u64);

    let now = now_timestamp();
    let today = midnight_ts(now);
    let (start_ts, set_start_ts) = signal::<Option<i64>>(Some(today - 6 * 86400));
    let (end_ts, set_end_ts) = signal::<Option<i64>>(Some(
        // exclusive backend bound (< end_ts), ~1s gap is negligible
        today + 86399,
    ));
    let (provider_name, set_provider_name) = signal(String::new());
    let (model_name, set_model_name) = signal(String::new());
    let (api_key_name, set_api_key_name) = signal(String::new());
    let (client_ip, set_client_ip) = signal(String::new());
    let (status, set_status) = signal(String::new());
    let (endpoint, set_endpoint) = signal(String::new());
    let (is_streaming, set_is_streaming) = signal::<Option<bool>>(None);

    let start_str = Signal::derive(move || start_ts.get().map(ts_to_date_str).unwrap_or_default());
    let end_str = Signal::derive(move || end_ts.get().map(ts_to_date_str).unwrap_or_default());

    let detail_item = RwSignal::new(None::<ProxyLogEntryResponse>);

    // Snapshot of the filter inputs, taken when the user submits them.
    //
    // The resource below reads the snapshot rather than the live inputs: an
    // input is edited far more often than it is submitted, and reading the
    // live values is what let a filter quietly take effect the next time the
    // user happened to paginate or change the page size.
    let snapshot_filter = move || {
        // An empty input means "no filter", which is what the backend expects
        // when the field is left out of the query string.
        let non_empty = |s: String| (!s.is_empty()).then_some(s);
        api::ProxyLogFilter {
            start_ts: start_ts.get_untracked(),
            end_ts: end_ts.get_untracked(),
            provider_name: non_empty(provider_name.get_untracked()),
            model_name: non_empty(model_name.get_untracked()),
            api_key_name: non_empty(api_key_name.get_untracked()),
            client_ip: non_empty(client_ip.get_untracked()),
            status: non_empty(status.get_untracked()),
            endpoint: non_empty(endpoint.get_untracked()),
            is_streaming: is_streaming.get_untracked(),
        }
    };
    let applied = RwSignal::new(snapshot_filter());

    let logs_resource: LocalResource<Result<PaginatedResponse<ProxyLogEntryResponse>, ApiError>> =
        LocalResource::new(move || {
            let p = page.get();
            let pp = per_page.get();
            let filter = applied.get();
            async move { api::fetch_proxy_logs(p, pp, &filter).await }
        });

    let total: Signal<u64> = Signal::derive(move || {
        logs_resource
            .get()
            .and_then(|r| r.ok())
            .map(|r| r.total)
            .unwrap_or(0)
    });

    // Rows live in a memo rather than a closure-local Vec. The <For> below
    // reads this from a stable position in the tree, so a refetch diffs rows
    // by request_id instead of tearing down and rebuilding the whole tbody.
    // `Arc` per row: `<For each>` takes an owned collection, so every render
    // cloned the whole page worth of entries, and each row then cloned its own
    // entry twice more. Copying pointers turns all of that into a no-op.
    let rows = Memo::new(move |_| {
        logs_resource
            .get()
            .and_then(|r| r.ok())
            .map(|d| {
                d.items
                    .into_iter()
                    .map(std::sync::Arc::new)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    });

    let failure = Memo::new(move |_| match logs_resource.get() {
        Some(Err(e)) => Some(e),
        _ => None,
    });

    let do_query = move |_| {
        batch(|| {
            applied.set(snapshot_filter());
            page.set(1);
        });
    };

    let do_reset = move |_| {
        let now = now_timestamp();
        let today = midnight_ts(now);
        // One batch: eleven separate writes would notify the resource
        // eleven times and fire a fetch for each of the intermediate states.
        batch(|| {
            set_start_ts.set(Some(today - 6 * 86400));
            // exclusive backend bound (< end_ts), ~1s gap is negligible
            set_end_ts.set(Some(today + 86399));
            set_provider_name.set(String::new());
            set_model_name.set(String::new());
            set_api_key_name.set(String::new());
            set_client_ip.set(String::new());
            set_status.set(String::new());
            set_endpoint.set(String::new());
            set_is_streaming.set(None);
            applied.set(snapshot_filter());
            page.set(1);
        });
    };

    let on_start_date = move |ev: leptos::ev::Event| {
        let val = event_target_value(&ev);
        set_start_ts.set(date_str_to_ts(&val));
    };

    let on_end_date = move |ev: leptos::ev::Event| {
        let val = event_target_value(&ev);
        set_end_ts.set(date_str_to_ts(&val));
    };

    let select_cls = "w-full px-3 py-2 border border-gray-300 dark:border-ink-600 \
        rounded-lg bg-white dark:bg-ink-800 text-gray-900 dark:text-ink-100 \
        focus:ring-2 focus:ring-indigo-500 focus:border-indigo-500 outline-none";

    view! {
        <div class="space-y-6">
            <div class="flex items-center justify-between">
                <h1 class=CLASS_PAGE_TITLE style="margin-bottom: 0">
                    {t!(LogQuery)}
                </h1>
                <div class="flex items-center gap-2 shrink-0">
                    <select
                        id="filter-source"
                        title=t!(LogSource)
                        disabled
                        class=format!(
                            "{} cursor-not-allowed bg-gray-100 dark:bg-ink-700",
                            select_cls,
                        )
                    >
                        <option value="proxy-log" selected>
                            {"proxy-log"}
                        </option>
                    </select>
                </div>
            </div>

            <div class=format!("{} p-5 space-y-4", CLASS_CARD)>
                <div class="grid grid-cols-8 gap-3 items-end">
                    <div class="col-span-2">
                        <input
                            id="filter-provider-name"
                            type="text"
                            class=CLASS_INPUT
                            placeholder=ts!(Providers)
                            prop:value=move || provider_name.get()
                            on:input=move |ev| set_provider_name.set(event_target_value(&ev))
                        />
                    </div>
                    <div class="col-span-2">
                        <input
                            id="filter-model-name"
                            type="text"
                            class=CLASS_INPUT
                            placeholder=t!(Models)
                            prop:value=move || model_name.get()
                            on:input=move |ev| set_model_name.set(event_target_value(&ev))
                        />
                    </div>
                    <div class="col-span-2">
                        <input
                            id="filter-api-key-name"
                            type="text"
                            class=CLASS_INPUT
                            placeholder=t!(LogApiKeyName)
                            prop:value=move || api_key_name.get()
                            on:input=move |ev| set_api_key_name.set(event_target_value(&ev))
                        />
                    </div>
                    <div class="col-span-1">
                        <input
                            id="filter-client-ip"
                            type="text"
                            class=CLASS_INPUT
                            placeholder=t!(LogClientIp)
                            prop:value=move || client_ip.get()
                            on:input=move |ev| set_client_ip.set(event_target_value(&ev))
                        />
                    </div>
                    <div class="col-span-1">
                        <input
                            id="filter-status"
                            type="text"
                            class=CLASS_INPUT
                            placeholder=t!(LogStatusCode)
                            prop:value=move || status.get()
                            on:input=move |ev| set_status.set(event_target_value(&ev))
                        />
                    </div>
                </div>

                <div class="grid grid-cols-8 gap-3 items-end">
                    <div class="col-span-2">
                        <div class="flex items-center border rounded-lg bg-white dark:bg-ink-800 \
                        border-gray-300 dark:border-ink-600 overflow-hidden">
                            <input
                                id="filter-start-date"
                                type="date"
                                class="flex-1 px-3 py-2 text-sm border-0 bg-transparent \
                                text-gray-900 dark:text-ink-100 cursor-pointer \
                                focus:ring-0 focus:outline-none"
                                prop:value=move || start_str.get()
                                on:change=on_start_date
                            />
                            <span class="px-1 text-gray-400 dark:text-ink-500 select-none">-</span>
                            <input
                                id="filter-end-date"
                                type="date"
                                class="flex-1 px-3 py-2 text-sm border-0 bg-transparent \
                                text-gray-900 dark:text-ink-100 cursor-pointer \
                                focus:ring-0 focus:outline-none"
                                prop:value=move || end_str.get()
                                on:change=on_end_date
                            />
                        </div>
                    </div>
                    <div class="col-span-1">
                        <select
                            id="filter-endpoint"
                            class=select_cls
                            prop:value=move || endpoint.get()
                            on:change=move |ev| {
                                let v = event_target_value(&ev);
                                set_endpoint.set(v);
                            }
                        >
                            <option value="">{move || t!(LogEndpointAll)}</option>
                            <option value="/chat/completions">{"/chat/completions"}</option>
                            <option value="/completions">{"/completions"}</option>
                            <option value="/embeddings">{"/embeddings"}</option>
                            <option value="/responses">{"/responses"}</option>
                        </select>
                    </div>
                    <div class="col-span-1">
                        <select
                            id="filter-streaming"
                            class=select_cls
                            prop:value=move || match is_streaming.get() {
                                Some(true) => "true".to_string(),
                                Some(false) => "false".to_string(),
                                None => String::new(),
                            }
                            on:change=move |ev| {
                                let v = event_target_value(&ev);
                                set_is_streaming
                                    .set(
                                        match v.as_str() {
                                            "true" => Some(true),
                                            "false" => Some(false),
                                            _ => None,
                                        },
                                    );
                            }
                        >
                            <option value="">{move || t!(LogStreamingAll)}</option>
                            <option value="true">{"Streaming"}</option>
                            <option value="false">{"Non-streaming"}</option>
                        </select>
                    </div>
                    <div class="col-span-4 flex justify-end gap-3">
                        <button
                            class="px-4 py-2 text-sm font-medium rounded-lg \
                            bg-gray-100 dark:bg-ink-800 \
                            text-gray-600 dark:text-ink-300 \
                            hover:bg-gray-200 dark:hover:bg-ink-700 cursor-pointer"
                            on:click=do_reset
                        >
                            {t!(LogReset)}
                        </button>
                        <button class=CLASS_BTN_PRIMARY on:click=do_query>
                            <i class="fas fa-search"></i>
                            {t!(LogQueryBtn)}
                        </button>
                    </div>
                </div>
            </div>

            <div class=CLASS_CARD>
                <Transition fallback=move || logs_table_skeleton()>
                    {move || {
                        failure
                            .get()
                            .map(|e| {
                                view! {
                                    <ErrorCard
                                        message=e.message.clone()
                                        request_id=e.request_id.clone()
                                        on_retry=Box::new(move || logs_resource.refetch())
                                    />
                                }
                                    .into_any()
                            })
                            .unwrap_or_else(|| ().into_any())
                    }} // Nested Shows keep the table (and therefore the <For>) at
                    // a fixed position: while the row set stays non-empty the
                    // component is not rebuilt, so keyed diffing applies.
                    <Show when=move || failure.get().is_none()>
                        <Show
                            when=move || rows.with(|r| !r.is_empty())
                            fallback=move || {
                                view! {
                                    <div class="p-12 text-center text-gray-400 dark:text-ink-500 text-sm">
                                        {t!(LogNoData)}
                                    </div>
                                }
                            }
                        >
                            <div class="overflow-x-auto">
                                <table class="w-full text-sm">
                                    <thead>
                                        <tr class=CLASS_BORDER_B>
                                            <th class=format!(
                                                "px-6 py-3 text-left {} font-medium whitespace-nowrap",
                                                CLASS_TEXT_MUTED,
                                            )>{t!(CreatedAt)}</th>
                                            <th class=format!(
                                                "px-6 py-3 text-left {} font-medium whitespace-nowrap",
                                                CLASS_TEXT_MUTED,
                                            )>{t!(Providers)}</th>
                                            <th class=format!(
                                                "px-6 py-3 text-left {} font-medium whitespace-nowrap",
                                                CLASS_TEXT_MUTED,
                                            )>{t!(Models)}</th>
                                            <th class=format!(
                                                "px-6 py-3 text-left {} font-medium whitespace-nowrap",
                                                CLASS_TEXT_MUTED,
                                            )>{t!(LogLatency)}</th>
                                            <th class=format!(
                                                "px-6 py-3 text-left {} font-medium whitespace-nowrap",
                                                CLASS_TEXT_MUTED,
                                            )>{t!(LogInput)}</th>
                                            <th class=format!(
                                                "px-6 py-3 text-left {} font-medium whitespace-nowrap",
                                                CLASS_TEXT_MUTED,
                                            )>{t!(LogOutput)}</th>
                                            <th class=format!(
                                                "px-6 py-3 text-left {} font-medium whitespace-nowrap",
                                                CLASS_TEXT_MUTED,
                                            )>{t!(LogClientIp)}</th>
                                            <th class=format!(
                                                "px-6 py-3 text-center {} font-medium whitespace-nowrap",
                                                CLASS_TEXT_MUTED,
                                            )>{t!(TableStatus)}</th>
                                        </tr>
                                    </thead>
                                    <tbody>
                                        <For
                                            each=move || rows.get()
                                            key=|entry| entry.request_id.clone()
                                            let:entry
                                        >
                                            {{
                                                let e = entry.clone();
                                                let created_at = timestamp_str(e.timestamp);
                                                let latency = latency_s(e.latency_ms);
                                                let provider_name = e.provider_name.clone();
                                                let model_name = e.model_name.clone();
                                                let is_streaming = e.is_streaming;
                                                let ttft_ms = e.time_to_first_token_ms;
                                                let prompt = e.prompt_tokens.unwrap_or(0);
                                                let cached = e.cached_tokens.unwrap_or(0);
                                                let completion = e.completion_tokens.unwrap_or(0);
                                                let client_ip = e.client_ip.clone();
                                                let status = e.status.clone();
                                                let cls = match status.parse::<u16>() {
                                                    Ok(code) if code >= 400 => CLASS_PILL_RED,
                                                    Ok(_) => CLASS_PILL_GREEN,
                                                    Err(_) => grey_pill(),
                                                };
                                                // One pointer copy, then the values the closures below read.
                                                // An `Arc` is captured whole rather than field by field, so a
                                                // closure that read `e.is_streaming` would take the row with it.
                                                // The backend stores "pending" for in-flight or aborted
                                                // rows, so a non-numeric status is unknown, not a success.
                                                view! {
                                                    <tr
                                                        class="odd:bg-gray-50 dark:odd:bg-ink-900/50 cursor-pointer hover:bg-gray-100 dark:hover:bg-ink-800/50"
                                                        on:click=move |_| detail_item.set(Some((*entry).clone()))
                                                    >
                                                        <td class="px-6 py-4 text-gray-400 dark:text-ink-500 text-sm">
                                                            {created_at.clone()}
                                                        </td>
                                                        <td class="px-6 py-4 text-gray-800 dark:text-ink-200 font-medium whitespace-nowrap">
                                                            {provider_name.clone()}
                                                        </td>
                                                        <td class="px-6 py-4 text-gray-600 dark:text-ink-400 whitespace-nowrap">
                                                            {model_name.clone()}
                                                        </td>
                                                        <td class="px-6 py-4 whitespace-nowrap">
                                                            <div class="flex items-center gap-1">
                                                                <span class=format!(
                                                                    "inline-flex items-center gap-1 px-2 py-0.5 rounded-full text-xs font-medium {}",
                                                                    CLASS_PILL_BLUE,
                                                                )>{format!("{:.2}s", latency)}</span>
                                                                <Show
                                                                    when=move || is_streaming
                                                                    fallback=move || {
                                                                        view! {
                                                                            <i class="fas fa-box text-xs text-gray-300 dark:text-ink-600"></i>
                                                                        }
                                                                    }
                                                                >
                                                                    {{
                                                                        let ttft = ttft_ms.unwrap_or(0);
                                                                        let ttft_s = latency_s(ttft);
                                                                        view! {
                                                                            <span class=format!(
                                                                                "inline-flex items-center gap-1 px-2 py-0.5 rounded-full text-xs font-medium {}",
                                                                                ttft_pill(ttft_s),
                                                                            )>
                                                                                <i class="fas fa-bolt text-xs"></i>
                                                                                {format!("{:.2}s", ttft_s)}
                                                                            </span>
                                                                        }
                                                                    }}
                                                                </Show>
                                                            </div>
                                                        </td>
                                                        <td class="px-6 py-4 whitespace-nowrap">
                                                            <span class="text-gray-800 dark:text-ink-200 font-medium">
                                                                {prompt}
                                                            </span>
                                                            {if cached > 0 {
                                                                view! {
                                                                    <span class=format!(
                                                                        "inline-flex ml-1 px-1.5 py-0.5 rounded text-xs font-medium {}",
                                                                        grey_pill(),
                                                                    )>{cached}</span>
                                                                }
                                                                    .into_any()
                                                            } else {
                                                                ().into_any()
                                                            }}
                                                        </td>
                                                        <td class="px-6 py-4 text-gray-800 dark:text-ink-200 font-medium whitespace-nowrap">
                                                            {completion}
                                                        </td>
                                                        <td class="px-6 py-4 text-gray-400 dark:text-ink-500 text-xs font-mono whitespace-nowrap">
                                                            {client_ip.clone().unwrap_or_else(|| "-".to_string())}
                                                        </td>
                                                        <td class="px-6 py-4 text-center whitespace-nowrap">
                                                            <span class=format!(
                                                                "inline-block px-2 py-1 rounded-full text-xs font-medium {}",
                                                                cls,
                                                            )>{status.clone()}</span>
                                                        </td>
                                                    </tr>
                                                }
                                            }}
                                        </For>
                                    </tbody>
                                </table>
                            </div>
                            <PaginationBar page total_signal=total per_page />
                        </Show>
                    </Show>
                </Transition>
            </div>
        </div>

        {move || {
            detail_item
                .get()
                .map(|item| {
                    view! {
                        <ModalShell
                            on_close=move || detail_item.set(None)
                            title=ts!(LogDetail)
                            card_class="max-w-2xl"
                        >
                            <div class=CLASS_DETAIL_DIVIDER>
                                <DetailRow label=ts!(CreatedAt)>
                                    <span class=CLASS_DETAIL_VALUE_MONO>
                                        {timestamp_str(item.timestamp)}
                                    </span>
                                </DetailRow>
                                <DetailRow label=ts!(Providers)>
                                    <span class=CLASS_DETAIL_VALUE>{item.provider_name}</span>
                                </DetailRow>
                                <DetailRow label=ts!(Models)>
                                    <span class=CLASS_DETAIL_VALUE>{item.model_name}</span>
                                </DetailRow>
                                <DetailRow label=ts!(LogEndpoint)>
                                    <span class=CLASS_DETAIL_VALUE_MONO>{item.endpoint}</span>
                                </DetailRow>
                                <DetailRow label=ts!(UpstreamModel)>
                                    <span class=CLASS_DETAIL_VALUE>{item.upstream_model}</span>
                                </DetailRow>
                                <DetailRow label=ts!(UpstreamRequestId)>
                                    <span class=CLASS_DETAIL_VALUE_MONO>
                                        {item
                                            .upstream_request_id
                                            .clone()
                                            .unwrap_or_else(|| "-".to_string())}
                                    </span>
                                </DetailRow>
                                <DetailRow label=ts!(LogProviderType)>
                                    <span class=CLASS_DETAIL_VALUE>{item.provider_type}</span>
                                </DetailRow>
                                <DetailRow label=ts!(LogApiKeyName)>
                                    <span class=CLASS_DETAIL_VALUE>
                                        {item.api_key_name.unwrap_or_default()}
                                    </span>
                                </DetailRow>
                                <DetailRow label=ts!(LogTransportType)>
                                    <span class=CLASS_DETAIL_VALUE>
                                        {if item.is_streaming {
                                            "Streaming".to_string()
                                        } else {
                                            "Non-streaming".to_string()
                                        }}
                                    </span>
                                </DetailRow>
                                <DetailRow label=ts!(LogLatency)>
                                    <span class=CLASS_DETAIL_VALUE_MONO>
                                        {format!("{:.2}s", latency_s(item.latency_ms))}
                                    </span>
                                </DetailRow>
                                <DetailRow label=ts!(LogTtft)>
                                    <span class=CLASS_DETAIL_VALUE_MONO>
                                        {item
                                            .time_to_first_token_ms
                                            .map(|v| format!("{:.2}s", latency_s(v)))
                                            .unwrap_or_default()}
                                    </span>
                                </DetailRow>
                                <DetailRow label=ts!(LogInput)>
                                    <span class=CLASS_DETAIL_VALUE_MONO>
                                        {item.prompt_tokens.unwrap_or(0).to_string()}
                                    </span>
                                </DetailRow>
                                <DetailRow label=ts!(LogCachedTokens)>
                                    <span class=CLASS_DETAIL_VALUE_MONO>
                                        {item.cached_tokens.unwrap_or(0).to_string()}
                                    </span>
                                </DetailRow>
                                <DetailRow label=ts!(LogOutput)>
                                    <span class=CLASS_DETAIL_VALUE_MONO>
                                        {item.completion_tokens.unwrap_or(0).to_string()}
                                    </span>
                                </DetailRow>
                                <DetailRow label=ts!(LogTotalTokens)>
                                    <span class=CLASS_DETAIL_VALUE_MONO>
                                        {item.total_tokens.unwrap_or(0).to_string()}
                                    </span>
                                </DetailRow>
                                <DetailRow label=ts!(LogClientIp)>
                                    <span class=CLASS_DETAIL_VALUE_MONO>
                                        {item.client_ip.clone().unwrap_or_else(|| "-".to_string())}
                                    </span>
                                </DetailRow>
                                <DetailRow label=ts!(LogResponseSize)>
                                    <span class=CLASS_DETAIL_VALUE_MONO>
                                        {item
                                            .response_body_size
                                            .map(|v| format!("{} B", v))
                                            .unwrap_or_default()}
                                    </span>
                                </DetailRow>
                                <DetailRow label=ts!(TableStatus)>
                                    <span class=CLASS_DETAIL_VALUE_MONO>{item.status}</span>
                                </DetailRow>
                                {item
                                    .error_message
                                    .clone()
                                    .map(|msg| {
                                        view! {
                                            <DetailRow
                                                label=ts!(LogErrorMessage)
                                                value_class=CLASS_DETAIL_VALUE_PLAIN
                                            >
                                                <span class="text-sm text-right ml-4 text-red-600 dark:text-red-400 break-all max-w-[60%]">
                                                    {msg}
                                                </span>
                                            </DetailRow>
                                        }
                                    })}
                            </div>
                        </ModalShell>
                    }
                })
        }}
    }
}
