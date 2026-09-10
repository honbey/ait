use std::collections::HashMap;

use leptos::prelude::*;
use reactive_graph::traits::{Get, Read, ReadUntracked, Set, Write};
use reactive_stores::{Field, Patch, Store};

use crate::api;
use crate::api::{Model, ModelStoreFields};
use crate::components::error_display::ErrorCard;
use crate::components::modal::{DeleteConfirmModal, FormModalShell, ModalShell};
use crate::components::skeleton::table_skeleton;
use crate::components::style::{
    CLASS_BORDER_B, CLASS_DETAIL_DIVIDER, CLASS_DETAIL_VALUE_PLAIN, CLASS_DETAIL_VALUE_TAG,
    CLASS_DISABLED_INPUT, CLASS_ICON_BTN, CLASS_INPUT, CLASS_LABEL, CLASS_PAGE_TITLE,
    CLASS_TEXT_MUTED,
};
use crate::components::table::{
    DataTableCard, DetailCloseButton, DetailRow, EntityModal, ToggleField, attach_save_effect,
    provider_display_name, status_badge, timestamp_str,
};
use crate::components::toast::use_toast;
use crate::components::use_page_title;
use crate::{t, tr, trs, ts};

#[derive(Store, Patch, Default)]
struct ModelsStore {
    #[store(key: String = |m: &Model| m.name.clone())]
    items: Vec<Model>,
}

type ModelModal = EntityModal<Model>;

