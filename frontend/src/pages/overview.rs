use leptos::prelude::*;

use crate::api::{self, BucketEntry};
use crate::components::error_display::ErrorCard;
use crate::components::line_chart::{ChartSeries, LineChart};
use crate::components::pie_chart::{PieChart, PieData};
use crate::components::skeleton::overview_skeleton;
use crate::components::style::{CLASS_CARD, CLASS_TEXT_MUTED};
use crate::components::use_page_title;
use crate::time_utils::{clamp_range, date_str_to_ts, midnight_ts, now_timestamp, ts_to_date_str};
use crate::{t, tr};

/// Local midnight of the day `ts` falls in, as an epoch second.
///
/// `scratch` is reused across the whole pass: these helpers walk a year of
/// days at a time, and building two `Date`s per bucket made that the most
/// expensive part of rendering a chart. It is left holding whatever the last
/// call set, so callers must not read it.
fn local_midnight(ts: i64, scratch: &js_sys::Date) -> i64 {
    scratch.set_time((ts as f64) * 1000.0);
    // js_sys has no combined setHours(h, m, s, ms), so it is four calls.
    scratch.set_hours(0);
    scratch.set_minutes(0);
    scratch.set_seconds(0);
    scratch.set_milliseconds(0);
    (scratch.get_time() / 1000.0) as i64
}

fn aggregate_daily(buckets: &[BucketEntry]) -> Vec<BucketEntry> {
    let scratch = js_sys::Date::new(&0.0_f64.into());
    let mut daily: Vec<BucketEntry> = Vec::new();
    for b in buckets {
        let day_ts = local_midnight(b.timestamp, &scratch);
        if let Some(last) = daily.last_mut()
            && (last.timestamp - day_ts).abs() < 1
        {
            last.count += b.count;
        } else {
            daily.push(BucketEntry {
                timestamp: day_ts,
                count: b.count,
            });
        }
    }
    daily
}

/// Advances `cur` to the next local midnight. Uses the calendar date rather
/// than a fixed 86400s step so DST days (23h/25h) stay aligned with
/// `aggregate_daily`'s local-midnight bucket keys.
fn next_local_midnight(cur: i64, scratch: &js_sys::Date) -> i64 {
    scratch.set_time((cur as f64) * 1000.0);
    // `set_date` rolls over months on its own, the way
    // `new_with_year_month_day` did.
    scratch.set_date(scratch.get_date() + 1);
    scratch.set_hours(0);
    scratch.set_minutes(0);
    scratch.set_seconds(0);
    scratch.set_milliseconds(0);
    (scratch.get_time() / 1000.0) as i64
}

/// Upper bound on filled day buckets. A start date typed far in the past
/// (e.g. `0001-01-01`) would otherwise make the fill loop iterate hundreds of
/// thousands of times and freeze the page; beyond the cap the raw daily data
/// is returned un-filled.
const MAX_FILLED_DAYS: usize = 1000;

fn fill_daily_range(daily: &[BucketEntry], start_ts: i64, end_ts: i64) -> Vec<BucketEntry> {
    let scratch = js_sys::Date::new(&0.0_f64.into());
    let start_day_ts = local_midnight(start_ts, &scratch);
    let end_day_ts = local_midnight(end_ts, &scratch);

    let span_days = ((end_day_ts - start_day_ts) / 86400).max(0) as usize + 1;
    if span_days > MAX_FILLED_DAYS {
        return daily.to_vec();
    }

    let mut result = Vec::new();
    let mut i = 0;
    let mut cur = start_day_ts;
    while cur <= end_day_ts {
        if i < daily.len() && (daily[i].timestamp - cur).abs() < 1 {
            result.push(daily[i].clone());
            i += 1;
        } else {
            result.push(BucketEntry {
                timestamp: cur,
                count: 0,
            });
        }
        cur = next_local_midnight(cur, &scratch);
    }
    result
}

