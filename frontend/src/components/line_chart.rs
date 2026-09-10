use leptos::prelude::*;
use serde::Serialize;
use wasm_bindgen::prelude::*;

use crate::components::echarts;

#[derive(Clone, Serialize, PartialEq)]
pub struct ChartSeries {
    pub name: String,
    pub data: Vec<f64>,
}

fn build_line_option(
    x_data: &[String],
    series_list: &[ChartSeries],
    dark: bool,
) -> Option<JsValue> {
    let series_json: Vec<serde_json::Value> = series_list
        .iter()
        .map(|s| {
            serde_json::json!({
                "name": s.name,
                "type": "line",
                "data": s.data,
                "smooth": true,
                "symbol": "circle",
                "symbolSize": 6,
            })
        })
        .collect();

    // Dark values are the neutral `ink` ramp: same lightness as the Tailwind
    // greys they replace (see tailwind.css), blue cast removed.
    let axis_color = if dark { "#d5d5d5" } else { "#374151" };
    let split_color = if dark { "#404040" } else { "#e5e7eb" };
    let tooltip_bg = if dark { "#282828" } else { "#ffffff" };
    let tooltip_border = if dark { "#404040" } else { "#e5e7eb" };
    let tooltip_color = if dark { "#e7e7e7" } else { "#374151" };

    let option = serde_json::json!({
        "tooltip": {
            "trigger": "axis",
            "backgroundColor": tooltip_bg,
            "borderColor": tooltip_border,
            "textStyle": { "color": tooltip_color }
        },
        "grid": { "left": "5%", "right": "5%", "top": "5%", "bottom": "5%", "containLabel": true },
        "xAxis": {
            "type": "category",
            "data": x_data,
            "boundaryGap": false,
            "axisLabel": { "color": axis_color },
            "axisLine": { "lineStyle": { "color": split_color } },
            "splitLine": { "lineStyle": { "color": split_color } }
        },
        "yAxis": {
            "type": "value",
            "min": 0,
            "axisLabel": { "color": axis_color },
            "axisLine": { "show": false },
            "splitLine": { "lineStyle": { "color": split_color } }
        },
        "series": series_json,
    });

    // A panic here would abort the Effect mid-run and leave the chart showing
    // the previous option, so the failure is logged and the update skipped.
    match option.serialize(&serde_wasm_bindgen::Serializer::json_compatible()) {
        Ok(value) => Some(value),
        Err(e) => {
            leptos::logging::warn!("could not serialize line chart option: {:?}", e);
            None
        }
    }
}

#[component]
pub fn LineChart(
    id: &'static str,
    x_data: Signal<Vec<String>>,
    series_list: Signal<Vec<ChartSeries>>,
) -> impl IntoView {
    let node = NodeRef::<leptos::html::Div>::new();
    let chart = echarts::use_chart(node);
    let dark = use_context::<Memo<bool>>();

    Effect::new(move || {
        // Checked before the option is built: while ECharts is still loading
        // there is nothing to apply it to, and reading the chart first keeps
        // every data change from serializing an option nobody consumes.
        let Some(c) = chart.get() else {
            return;
        };
        let Some(option) = build_line_option(
            &x_data.get(),
            &series_list.get(),
            dark.map(|d| d.get()).unwrap_or(false),
        ) else {
            return;
        };
        c.set_option(&option);
    });

    view! { <div id=id node_ref=node class="h-64 w-full"></div> }
}