#[component]
pub fn ModelsPage() -> impl IntoView {
    use_page_title(move || format!("{} - Ait", t!(Models)()));
    let modal = RwSignal::new(ModelModal::Closed);
    let state = Store::new(ModelsStore::default());
    // Empty string matches all providers
    let provider_filter = RwSignal::new(String::new());

    let providers_resource = LocalResource::new(|| async move {
        let providers = api::fetch_providers().await.unwrap_or_else(|e| {
            leptos::logging::warn!("failed to fetch providers: {e}");
            vec![]
        });
        providers
            .into_iter()
            .map(|p| (p.id, p.name))
            .collect::<Vec<_>>()
    });

    // One id->name map instead of cloning and linearly scanning the provider
    // list in every row.
    let provider_names = Memo::new(move |_| {
        providers_resource
            .get()
            .unwrap_or_default()
            .into_iter()
            .collect::<HashMap<String, String>>()
    });

    let models_rsc = LocalResource::new(|| async move { api::fetch_models().await });

    let _sync_store = Effect::new(move |_| {
        if let Some(Ok(items)) = models_rsc.get() {
            state.items().patch(items);
        }
    });

    let on_close = move || modal.set(ModelModal::Closed);

    let do_refetch = move || models_rsc.refetch();

    let filter_select_cls = "w-44 px-3 py-2 text-sm border border-gray-300 dark:border-ink-600 \
        rounded-lg bg-white dark:bg-ink-800 text-gray-900 dark:text-ink-100 \
        focus:ring-2 focus:ring-indigo-500 focus:border-indigo-500 outline-none";

    // The heading row carries `mb-6` because the heading cannot: it sits in a
    // flex row with the provider filter and its margin is zeroed so the two
    // align. Without it the table butts up against the heading, unlike the
    // pages whose heading sits at the root and keeps CLASS_PAGE_TITLE's margin.
    view! {
        <div class="flex items-center justify-between mb-6">
            <h1 class=CLASS_PAGE_TITLE style="margin-bottom: 0">
                {tr!(ListTitle, &[("entity", &t!(Models)())])}
            </h1>
            <select
                id="filter-provider"
                title=t!(Providers)
                class=filter_select_cls
                on:change=move |ev| provider_filter.set(event_target_value(&ev))
            >
                <option value="" selected=move || provider_filter.get().is_empty()>
                    {t!(All)}
                </option>
                {move || {
                    let current = provider_filter.get_untracked();
                    providers_resource
                        .get()
                        .map(|providers| {
                            providers
                                .iter()
                                .map(|(id, name)| {
                                    view! {
                                        <option value=id.clone() selected=current == *id>
                                            {name.clone()}
                                        </option>
                                    }
                                })
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default()
                }}
            </select>
        </div>
        <DataTableCard
            item_count=Signal::derive(move || {
                let filter = provider_filter.get();
                state
                    .items()
                    .read()
                    .iter()
                    .filter(|m| filter.is_empty() || m.provider_id == filter)
                    .count()
            })
            on_refresh=do_refetch
            on_add=move || modal.set(ModelModal::Add)
            add_label=trs!(Add, &[("entity", &ts!(Models))])
        >
            <Transition fallback=move || table_skeleton()>
                {move || match models_rsc.get() {
                    Some(Ok(_)) => {
                        view! {
                            <div class="overflow-x-auto">
                                <table class="w-full text-sm">
                                    <thead>
                                        <tr class=CLASS_BORDER_B>
                                            <th class=format!(
                                                "px-6 py-3 text-left {} font-medium",
                                                CLASS_TEXT_MUTED,
                                            )>{t!(Name)}</th>
                                            <th class=format!(
                                                "px-6 py-3 text-left {} font-medium",
                                                CLASS_TEXT_MUTED,
                                            )>{t!(Providers)}</th>
                                            <th class=format!(
                                                "px-6 py-3 text-left {} font-medium",
                                                CLASS_TEXT_MUTED,
                                            )>{t!(UpstreamModel)}</th>
                                            <th class=format!(
                                                "px-6 py-3 text-left {} font-medium",
                                                CLASS_TEXT_MUTED,
                                            )>{t!(TableStatus)}</th>
                                            <th class=format!(
                                                "px-6 py-3 text-left {} font-medium",
                                                CLASS_TEXT_MUTED,
                                            )>{t!(UpdatedAt)}</th>
                                            <th class=format!(
                                                "px-6 py-3 text-center {} font-medium",
                                                CLASS_TEXT_MUTED,
                                            )>{t!(Actions)}</th>
                                        </tr>
                                    </thead>
                                    <tbody>
                                        <For
                                            each=move || state.items()
                                            key=|row| row.clone().name().read_untracked().to_owned()
                                            let:model
                                        >
                                            {
                                                let m: Field<Model> = model.into();
                                                view! {
                                                    <Show when=move || {
                                                        provider_filter.get().is_empty()
                                                            || m.provider_id().get() == provider_filter.get()
                                                    }>
                                                        <tr class="odd:bg-gray-50 dark:odd:bg-ink-900/50">
                                                            <td class="px-6 py-4 font-medium text-gray-800 dark:text-ink-200">
                                                                {m.name().read_untracked().to_owned()}
                                                            </td>
                                                            <td class="px-6 py-4 text-gray-600 dark:text-ink-400">
                                                                {move || {
                                                                    provider_names
                                                                        .with(|names| {
                                                                            names
                                                                                .get(&m.provider_id().get())
                                                                                .cloned()
                                                                                .unwrap_or_else(|| m.provider_id().get())
                                                                        })
                                                                }}
                                                            </td>
                                                            <td class="px-6 py-4 text-gray-600 dark:text-ink-400">
                                                                {move || m.upstream_model().get()}
                                                            </td>
                                                            <td class="px-6 py-4">
                                                                {move || status_badge(m.enabled().get())}
                                                            </td>
                                                            <td class="px-6 py-4 text-gray-400 dark:text-ink-500 text-sm">
                                                                {move || timestamp_str(m.updated_at().get())}
                                                            </td>
                                                            <td class="px-6 py-4 text-center whitespace-nowrap">
                                                                <div class="flex items-center justify-center gap-3">
                                                                    <button
                                                                        class=CLASS_ICON_BTN
                                                                        on:click=move |_| { modal.set(ModelModal::Detail(m)) }
                                                                    >
                                                                        <i class="fas fa-eye text-xs"></i>
                                                                    </button>
                                                                    <button
                                                                        class=CLASS_ICON_BTN
                                                                        on:click=move |_| { modal.set(ModelModal::Edit(m)) }
                                                                    >
                                                                        <i class="fas fa-pen text-xs"></i>
                                                                    </button>
                                                                    <button
                                                                        class=CLASS_ICON_BTN
                                                                        on:click=move |_| { modal.set(ModelModal::Delete(m)) }
                                                                    >
                                                                        <i class="fas fa-trash text-xs"></i>
                                                                    </button>
                                                                </div>
                                                            </td>
                                                        </tr>
                                                    </Show>
                                                }
                                            }
                                        </For>
                                    </tbody>
                                </table>
                            </div>
                        }
                            .into_any()
                    }
                    Some(Err(ref e)) => {
                        view! {
                            <ErrorCard
                                message=e.message.clone()
                                request_id=e.request_id.clone()
                                on_retry=Box::new(do_refetch)
                            />
                        }
                            .into_any()
                    }
                    None => ().into_any(),
                }}
            </Transition>
        </DataTableCard>

        {move || match modal.get() {
            ModelModal::Add => {
                view! { <ModelFormModal providers_resource state on_refetch=do_refetch on_close /> }
                    .into_any()
            }
            ModelModal::Edit(model) => {
                view! {
                    <ModelFormModal
                        providers_resource
                        state
                        on_refetch=do_refetch
                        on_close
                        edit_model=model
                    />
                }
                    .into_any()
            }
            ModelModal::Delete(model) => {
                view! { <ModelDeleteModal model state on_close /> }.into_any()
            }
            ModelModal::Detail(model) => {
                view! { <ModelDetailModal model providers_resource on_close /> }.into_any()
            }
            ModelModal::Closed => ().into_any(),
        }}
    }
}

#[derive(Clone, Debug)]
struct ModelFormData {
    name: String,
    provider_id: String,
    upstream_model: String,
    enabled: bool,
}

#[component]
fn ModelFormModal(
    providers_resource: LocalResource<Vec<(String, String)>>,
    state: Store<ModelsStore>,
    on_refetch: impl Fn() + 'static + Clone + Send,
    on_close: impl Fn() + 'static + Clone + Send,
    #[prop(optional)] edit_model: Option<Field<Model>>,
) -> impl IntoView {
    let is_edit = edit_model.is_some();
    let edit_name = edit_model.map(|f| f.name().read_untracked().to_owned());

    let name = RwSignal::new(edit_name.clone().unwrap_or_default());
    let provider_id = RwSignal::new(
        edit_model
            .map(|f| f.provider_id().read_untracked().to_owned())
            .or_else(|| {
                providers_resource
                    .get_untracked()
                    .and_then(|providers| providers.first().map(|(id, _)| id.clone()))
            })
            .unwrap_or_default(),
    );
    // The provider list can resolve after the modal opens, leaving the signal
    // on an empty fallback: no <option> is then selected and the browser shows
    // the first one, so the DOM and the signal disagree.
    Effect::new(move |_| {
        let providers = match providers_resource.get() {
            Some(providers) => providers,
            None => return,
        };
        if let Some((first, _)) = providers.first()
            && !providers
                .iter()
                .any(|(id, _)| *id == provider_id.get_untracked())
        {
            provider_id.set(first.clone());
        }
    });
    let upstream_model = RwSignal::new(
        edit_model
            .map(|f| f.upstream_model().read_untracked().to_owned())
            .unwrap_or_default(),
    );
    let enabled = RwSignal::new(
        edit_model
            .map(|f| *f.enabled().read_untracked())
            .unwrap_or(true),
    );
    let form_error = RwSignal::new(String::new());

    let title = if is_edit {
        trs!(Edit, &[("entity", &ts!(Models))])
    } else {
        trs!(Add, &[("entity", &ts!(Models))])
    };

    let save_action: Action<ModelFormData, Result<Model, String>> = Action::new_local({
        let edit_name = edit_name.clone();
        move |input: &ModelFormData| {
            let data = input.clone();
            let edit_name = edit_name.clone();
            async move {
                if let Some(name) = &edit_name {
                    api::update_model(name, &data.provider_id, &data.upstream_model, data.enabled)
                        .await
                        .map_err(|e| e.to_string())
                } else {
                    api::create_model(
                        &data.name,
                        &data.provider_id,
                        &data.upstream_model,
                        data.enabled,
                    )
                    .await
                    .map_err(|e| e.to_string())
                }
            }
        }
    });

    let on_submitted = on_close.clone();
    let toast = use_toast();

    attach_save_effect(
        &save_action,
        edit_model,
        state.items(),
        form_error,
        on_refetch.clone(),
        move || {
            let action_label = if is_edit {
                ts!(ActionUpdated)
            } else {
                ts!(ActionCreated)
            };
            toast.success(trs!(
                EntityAction,
                &[("entity", &ts!(Models)), ("action", &action_label)]
            ));
            on_submitted();
        },
    );

    let on_submit = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        if save_action.pending().get_untracked() {
            return;
        }
        let model_name = name.get_untracked();
        let model_provider = provider_id.get_untracked();
        if model_name.is_empty() || model_provider.is_empty() {
            form_error.set(ts!(NameAndProviderIdRequired));
            return;
        }
        form_error.set(String::new());

        let model_upstream = upstream_model.get_untracked();
        let model_enabled = enabled.get_untracked();

        save_action.dispatch(ModelFormData {
            name: model_name,
            provider_id: model_provider,
            upstream_model: model_upstream,
            enabled: model_enabled,
        });
    };

    view! {
        <FormModalShell
            on_close=on_close.clone()
            title=title
            on_submit
            pending=save_action.pending()
            is_edit
            form_error
        >

            <div>
                <label for="form-name" class=CLASS_LABEL>
                    {t!(Name)}
                </label>
                <Show when=move || !is_edit>
                    <input
                        id="form-name"
                        type="text"
                        class=CLASS_INPUT
                        placeholder=ts!(Name)
                        prop:value=name
                        on:input=move |ev| name.set(event_target_value(&ev))
                    />
                </Show>
                <Show when=move || is_edit>
                    <input
                        id="form-name"
                        type="text"
                        class=CLASS_DISABLED_INPUT
                        prop:value=name
                        disabled
                    />
                </Show>
            </div>

            <div>
                <label for="form-provider" class=CLASS_LABEL>
                    {t!(Providers)}
                </label>
                <select
                    id="form-provider"
                    class=CLASS_INPUT
                    prop:value=provider_id
                    on:change=move |ev| provider_id.set(event_target_value(&ev))
                >
                    {move || {
                        let current = provider_id.get_untracked();
                        providers_resource
                            .get()
                            .map(|providers| {
                                providers
                                    .iter()
                                    .map(|(id, name)| {
                                        view! {
                                            <option value=id.clone() selected=current == *id>
                                                {name.clone()}
                                            </option>
                                        }
                                    })
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default()
                    }}
                </select>
            </div>

            <div>
                <label for="form-upstream" class=CLASS_LABEL>
                    {t!(UpstreamModel)}
                </label>
                <input
                    id="form-upstream"
                    type="text"
                    class=CLASS_INPUT
                    placeholder=ts!(UpstreamModel)
                    prop:value=upstream_model
                    on:input=move |ev| upstream_model.set(event_target_value(&ev))
                />
            </div>

            <ToggleField id="form-enabled" signal=enabled label=ts!(StatusEnabled) />
        </FormModalShell>
    }
}

/// Its own component so the delete action is created under an owner that is
/// disposed with the modal. Built inline in the page's render closure it was
/// re-created on every open and left behind in the arena.
#[component]
fn ModelDeleteModal(
    model: Field<Model>,
    state: Store<ModelsStore>,
    on_close: impl Fn() + 'static + Clone + Send,
) -> impl IntoView {
    let model_name = model.name().read_untracked().to_owned();
    let delete_action: Action<(), Result<(), String>> = Action::new_local({
        let name = model_name.clone();
        move |_: &()| {
            let n = name.clone();
            async move { api::delete_model(&n).await.map_err(|e| e.to_string()) }
        }
    });
    let on_success = {
        let retained_name = model_name.clone();
        let close = on_close.clone();
        move || {
            state.items().write().retain(|m| m.name != retained_name);
            close();
        }
    };

    view! {
        <DeleteConfirmModal
            entity_name=Box::new(t!(Models))
            item_name=model_name
            action=delete_action
            on_close
            on_success
        />
    }
}

#[component]
fn ModelDetailModal(
    model: Field<Model>,
    providers_resource: LocalResource<Vec<(String, String)>>,
    on_close: impl Fn() + 'static + Clone + Send,
) -> impl IntoView {
    let model_id = model.id().read_untracked().to_owned();
    let model_name = model.name().read_untracked().to_owned();
    let model_upstream = model.upstream_model().read_untracked().to_owned();
    let model_enabled = *model.enabled().read_untracked();
    let model_created = *model.created_at().read_untracked();
    let model_updated = *model.updated_at().read_untracked();
    let provider_name = providers_resource
        .get_untracked()
        .map(|ref pairs| {
            provider_display_name(&model.provider_id().read_untracked(), pairs).to_string()
        })
        .unwrap_or_else(|| model.provider_id().read_untracked().to_owned());

    view! {
        <ModalShell
            on_close=on_close.clone()
            title=trs!(DetailTitle, &[("entity", &ts!(Models))])
            card_class="max-w-lg"
        >
            <div class=CLASS_DETAIL_DIVIDER>
                <DetailRow label="ID".to_string()>{model_id}</DetailRow>
                <DetailRow label=ts!(Name)>{model_name}</DetailRow>
                <DetailRow label=ts!(Providers)>{provider_name}</DetailRow>
                <DetailRow label=ts!(UpstreamModel)>{model_upstream}</DetailRow>
                <DetailRow label=ts!(TableStatus) value_class=CLASS_DETAIL_VALUE_TAG>
                    {status_badge(model_enabled)}
                </DetailRow>
                <DetailRow label=ts!(CreatedAt) value_class=CLASS_DETAIL_VALUE_PLAIN>
                    {timestamp_str(model_created)}
                </DetailRow>
                <DetailRow label=ts!(UpdatedAt) value_class=CLASS_DETAIL_VALUE_PLAIN>
                    {timestamp_str(model_updated)}
                </DetailRow>
            </div>
            <DetailCloseButton on_close />
        </ModalShell>
    }
}