#[component]
fn StatCard(
    icon: &'static str,
    icon_bg: &'static str,
    value: String,
    label: impl IntoView,
) -> impl IntoView {
    view! {
        <div class="bg-white dark:bg-ink-900 rounded-xl p-6 flex items-center gap-4 shadow-sm">
            <div class=format!(
                "w-14 h-14 rounded-full flex items-center justify-center text-xl {}",
                icon_bg,
            )>
                <i class=format!("fas {}", icon)></i>
            </div>
            <div>
                <div class="text-3xl font-bold text-gray-800 dark:text-ink-100">{value}</div>
                <div class=format!("text-sm {}", CLASS_TEXT_MUTED)>{label}</div>
            </div>
        </div>
    }
}

#[component]
fn TabButton(
    active: Signal<bool>,
    on_click: impl Fn() + 'static,
    label: impl IntoView,
) -> impl IntoView {
    view! {
        <button
            class=move || {
                if active.get() {
                    "px-4 py-1.5 text-sm font-medium rounded-lg \
                      bg-indigo-600 text-white shadow-sm cursor-pointer"
                } else {
                    "px-4 py-1.5 text-sm font-medium rounded-lg \
                      bg-gray-100 dark:bg-ink-800 \
                      text-gray-600 dark:text-ink-300 \
                      hover:bg-gray-200 dark:hover:bg-ink-700 cursor-pointer"
                }
            }
            on:click=move |_| on_click()
        >
            {label}
        </button>
    }
}

#[component]
pub fn Overview() -> impl IntoView {
    use_page_title(move || format!("{} - Ait", t!(Overview)()));

    let now = now_timestamp();
    let today = midnight_ts(now);
    // exclusive backend bound (< end_ts), ~1s gap at 23:59:59 is negligible
    let default_end = today + 86399;
    let default_start = today - 6 * 86400;

    let (start_ts, set_start_ts) = signal(default_start);
    let (end_ts, set_end_ts) = signal(default_end);
    let (left_tab, set_left_tab) = signal(0usize);
    let (right_tab, set_right_tab) = signal(0usize);

    /// The range the dashboard is showing, and whether the pull has to bypass
    /// the response cache.
    ///
    /// Every re-run of the resource below is an explicit user action - a new
    /// range, the refresh button, a retry - so `force` only has to start out
    /// false, for the first pull after the page is mounted, and can stay set
    /// afterwards. The reset used to happen inside the future, which left the
    /// flag owned by two execution contexts and let a retry be served from the
    /// cache instead of refetching.
    #[derive(Clone, Copy)]
    struct AppliedRange {
        start: i64,
        end: i64,
        force: bool,
    }
    let applied = RwSignal::new(AppliedRange {
        start: default_start,
        end: default_end,
        force: false,
    });

    let overview_resource: LocalResource<Result<api::OverviewStats, api::ApiError>> =
        LocalResource::new(move || {
            let range = applied.get();
            async move { api::fetch_overview_stats(range.start, range.end, range.force).await }
        });

    // Clamp the range, mirror it into the date inputs and pull it.
    let apply_range = move |start: i64, end: i64| {
        let now = now_timestamp();
        let (start, end) = clamp_range(start, end, now);
        set_start_ts.set(start);
        set_end_ts.set(end);
        applied.set(AppliedRange {
            start,
            end,
            force: true,
        });
    };

    let on_start_date = move |ev: leptos::ev::Event| {
        let val = event_target_value(&ev);
        if let Some(ts) = date_str_to_ts(&val) {
            apply_range(ts, end_ts.get_untracked());
        }
    };

    let on_end_date = move |ev: leptos::ev::Event| {
        let val = event_target_value(&ev);
        if let Some(ts) = date_str_to_ts(&val) {
            apply_range(start_ts.get_untracked(), ts);
        }
    };

    // Re-pull the range that is already applied.
    let refresh = move || apply_range(start_ts.get_untracked(), end_ts.get_untracked());

    // One clone per update instead of one per consumer. `LocalResource::get()`
    // deep-clones the payload - four Vecs and nine scalars - and there are
    // seven consumers below, each of which used to take its own copy on every
    // update. Sharing an `Arc` makes every later read copy a pointer.
    // `new_with_compare` because `OverviewStats` is not `PartialEq`, and a
    // reload of the resource always has to reach the memos below even when
    // the numbers happen to repeat.
    let loaded: Signal<Option<Result<std::sync::Arc<api::OverviewStats>, api::ApiError>>> =
        Memo::new_with_compare(
            move |_| overview_resource.get().map(|r| r.map(std::sync::Arc::new)),
            |_, _| true,
        )
        .into();

    // The server clamps the requested range to the retention window, which
    // can be narrower than anything the picker allows. Mirror what it actually
    // aggregated back into the inputs: otherwise the pickers and the charts
    // describe different windows, and a refresh looks like it silently moved
    // the dates. Safe to write here - the pull above keys off `applied`, not
    // off these two signals, so this cannot trigger a refetch.
    Effect::new(move |_| {
        let Some(Ok(data)) = loaded.get() else {
            return;
        };
        // Compared as dates, not instants. The server clamps the end to
        // now + 3600, and that instant can land after local midnight - the
        // picker only shows a date, so writing the instant back would move a
        // 23:59 choice to the next day.
        if ts_to_date_str(start_ts.get_untracked()) != ts_to_date_str(data.range_start) {
            set_start_ts.set(data.range_start);
        }
        if ts_to_date_str(end_ts.get_untracked()) != ts_to_date_str(data.range_end) {
            set_end_ts.set(data.range_end);
        }
    });

    // Daily buckets are computed once each and shared by the axis/line memos
    // below; `fill_daily_range` walks every day, so doing it four times would
    // quadruple that cost for no benefit.
    let daily_requests: Signal<Vec<BucketEntry>> = Memo::new(move |_| {
        loaded
            .get()
            .and_then(|r| r.ok())
            .map(|data| {
                fill_daily_range(
                    &aggregate_daily(&data.request_buckets),
                    data.range_start,
                    data.range_end,
                )
            })
            .unwrap_or_default()
    })
    .into();

    let daily_tokens: Signal<Vec<BucketEntry>> = Memo::new(move |_| {
        loaded
            .get()
            .and_then(|r| r.ok())
            .map(|data| {
                fill_daily_range(
                    &aggregate_daily(&data.token_buckets),
                    data.range_start,
                    data.range_end,
                )
            })
            .unwrap_or_default()
    })
    .into();

    let req_x_data: Signal<Vec<String>> = Memo::new(move |_| {
        daily_requests
            .get()
            .iter()
            .map(|r| ts_to_date_str(r.timestamp))
            .collect::<Vec<_>>()
    })
    .into();

    let req_series: Signal<Vec<ChartSeries>> = Memo::new(move |_| {
        vec![ChartSeries {
            name: "Requests".to_string(),
            data: daily_requests
                .get()
                .iter()
                .map(|r| r.count as f64)
                .collect(),
        }]
    })
    .into();

    let tok_x_data: Signal<Vec<String>> = Memo::new(move |_| {
        daily_tokens
            .get()
            .iter()
            .map(|r| ts_to_date_str(r.timestamp))
            .collect::<Vec<_>>()
    })
    .into();

    let tok_series: Signal<Vec<ChartSeries>> = Memo::new(move |_| {
        vec![ChartSeries {
            name: "Tokens".to_string(),
            data: daily_tokens.get().iter().map(|r| r.count as f64).collect(),
        }]
    })
    .into();

    let model_pie_data: Signal<Vec<PieData>> = Memo::new(move |_| {
        loaded
            .get()
            .and_then(|r| r.ok())
            .map(|data| {
                data.model_dist
                    .iter()
                    .map(|m| PieData {
                        name: m.model.clone(),
                        value: m.count as f64,
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    })
    .into();

    let token_pie_data: Signal<Vec<PieData>> = Memo::new(move |_| {
        loaded
            .get()
            .and_then(|r| r.ok())
            .map(|data| {
                data.token_dist
                    .iter()
                    .map(|e| PieData {
                        name: e.category.clone(),
                        value: e.count as f64,
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    })
    .into();

    let has_chart_data = Memo::new(move |_| loaded.get().is_some_and(|r| r.is_ok()));

    let content = move || {
        match loaded.get() {
            None => overview_skeleton().into_any(),
            Some(Err(e)) => {
                view! {
                    <ErrorCard
                        message=e.message.clone()
                        request_id=e.request_id.clone()
                        on_retry=Box::new(refresh)
                    />
                }
            }
            .into_any(),
        Some(Ok(data)) => view! {
            <div class="grid grid-cols-1 sm:grid-cols-3 gap-6">
                <StatCard
                    icon="fa-server"
                    icon_bg="bg-indigo-100 text-indigo-600 dark:bg-indigo-900 dark:text-indigo-400"
                    value=data.provider_count.to_string()
                    label=t!(Providers)
                />
                <StatCard
                    icon="fa-arrow-right-arrow-left"
                    icon_bg="bg-amber-100 text-amber-600 dark:bg-amber-900 dark:text-amber-400"
                    value=data.api_request_count.to_string()
                    label=t!(ApiRequestCount)
                />
                <StatCard
                    icon="fa-gauge-high"
                    icon_bg="bg-teal-100 text-teal-600 dark:bg-teal-900 dark:text-teal-400"
                    value=format!("{:.2}", data.rpm)
                    // Keeping RPM/TPM as plain-text per convention
                    // (i18n keys exist but are intentionally unused)
                    label="RPM"
                />
            </div>
            <div class="grid grid-cols-1 sm:grid-cols-3 gap-6">
                <StatCard
                    icon="fa-cube"
                    icon_bg="bg-green-100 text-green-600 dark:bg-green-900 dark:text-green-400"
                    value=data.model_count.to_string()
                    label=t!(Models)
                />
                <StatCard
                    icon="fa-code"
                    icon_bg="bg-pink-100 text-pink-600 dark:bg-pink-900 dark:text-pink-400"
                    value=data.token_consumption.to_string()
                    label=t!(TokenConsumption)
                />
                <StatCard
                    icon="fa-fire"
                    icon_bg="bg-red-100 text-red-600 dark:bg-red-900 dark:text-red-400"
                    value=format!("{:.2}", data.tpm)
                    // Keeping RPM/TPM as plain-text per convention
                    // (i18n keys exist but are intentionally unused)
                    label="TPM"
                />
            </div>
        }
        .into_any(),
        }
    };

    let greeting = move || {
        let user_name = loaded
            .get()
            .and_then(|r| r.ok())
            .and_then(|data| data.username.clone())
            .unwrap_or_else(|| "Welcome".to_string());
        tr!(Greeting, &[("username", &user_name)])()
    };

    let start_str = Signal::derive(move || {
        let t = start_ts.get();
        if t == 0 {
            String::new()
        } else {
            ts_to_date_str(t)
        }
    });
    let end_str = Signal::derive(move || {
        let t = end_ts.get();
        if t == 0 {
            String::new()
        } else {
            ts_to_date_str(t)
        }
    });

    view! {
        <div class="space-y-6 sm:space-y-8">
            <div class="flex flex-col sm:flex-row items-start sm:items-center justify-between gap-4">
                <h2 class="text-xl font-semibold text-gray-800 dark:text-ink-200">{greeting}</h2>
                <div class="flex flex-wrap items-center gap-2">
                    <button
                        class="px-3 py-1.5 text-sm font-medium rounded-lg bg-gray-100 dark:bg-ink-800 \
                        text-gray-600 dark:text-ink-300 \
                        hover:bg-gray-200 dark:hover:bg-ink-700 cursor-pointer"
                        on:click=move |_| {
                            let now = now_timestamp();
                            let today = midnight_ts(now);
                            apply_range(today - 6 * 86400, now);
                        }
                    >
                        {t!(Last7Days)}
                    </button>
                    <button
                        class="px-3 py-1.5 text-sm font-medium rounded-lg bg-gray-100 dark:bg-ink-800 \
                        text-gray-600 dark:text-ink-300 \
                        hover:bg-gray-200 dark:hover:bg-ink-700 cursor-pointer"
                        on:click=move |_| {
                            let now = now_timestamp();
                            let today = midnight_ts(now);
                            apply_range(today - 29 * 86400, now);
                        }
                    >
                        {t!(Last30Days)}
                    </button>
                    <div class="flex items-center border rounded-lg bg-white dark:bg-ink-800 \
                    border-gray-300 dark:border-ink-600 overflow-hidden">
                        <input
                            type="date"
                            id="filter-start-date"
                            name="filter-start-date"
                            aria-label=t!(StartDate)
                            prop:value=move || start_str.get()
                            class="px-2 py-1.5 text-sm border-0 bg-transparent \
                            text-gray-700 dark:text-ink-200 cursor-pointer \
                            focus:ring-0 focus:outline-none"
                            on:change=on_start_date
                        />
                        <span class="px-1 text-gray-400 dark:text-ink-500 select-none">-</span>
                        <input
                            type="date"
                            id="filter-end-date"
                            name="filter-end-date"
                            aria-label=t!(EndDate)
                            prop:value=move || end_str.get()
                            class="px-2 py-1.5 text-sm border-0 bg-transparent \
                            text-gray-700 dark:text-ink-200 cursor-pointer \
                            focus:ring-0 focus:outline-none"
                            on:change=on_end_date
                        />
                    </div>
                    <button
                        class="p-2 rounded-lg bg-gray-100 dark:bg-ink-800 \
                        text-gray-600 dark:text-ink-300 \
                        hover:bg-gray-200 dark:hover:bg-ink-700 cursor-pointer"
                        on:click=move |_| refresh()
                    >
                        <i class="fas fa-sync-alt"></i>
                    </button>
                </div>
            </div>
            {content}
            <Show when=move || has_chart_data.get()>
                <div class="grid grid-cols-1 lg:grid-cols-2 gap-6">
                    <div class=format!("{} p-6", CLASS_CARD)>
                        <div class="flex items-center gap-2 mb-4">
                            <TabButton
                                active=Signal::derive(move || left_tab.get() == 0)
                                on_click={
                                    let l = set_left_tab;
                                    move || l.set(0)
                                }
                                label=t!(ApiRequestCountTrendingTableTitle)
                            />
                            <TabButton
                                active=Signal::derive(move || left_tab.get() == 1)
                                on_click={
                                    let l = set_left_tab;
                                    move || l.set(1)
                                }
                                label=t!(ModelDistribution)
                            />
                        </div>
                        // One chart at a time. Both used to stay mounted and
                        // hidden with `display: none`, which kept four ECharts
                        // instances and four ResizeObservers alive to show two
                        // charts - and a hidden ECharts instance still polls.
                        <Show
                            when=move || left_tab.get() == 0
                            fallback=move || {
                                view! { <PieChart id="chart-left-pie" data=model_pie_data /> }
                            }
                        >
                            <LineChart
                                id="chart-left-line"
                                x_data=req_x_data
                                series_list=req_series
                            />
                        </Show>
                    </div>
                    <div class=format!("{} p-6", CLASS_CARD)>
                        <div class="flex items-center gap-2 mb-4">
                            <TabButton
                                active=Signal::derive(move || right_tab.get() == 0)
                                on_click={
                                    let l = set_right_tab;
                                    move || l.set(0)
                                }
                                label=t!(TokenConsumptionTrendingTableTitle)
                            />
                            <TabButton
                                active=Signal::derive(move || right_tab.get() == 1)
                                on_click={
                                    let l = set_right_tab;
                                    move || l.set(1)
                                }
                                label=t!(TokenDistribution)
                            />
                        </div>
                        <Show
                            when=move || right_tab.get() == 0
                            fallback=move || {
                                view! { <PieChart id="chart-right-pie" data=token_pie_data /> }
                            }
                        >
                            <LineChart
                                id="chart-right-line"
                                x_data=tok_x_data
                                series_list=tok_series
                            />
                        </Show>
                    </div>
                </div>
            </Show>
        </div>
    }
}
