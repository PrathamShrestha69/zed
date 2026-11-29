use std::collections::{BTreeMap, HashMap, HashSet};
use std::mem;

use anyhow::Result;
use cloud_api_client::{
    SyncedSettingsErasureScope, SyncedSettingsGroupTarget, SyncedSettingsHost, Timestamp,
    UpdateSyncedSettingsHostBody,
};
use editor::Editor;
use feature_flags::{FeatureFlagAppExt as _, FeatureFlagViewExt as _, SettingsSyncFeatureFlag};
use fs::Fs;
use gpui::{
    AnyWindowHandle, AsyncApp, DismissEvent, ElementId, Entity, EventEmitter, FocusHandle,
    Focusable, PromptLevel, ScrollHandle, Stateful, Subscription, Task, WeakEntity,
};
use settings::SettingsStore;
use settings_sync::{
    Conflict, ConflictResolution, FirstSyncChoice, FirstSyncPreview, PathMap, PauseReason,
    PendingDecision, PreviewChange, SettingsSyncEngine, SyncActivity, SyncedSettingsHistory,
    SyncedSettingsHosts, set_sync_enabled,
};
use time::{OffsetDateTime, UtcOffset};
use time_format::TimestampFormat;
use ui::{
    ModalFooter, ModalHeader, Section, SectionHeader, Tooltip, prelude::*, utils::capitalize,
};
use workspace::notifications::simple_message_notification::MessageNotification;
use workspace::{
    DismissDecision, ModalView, MultiWorkspace, MultiWorkspaceEvent, Workspace,
    with_active_or_new_workspace,
};
use zed_actions::settings_sync::OpenStatus;

use super::settings_sync_notifications::{
    NotificationSlot, dismiss_notification_slot, show_episodic_notification,
};

pub(super) struct SettingsSyncDecisionNotification;
pub(super) struct SettingsSyncOperationFailedNotification;

pub(super) fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _window, _cx| {
        workspace.register_action(|_, _: &OpenStatus, window, cx| {
            cx.defer_in(window, SettingsSyncStatusModal::open);
        });
    })
    .detach();
    cx.on_action(|_: &OpenStatus, cx| {
        with_active_or_new_workspace(cx, |_, window, cx| {
            cx.defer_in(window, SettingsSyncStatusModal::open);
        });
    });
}

pub(super) fn open_decision_modal(
    engine: Entity<SettingsSyncEngine>,
    window: Option<AnyWindowHandle>,
    cx: &mut App,
) {
    let Some(window) = window.and_then(|window| window.downcast::<MultiWorkspace>()) else {
        if engine.read(cx).pending_decision().is_some() {
            show_decision_notification(engine.downgrade(), cx);
        }
        return;
    };
    cx.defer(move |cx| {
        let shown = window.update(cx, {
            let engine = engine.clone();
            |multi_workspace, window, cx| {
                multi_workspace
                    .workspace()
                    .clone()
                    .update(cx, |workspace, cx| {
                        show_decision_modal(workspace, engine, window, cx)
                    });
            }
        });
        if shown.is_err() && engine.read(cx).pending_decision().is_some() {
            show_decision_notification(engine.downgrade(), cx);
        }
    });
}

pub(super) fn format_conflict(conflict: &Conflict) -> String {
    let changed_by = conflict
        .changed_by
        .as_ref()
        .map(|host| format!(" (changed on {host})"))
        .unwrap_or_default();
    match conflict.resolution {
        ConflictResolution::KeptRemote => {
            let kept = match &conflict.remote {
                Some(value) => format!("kept {}", format_full_value(value)),
                None => String::from("removed"),
            };
            let yours = match &conflict.local {
                Some(value) => format!("yours was {}", format_full_value(value)),
                None => String::from("you had it unset"),
            };
            format!("{kept}{changed_by}; {yours}")
        }
        ConflictResolution::KeptLocalForExclusions => {
            let remote = match &conflict.remote {
                Some(value) => format!("cloud had {}", format_full_value(value)),
                None => String::from("cloud removed it"),
            };
            format!("kept local to protect excluded settings; {remote}{changed_by}")
        }
    }
}

pub(super) fn show_operation_failure(error: &anyhow::Error, cx: &mut App) {
    log::error!("settings sync: {error:#}");
    let message = format!("Settings sync: {error:#}");
    show_episodic_notification::<SettingsSyncOperationFailedNotification, _>(
        NotificationSlot::OperationFailed,
        cx,
        move |cx| {
            let message = message.clone();
            cx.new(|cx| {
                MessageNotification::new(message.clone(), cx)
                    .show_suppress_button(false)
                    .copy_text(message)
            })
        },
    );
}

const PRIVACY_POLICY_URL: &str = "https://zed.dev/privacy-policy";
const CONSENT_SYSTEM_ID_DISCLOSURE: &str = "Zed identifies this device by its existing \
    per-machine system ID, the same ID used for telemetry and client-ban enforcement.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConsentChoice {
    Cancel,
    Enable,
}

#[derive(Clone)]
struct GroupChoice {
    target: SyncedSettingsGroupTarget,
    label: SharedString,
    confirmation_question: String,
}

struct FirstSyncOption {
    choice: FirstSyncChoice,
    local_changes: Vec<SharedString>,
    remote_changes: Vec<SharedString>,
}

#[derive(Clone)]
struct Confirmation {
    message: String,
    detail: String,
    confirm: &'static str,
}

fn conflict_revert_confirmation(
    conflicts: &[Conflict],
    confirm: &'static str,
) -> Option<Confirmation> {
    let excluded_paths = conflicts
        .iter()
        .filter(|conflict| conflict.resolution == ConflictResolution::KeptLocalForExclusions)
        .map(|conflict| conflict.path.to_string())
        .collect::<Vec<_>>();
    if excluded_paths.is_empty() {
        return None;
    }
    if let [conflict] = conflicts {
        let path = &conflict.path;
        let (message, detail) = if conflict.remote.is_some() {
            (
                format!("Use cloud value for {path}?"),
                format!(
                    "Excluded local settings under {path} will be removed from your settings.json and replaced with the cloud value."
                ),
            )
        } else {
            (
                format!("Remove {path} locally?"),
                format!(
                    "Excluded local settings under {path} will be removed from your settings.json."
                ),
            )
        };
        return Some(Confirmation {
            message,
            detail,
            confirm,
        });
    }
    let message = if conflicts
        .iter()
        .all(|conflict| conflict.resolution == ConflictResolution::KeptLocalForExclusions)
    {
        if conflicts.iter().all(|conflict| conflict.remote.is_none()) {
            String::from("Remove all conflicted settings locally?")
        } else {
            String::from("Use cloud values for all conflicts?")
        }
    } else {
        String::from("Revert all recent conflicts?")
    };
    let paths = excluded_paths.join(", ");
    let detail =
        format!("Excluded local settings under {paths} will be removed from your settings.json.");
    Some(Confirmation {
        message,
        detail,
        confirm,
    })
}

fn format_full_value(value: &serde_json::Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
}

fn format_optional_value(value: Option<&serde_json::Value>, empty: &str) -> String {
    value.map_or_else(|| String::from(empty), format_full_value)
}

fn format_changes(ops: &[PreviewChange], previous: &PathMap) -> Vec<SharedString> {
    ops.iter()
        .map(|op| {
            SharedString::from(match op {
                PreviewChange::Set { path, value } => {
                    let value = format_full_value(value);
                    match previous.get(path).map(format_full_value) {
                        Some(previous_value) => {
                            format!("change {path}: {previous_value} → {value}")
                        }
                        None => format!("add {path} = {value}"),
                    }
                }
                PreviewChange::Delete { path } => {
                    let previous_value = previous
                        .get(path)
                        .map(format_full_value)
                        .unwrap_or_default();
                    format!("remove {path} (was {previous_value})")
                }
                PreviewChange::DeleteExcluded { path } => {
                    format!("remove {path} (excluded; value redacted)")
                }
            })
        })
        .collect::<Vec<_>>()
}

fn show_decision_notification(engine: WeakEntity<SettingsSyncEngine>, cx: &mut App) {
    show_episodic_notification::<SettingsSyncDecisionNotification, _>(
        NotificationSlot::Decision,
        cx,
        move |cx| {
            let engine = engine.clone();
            cx.new(|cx| {
                MessageNotification::new("Settings sync is waiting for your choice", cx)
                    .show_suppress_button(false)
                    .primary_message("Review")
                    .primary_on_click(move |window, cx| {
                        if let Some(engine) = engine.upgrade() {
                            open_decision_modal(engine, Some(window.window_handle()), cx);
                        }
                    })
            })
        },
    );
}

fn show_decision_modal(
    workspace: &mut Workspace,
    engine: Entity<SettingsSyncEngine>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if engine.read(cx).pending_decision().is_none()
        || workspace
            .active_modal::<SettingsSyncDecisionModal>(cx)
            .is_some()
    {
        return;
    }
    let status_modal = workspace.active_modal::<SettingsSyncStatusModal>(cx);
    if workspace.has_active_modal(window, cx) && status_modal.is_none() {
        show_decision_notification(engine.downgrade(), cx);
        return;
    }
    if let Some(error) = status_modal.and_then(|modal| modal.read(cx).operation_error.clone()) {
        show_operation_failure(&anyhow::Error::msg(error), cx);
    }
    dismiss_notification_slot(NotificationSlot::Decision, cx);
    workspace.toggle_modal(window, cx, |window, cx| {
        SettingsSyncDecisionModal::new(engine, window, cx)
    });
}

fn watch_exclusions<M: 'static>(
    cx: &mut Context<M>,
    exclusions: impl Fn(&mut M) -> &mut Vec<String> + 'static,
) -> (Vec<String>, Subscription) {
    let subscription = cx.observe_global::<SettingsStore>(move |modal, cx| {
        *exclusions(modal) = settings_sync::effective_exclusions(cx);
        cx.notify();
    });
    (settings_sync::effective_exclusions(cx), subscription)
}

fn dismiss_on_workspace_change<M: EventEmitter<DismissEvent> + 'static>(
    window: &Window,
    cx: &mut Context<M>,
    on_change: impl Fn(&mut M) + 'static,
) -> Option<Subscription> {
    window
        .root::<MultiWorkspace>()
        .flatten()
        .map(|multi_workspace| {
            cx.subscribe(&multi_workspace, move |modal, _, event, cx| {
                if let MultiWorkspaceEvent::ActiveWorkspaceChanged { .. } = event {
                    on_change(modal);
                    cx.emit(DismissEvent);
                }
            })
        })
}

fn preserve_or_first<T, U: PartialEq>(
    items: &[T],
    current: Option<U>,
    extract: impl Fn(&T) -> U,
) -> Option<U> {
    current
        .filter(|selected| items.iter().any(|item| extract(item) == *selected))
        .or_else(|| items.first().map(&extract))
}

fn step_selection<T>(items: &[T], is_current: impl Fn(&T) -> bool, delta: isize) -> Option<&T> {
    let count = items.len();
    if count == 0 {
        return None;
    }
    let current = items.iter().position(is_current).unwrap_or(0);
    let next = (current as isize + delta).rem_euclid(count as isize) as usize;
    items.get(next)
}

fn can_retry_activity(activity: SyncActivity) -> bool {
    activity == SyncActivity::Failing
        || activity == SyncActivity::Paused(PauseReason::RepeatedConflicts)
        || activity == SyncActivity::Paused(PauseReason::PendingPushLimit)
}

fn finish_operation<M: 'static>(
    modal: &WeakEntity<M>,
    error: Option<anyhow::Error>,
    cx: &mut AsyncApp,
    show_in_modal: impl FnOnce(&mut M, Option<SharedString>, &mut Context<M>),
) {
    let message = error
        .as_ref()
        .map(|error| SharedString::from(capitalize(&format!("{error:#}"))));
    let shown = modal
        .update(cx, |modal, cx| show_in_modal(modal, message, cx))
        .is_ok();
    if let Some(error) = error {
        if shown {
            log::error!("settings sync: {error:#}");
        } else {
            cx.update(|cx| show_operation_failure(&error, cx));
        }
    }
}

fn hosts_by_group(hosts: &[SyncedSettingsHost]) -> BTreeMap<&str, Vec<&SyncedSettingsHost>> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for host in hosts {
        groups.entry(host.group_id.as_str()).or_default().push(host);
    }
    groups
}

fn group_label(hosts: &[&SyncedSettingsHost]) -> String {
    hosts
        .iter()
        .map(|host| host.label.as_str())
        .collect::<Vec<_>>()
        .join(" + ")
}

fn build_group_choices(
    hosts: &[SyncedSettingsHost],
    exclude_group_id: Option<&str>,
    verb: &str,
    new_group_label: &'static str,
    new_group_question: &'static str,
) -> Vec<GroupChoice> {
    let groups = hosts_by_group(hosts)
        .into_iter()
        .filter(|(group_id, _)| exclude_group_id != Some(*group_id))
        .map(|(group_id, group_hosts)| {
            let last_synced = group_hosts
                .iter()
                .filter_map(|host| host.last_synced_at)
                .max_by_key(|time| time.0);
            (group_id, group_label(&group_hosts), last_synced)
        })
        .collect::<Vec<_>>();
    let mut choices = groups
        .iter()
        .enumerate()
        .map(|(index, (group_id, labels, last_synced_at))| {
            let same_labels = groups
                .iter()
                .filter(|(_, other, _)| other == labels)
                .count();
            let (label, confirmation_question) = if same_labels == 1 {
                (
                    format!("{verb} {labels}"),
                    format!("Move this device to sync with {labels}?"),
                )
            } else {
                let position = groups
                    .iter()
                    .take(index)
                    .filter(|(_, other, _)| other == labels)
                    .count()
                    + 1;
                let last_synced = format_last_synced(last_synced_at.as_ref());
                (
                    format!("{verb} group {position} of {same_labels}, {last_synced}: {labels}"),
                    format!("Move this device to group {position} of {same_labels} ({labels})?"),
                )
            };
            GroupChoice {
                target: SyncedSettingsGroupTarget::Existing {
                    group_id: String::from(*group_id),
                },
                label: SharedString::from(label),
                confirmation_question,
            }
        })
        .collect::<Vec<_>>();
    choices.push(GroupChoice {
        target: SyncedSettingsGroupTarget::New,
        label: SharedString::from(new_group_label),
        confirmation_question: String::from(new_group_question),
    });
    choices
}

fn move_group_choices(hosts: &[SyncedSettingsHost], group_id: &str) -> Vec<GroupChoice> {
    build_group_choices(
        hosts,
        Some(group_id),
        "Move to",
        "Move to a New Sync Group",
        "Move this device to a new sync group?",
    )
}

fn selection_button_style(selected: bool) -> ButtonStyle {
    if selected {
        ButtonStyle::Filled
    } else {
        ButtonStyle::Outlined
    }
}

#[derive(Default)]
struct ModalTabStops {
    handles: HashMap<ElementId, FocusHandle>,
    seen: HashSet<ElementId>,
    rendered: Vec<FocusHandle>,
}

impl ModalTabStops {
    fn begin_frame(&mut self) {
        self.seen.clear();
        self.rendered.clear();
    }

    fn end_frame(&mut self) {
        self.handles.retain(|id, _| self.seen.contains(id));
    }

    fn register_button(&mut self, id: &ElementId, disabled: bool, cx: &mut App) -> FocusHandle {
        self.seen.insert(id.clone());
        let handle = self
            .handles
            .entry(id.clone())
            .or_insert_with(|| cx.focus_handle())
            .clone()
            .tab_index(0)
            .tab_stop(!disabled);
        if !disabled {
            self.rendered.push(handle.clone());
        }
        handle
    }

    fn register_handle(&mut self, handle: FocusHandle) {
        self.rendered.push(handle);
    }

    fn focus_next(&self, forward: bool, fallback: &FocusHandle, window: &mut Window, cx: &mut App) {
        if self.rendered.is_empty() {
            fallback.focus(window, cx);
            return;
        }
        let current = self
            .rendered
            .iter()
            .position(|handle| handle.contains_focused(window, cx));
        let next = match current {
            Some(index) => {
                let delta = if forward { 1 } else { -1 };
                (index as isize + delta).rem_euclid(self.rendered.len() as isize) as usize
            }
            None if forward => 0,
            None => self.rendered.len() - 1,
        };
        self.rendered[next].focus(window, cx);
    }

    #[cfg(test)]
    fn handle_for(&self, id: impl Into<ElementId>) -> Option<&FocusHandle> {
        self.handles.get(&id.into())
    }
}

fn render_group_choices<V: 'static>(
    id_prefix: &'static str,
    choices: &[GroupChoice],
    selected_index: Option<usize>,
    disabled: bool,
    tab_stops: &mut ModalTabStops,
    cx: &mut Context<V>,
    on_select: impl Fn(&mut V, GroupChoice, &mut Window, &mut Context<V>) + Clone + 'static,
) -> Div {
    v_flex()
        .gap_1()
        .children(choices.iter().enumerate().map(|(index, choice)| {
            let choice = choice.clone();
            let on_select = on_select.clone();
            let text = choice.label.clone();
            sync_button(
                (id_prefix, index),
                text.clone(),
                selection_button_style(selected_index == Some(index)),
                disabled,
                tab_stops,
                cx,
                move |view, window, cx| {
                    on_select(view, choice.clone(), window, cx);
                },
            )
            .full_width()
            .truncate(true)
            .tooltip(Tooltip::text(text))
        }))
}

fn sync_button<V: 'static>(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    style: ButtonStyle,
    disabled: bool,
    tab_stops: &mut ModalTabStops,
    cx: &mut Context<V>,
    on_click: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> Button {
    let id = id.into();
    let focus_handle = tab_stops.register_button(&id, disabled, cx);
    Button::new(id, label)
        .style(style)
        .disabled(disabled)
        .tab_index(0_isize)
        .track_focus(&focus_handle)
        .on_click(cx.listener(move |view, _, window, cx| on_click(view, window, cx)))
}

fn small_button<V: 'static>(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    disabled: bool,
    tab_stops: &mut ModalTabStops,
    cx: &mut Context<V>,
    on_click: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> Button {
    sync_button(
        id,
        label,
        ButtonStyle::Outlined,
        disabled,
        tab_stops,
        cx,
        on_click,
    )
    .label_size(LabelSize::Small)
}

fn format_timestamp(timestamp: OffsetDateTime) -> String {
    time_format::format_localized_timestamp(
        timestamp,
        OffsetDateTime::now_utc(),
        UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC),
        TimestampFormat::EnhancedAbsolute,
    )
}

fn format_cloud_timestamp(timestamp: &Timestamp) -> String {
    OffsetDateTime::from_unix_timestamp(timestamp.0.timestamp())
        .map(format_timestamp)
        .unwrap_or_else(|_| timestamp.0.to_rfc3339())
}

fn format_last_synced(last_synced_at: Option<&Timestamp>) -> String {
    match last_synced_at {
        Some(time) => format!("last synced {}", format_cloud_timestamp(time)),
        None => String::from("never synced"),
    }
}

fn muted_label(text: impl Into<SharedString>) -> Label {
    Label::new(text).size(LabelSize::Small).color(Color::Muted)
}

fn code_label(text: impl Into<SharedString>, cx: &App) -> Label {
    Label::new(text).size(LabelSize::Small).buffer_font(cx)
}

fn debug_tagged(selector: &'static str, child: impl IntoElement) -> Div {
    div()
        .debug_selector(move || String::from(selector))
        .child(child)
}

fn modal_header(title: &'static str) -> ModalHeader {
    ModalHeader::new().headline(title).show_dismiss_button(true)
}

fn titled_section(title: &'static str) -> Section {
    Section::new().header(SectionHeader::new(title))
}

fn bordered_card(cx: &App) -> Div {
    v_flex()
        .p_2()
        .rounded_sm()
        .border_1()
        .border_color(cx.theme().colors().border_variant)
}

fn spaced_row() -> Div {
    h_flex().justify_between().gap_2()
}

fn modal_shell(id: &'static str, width: Rems, window: &Window, cx: &App) -> Stateful<Div> {
    let margin = window.client_inset().unwrap_or_default() * 2. + px(20.);
    let viewport = window.viewport_size();
    let rem_size = window.rem_size();
    v_flex()
        .id(id)
        .tab_group()
        .elevation_3(cx)
        .w(width
            .to_pixels(rem_size)
            .min((viewport.width - margin).max(px(0.))))
        .max_h((viewport.height - margin - rems(5.).to_pixels(rem_size)).max(px(0.)))
        .overflow_hidden()
        .debug_selector(|| String::from(id))
}

fn modal_body(id: &'static str, scroll_handle: &ScrollHandle, cx: &App) -> Stateful<Div> {
    v_flex()
        .id(id)
        .flex_1()
        .w_full()
        .min_h(rems(4.))
        .gap(DynamicSpacing::Base08.rems(cx))
        .overflow_y_scroll()
        .track_scroll(scroll_handle)
}

fn render_errors(
    errors: impl IntoIterator<Item = SharedString>,
    cx: &App,
) -> Option<Stateful<Div>> {
    let errors = errors
        .into_iter()
        .map(|error| Label::new(error).size(LabelSize::Small).color(Color::Error))
        .collect::<Vec<_>>();
    (!errors.is_empty()).then(|| {
        v_flex()
            .id("settings-sync-errors")
            .max_h(rems(8.))
            .overflow_y_scroll()
            .px(DynamicSpacing::Base12.rems(cx))
            .pb(DynamicSpacing::Base08.rems(cx))
            .debug_selector(|| String::from("settings-sync-errors"))
            .children(errors)
    })
}

fn unavailable_text(loading: bool) -> &'static str {
    if loading {
        "Loading…"
    } else {
        "Not available"
    }
}

fn render_changes(title: &'static str, changes: &[SharedString], cx: &App) -> impl IntoElement {
    v_flex()
        .gap_0p5()
        .child(muted_label(title))
        .when(changes.is_empty(), |container| {
            container.child(Label::new("No changes").size(LabelSize::Small))
        })
        .children(changes.iter().map(|change| code_label(change.clone(), cx)))
}

fn render_property(name: &'static str, value: impl Into<SharedString>) -> Div {
    h_flex()
        .gap_2()
        .items_start()
        .child(div().w(rems(9.)).flex_none().child(muted_label(name)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(Label::new(value).size(LabelSize::Small)),
        )
}

fn render_exclusions(exclusions: &[String]) -> impl IntoElement {
    v_flex()
        .gap_1()
        .debug_selector(|| String::from("settings-sync-exclusions"))
        .child(render_property("Excluded settings", exclusions.join("\n")))
        .child(muted_label(
            "Built-in exclusions also apply inside platform, release channel, and profile override scopes.",
        ))
}

struct SettingsSyncDecisionModal {
    engine: Entity<SettingsSyncEngine>,
    decision: Option<PendingDecision>,
    selected_consent_choice: ConsentChoice,
    join_group_choices: Vec<GroupChoice>,
    selected_join_group_target: Option<SyncedSettingsGroupTarget>,
    first_sync_options: Vec<FirstSyncOption>,
    selected_first_sync_choice: Option<FirstSyncChoice>,
    last_rendered_first_sync: Option<(FirstSyncPreview, FirstSyncChoice)>,
    exclusions: Vec<String>,
    host_label: String,
    focus_handle: FocusHandle,
    tab_stops: ModalTabStops,
    scroll_handle: ScrollHandle,
    preview_scroll_handle: ScrollHandle,
    error: Option<SharedString>,
    turn_off_failed: bool,
    operation_in_flight: bool,
    accepting_consent: bool,
    dismissing_for_hidden_workspace: bool,
    _engine_subscription: Subscription,
    _settings_subscription: Subscription,
    _workspace_subscription: Option<Subscription>,
    _keystroke_interceptor: Subscription,
}

impl SettingsSyncDecisionModal {
    fn new(
        engine: Entity<SettingsSyncEngine>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let engine_subscription = cx.observe_in(&engine, window, |modal, engine, window, cx| {
            if engine.read(cx).pending_decision().is_none() {
                cx.emit(DismissEvent);
            } else {
                modal.refresh(window, cx);
                cx.notify();
            }
        });
        let (exclusions, settings_subscription) =
            watch_exclusions(cx, |modal: &mut Self| &mut modal.exclusions);
        cx.on_release(|modal, cx| {
            if modal.engine.read(cx).pending_decision().is_some() {
                show_decision_notification(modal.engine.downgrade(), cx);
            }
        })
        .detach();
        let workspace_subscription = dismiss_on_workspace_change(window, cx, |modal| {
            modal.dismissing_for_hidden_workspace = true;
        });
        let modal = cx.entity().downgrade();
        let keystroke_interceptor = cx.intercept_keystrokes(move |event, window, cx| {
            let keystroke = &event.keystroke;
            if keystroke.key != "tab"
                || keystroke.modifiers.control
                || keystroke.modifiers.alt
                || keystroke.modifiers.platform
                || keystroke.modifiers.function
            {
                return;
            }
            let Some(modal) = modal.upgrade() else {
                return;
            };
            if !modal.focus_handle(cx).contains_focused(window, cx) {
                return;
            }
            let forward = !keystroke.modifiers.shift;
            modal.update(cx, |modal, cx| {
                modal.focus_tab_stop(forward, window, cx);
            });
            window.prevent_default();
            cx.stop_propagation();
        });
        let mut modal = Self {
            engine,
            decision: None,
            selected_consent_choice: ConsentChoice::Cancel,
            join_group_choices: Vec::new(),
            selected_join_group_target: None,
            first_sync_options: Vec::new(),
            selected_first_sync_choice: None,
            last_rendered_first_sync: None,
            exclusions,
            host_label: settings_sync::default_host_label(),
            focus_handle: cx.focus_handle(),
            tab_stops: ModalTabStops::default(),
            scroll_handle: ScrollHandle::new(),
            preview_scroll_handle: ScrollHandle::new(),
            error: None,
            turn_off_failed: false,
            operation_in_flight: false,
            accepting_consent: false,
            dismissing_for_hidden_workspace: false,
            _engine_subscription: engine_subscription,
            _settings_subscription: settings_subscription,
            _workspace_subscription: workspace_subscription,
            _keystroke_interceptor: keystroke_interceptor,
        };
        modal.refresh(window, cx);
        modal
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let decision = self.engine.read(cx).pending_decision();
        if decision == self.decision.as_ref() {
            return;
        }
        self.last_rendered_first_sync = None;
        let had_decision = self.decision.is_some();
        let variant_changed = match (&self.decision, decision) {
            (Some(previous), Some(current)) => {
                mem::discriminant(previous) != mem::discriminant(current)
            }
            (previous, current) => previous.is_some() != current.is_some(),
        };
        if variant_changed {
            self.error = None;
            self.turn_off_failed = false;
            self.selected_consent_choice = ConsentChoice::Cancel;
        }
        let decision = decision.cloned();
        self.join_group_choices = match &decision {
            Some(PendingDecision::JoinGroup { hosts, .. }) => {
                build_group_choices(hosts, None, "Sync with", "Start a New Sync Group", "")
            }
            _ => Vec::new(),
        };
        self.selected_join_group_target = preserve_or_first(
            &self.join_group_choices,
            self.selected_join_group_target.take(),
            |choice| choice.target.clone(),
        );
        self.first_sync_options = match &decision {
            Some(PendingDecision::FirstSync(preview)) => preview
                .choices()
                .into_iter()
                .map(|choice| {
                    let (local_changes, remote_changes) = preview.changes(choice);
                    FirstSyncOption {
                        choice,
                        local_changes: format_changes(&local_changes, &preview.local),
                        remote_changes: format_changes(&remote_changes, &preview.remote),
                    }
                })
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        };
        self.selected_first_sync_choice = preserve_or_first(
            &self.first_sync_options,
            self.selected_first_sync_choice,
            |option| option.choice,
        );
        self.decision = decision;
        if had_decision {
            window.focus(&self.focus_handle, cx);
        }
        cx.notify();
    }

    fn cancel(&mut self, _: &menu::Cancel, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn focus_tab_stop(&self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.tab_stops
            .focus_next(forward, &self.focus_handle, window, cx);
        cx.notify();
    }

    fn select_next(&mut self, _: &menu::SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        self.move_selection(1, window, cx);
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_selection(-1, window, cx);
    }

    fn move_selection(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        if self.operation_in_flight {
            return;
        }
        if self.decision.is_some() && !self.focus_handle.is_focused(window) {
            window.focus(&self.focus_handle, cx);
            cx.notify();
        }
        match &self.decision {
            Some(PendingDecision::Consent { .. }) => {
                self.selected_consent_choice = match self.selected_consent_choice {
                    ConsentChoice::Cancel => ConsentChoice::Enable,
                    ConsentChoice::Enable => ConsentChoice::Cancel,
                };
                cx.notify();
            }
            Some(PendingDecision::JoinGroup { .. }) => {
                if let Some(next) = step_selection(
                    &self.join_group_choices,
                    |choice| self.selected_join_group_target.as_ref() == Some(&choice.target),
                    delta,
                ) {
                    self.selected_join_group_target = Some(next.target.clone());
                    cx.notify();
                }
            }
            Some(PendingDecision::FirstSync(_)) => {
                if let Some(next) = step_selection(
                    &self.first_sync_options,
                    |option| self.selected_first_sync_choice == Some(option.choice),
                    delta,
                ) && self.selected_first_sync_choice != Some(next.choice)
                {
                    self.selected_first_sync_choice = Some(next.choice);
                    self.last_rendered_first_sync = None;
                    cx.notify();
                }
            }
            None => {}
        }
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        if self.focus_handle.contains_focused(window, cx) && !self.focus_handle.is_focused(window) {
            cx.propagate();
            return;
        }
        if self.operation_in_flight {
            return;
        }
        match &self.decision {
            Some(PendingDecision::Consent { .. }) => match self.selected_consent_choice {
                ConsentChoice::Cancel => cx.emit(DismissEvent),
                ConsentChoice::Enable => self.accept_consent(cx),
            },
            Some(PendingDecision::JoinGroup { .. }) => {
                if let Some(target) = self.selected_join_group_target.clone().filter(|selected| {
                    self.join_group_choices
                        .iter()
                        .any(|choice| choice.target == *selected)
                }) {
                    self.join_group(target, cx);
                }
            }
            Some(PendingDecision::FirstSync(preview)) => {
                let Some(choice) = self.selected_first_sync_choice else {
                    return;
                };
                if self.last_rendered_first_sync.as_ref().is_none_or(
                    |(rendered_preview, rendered_choice)| {
                        rendered_preview != preview || *rendered_choice != choice
                    },
                ) {
                    return;
                }
                let preview = preview.clone();
                self.choose_first_sync(choice, preview, cx);
            }
            None => {}
        }
    }

    fn turn_off(&mut self, cx: &mut Context<Self>) {
        if self.operation_in_flight {
            return;
        }
        let task = set_sync_enabled(false, <dyn Fs>::global(cx), cx);
        self.track_operation(task, true, cx);
    }

    fn accept_consent(&mut self, cx: &mut Context<Self>) {
        if self.operation_in_flight {
            return;
        }
        let Some(PendingDecision::Consent { account_id }) = self.decision else {
            return;
        };
        let task = self
            .engine
            .update(cx, |engine, cx| engine.accept_consent(account_id, cx));
        self.accepting_consent = true;
        self.track_operation(task, false, cx);
    }

    fn join_group(&mut self, target: SyncedSettingsGroupTarget, cx: &mut Context<Self>) {
        if self.operation_in_flight || self.engine.read(cx).membership_change_in_flight() {
            return;
        }
        let Some(PendingDecision::JoinGroup { account_id, .. }) = self.decision else {
            return;
        };
        let label = self.host_label.clone();
        let task = self.engine.update(cx, |engine, cx| {
            engine.join_group(account_id, target, label, cx)
        });
        self.track_operation(task, false, cx);
    }

    fn selected_first_sync_option(&self) -> Option<&FirstSyncOption> {
        self.selected_first_sync_choice
            .and_then(|choice| {
                self.first_sync_options
                    .iter()
                    .find(|option| option.choice == choice)
            })
            .or_else(|| self.first_sync_options.first())
    }

    fn select_first_sync_choice(&mut self, choice: FirstSyncChoice, cx: &mut Context<Self>) {
        if self.selected_first_sync_choice != Some(choice)
            && self
                .first_sync_options
                .iter()
                .any(|option| option.choice == choice)
        {
            self.selected_first_sync_choice = Some(choice);
            self.last_rendered_first_sync = None;
            cx.notify();
        }
    }

    fn choose_first_sync(
        &mut self,
        choice: FirstSyncChoice,
        preview: FirstSyncPreview,
        cx: &mut Context<Self>,
    ) {
        if self.operation_in_flight {
            return;
        }
        let Some(PendingDecision::FirstSync(current)) = &self.decision else {
            return;
        };
        let rendered_matches = self.last_rendered_first_sync.as_ref().is_some_and(
            |(rendered_preview, rendered_choice)| {
                rendered_preview == &preview && *rendered_choice == choice
            },
        );
        if current != &preview
            || !rendered_matches
            || self.engine.read(cx).pending_decision() != self.decision.as_ref()
        {
            cx.notify();
            return;
        }
        self.engine.update(cx, |engine, cx| {
            engine.choose_first_sync(preview, choice, cx)
        });
    }

    fn track_operation<T: 'static>(
        &mut self,
        task: Task<Result<T>>,
        is_turn_off: bool,
        cx: &mut Context<Self>,
    ) {
        self.operation_in_flight = true;
        self.error = None;
        self.turn_off_failed = false;
        cx.spawn(async move |modal, cx| {
            let error = task.await.err();
            finish_operation(&modal, error, cx, move |modal, error, cx| {
                modal.operation_in_flight = false;
                modal.accepting_consent = false;
                modal.turn_off_failed = is_turn_off && error.is_some();
                modal.error = error;
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn render_consent(
        &self,
        tab_stops: &mut ModalTabStops,
        cx: &mut Context<Self>,
    ) -> (ModalHeader, Section, AnyElement) {
        let asked_again = self
            .engine
            .read(cx)
            .state()
            .is_some_and(|state| !state.consented && state.group_id.is_some());
        let section = Section::new()
            .when(asked_again, |section| {
                section.child(Label::new(
                    "Settings sync asks again because the cloud copy was erased, or this device was moved to another sync group.",
                ))
            })
            .child(Label::new(
                "Settings sync uploads your settings.json, minus excluded settings, to Zed Cloud, where it is stored under your Zed account and synced to the other devices in this device's sync group.",
            ))
            .child(Label::new(
                "Your settings may contain values you consider sensitive, such as server addresses, file paths, or tokens. Add their JSON pointers, such as \"/lsp/rust-analyzer/initialization_options\", to settings_sync.exclude to keep them on this device.",
            ))
            .child(Label::new("Secrets stored in your system keychain are never synced."))
            .child(debug_tagged(
                CONSENT_SYSTEM_ID_DISCLOSURE,
                Label::new(CONSENT_SYSTEM_ID_DISCLOSURE),
            ))
            .child(
                h_flex().child(
                    sync_button(
                        "settings-sync-privacy-policy",
                        "Privacy Policy",
                        ButtonStyle::Subtle,
                        false,
                        tab_stops,
                        cx,
                        |_, _, cx| cx.open_url(PRIVACY_POLICY_URL),
                    )
                    .end_icon(
                        Icon::new(IconName::ArrowUpRight)
                            .size(IconSize::XSmall)
                            .color(Color::Muted),
                    ),
                ),
            )
            .child(render_exclusions(&self.exclusions));
        let buttons = h_flex()
            .gap_2()
            .child(debug_tagged(
                "settings-sync-consent-cancel",
                sync_button(
                    "settings-sync-consent-cancel",
                    "Cancel",
                    selection_button_style(self.selected_consent_choice == ConsentChoice::Cancel),
                    self.operation_in_flight,
                    tab_stops,
                    cx,
                    |_, _, cx| cx.emit(DismissEvent),
                ),
            ))
            .child(
                sync_button(
                    "settings-sync-consent-enable",
                    "Enable Settings Sync",
                    selection_button_style(self.selected_consent_choice == ConsentChoice::Enable),
                    self.operation_in_flight,
                    tab_stops,
                    cx,
                    |modal, _, cx| modal.accept_consent(cx),
                )
                .loading(self.accepting_consent),
            )
            .into_any_element();
        (modal_header("Enable Settings Sync"), section, buttons)
    }

    fn render_join_group(
        &self,
        tab_stops: &mut ModalTabStops,
        cx: &mut Context<Self>,
    ) -> (ModalHeader, Section, AnyElement) {
        let description = if self.join_group_choices.len() == 1 {
            "No other device of your account syncs settings yet. Start a sync group for this device."
        } else {
            "Settings sync already runs on other devices of your account. Choose which devices this one syncs with."
        };
        let disabled =
            self.operation_in_flight || self.engine.read(cx).membership_change_in_flight();
        let selected_index = self
            .selected_join_group_target
            .as_ref()
            .and_then(|selected| {
                self.join_group_choices
                    .iter()
                    .position(|choice| &choice.target == selected)
            });
        let this_label = &self.host_label;
        let section = Section::new()
            .child(Label::new(description).color(Color::Muted))
            .child(muted_label(format!(
                "Your other devices will list this device as \"{this_label}\". You can rename it later in the settings sync status."
            )))
            .child(render_group_choices(
                "settings-sync-join-group",
                &self.join_group_choices,
                selected_index,
                disabled,
                tab_stops,
                cx,
                |modal, choice, _, cx| {
                    modal.join_group(choice.target, cx);
                },
            ));
        (
            modal_header("Choose a Sync Group"),
            section,
            self.render_turn_off(tab_stops, cx),
        )
    }

    fn render_first_sync(
        &self,
        preview: FirstSyncPreview,
        tab_stops: &mut ModalTabStops,
        cx: &mut Context<Self>,
    ) -> (ModalHeader, Section, AnyElement) {
        let empty_group = preview.remote_version.is_none();
        let (headline, description) = if empty_group {
            (
                "Upload Your Settings",
                "This sync group has no cloud copy yet. Nothing is uploaded until you review and confirm what this device uploads.",
            )
        } else {
            (
                "Combine Your Settings",
                "Both this device and Zed Cloud have settings. Nothing changes until you choose how to combine them.",
            )
        };
        let selected_option = self.selected_first_sync_option();
        let mut section = Section::new().child(Label::new(description).color(Color::Muted));
        if self.first_sync_options.len() > 1 {
            let selected_choice = selected_option.map(|option| option.choice);
            let choice_buttons =
                self.first_sync_options
                    .iter()
                    .enumerate()
                    .map(|(index, option)| {
                        let choice = option.choice;
                        let label = match choice {
                            FirstSyncChoice::Merge => "Merge",
                            FirstSyncChoice::ReplaceLocal => "Keep Cloud",
                            FirstSyncChoice::ReplaceRemote => "Keep Local",
                        };
                        sync_button(
                            ("settings-sync-first-sync-choice", index),
                            label,
                            selection_button_style(selected_choice == Some(choice)),
                            self.operation_in_flight,
                            tab_stops,
                            cx,
                            move |modal, _, cx| {
                                modal.select_first_sync_choice(choice, cx);
                            },
                        )
                    });
            section = section.child(h_flex().gap_1().flex_wrap().children(choice_buttons));
        }
        if let Some(option) = selected_option {
            let choice = option.choice;
            let (title, description) = match choice {
                FirstSyncChoice::ReplaceRemote if empty_group => (
                    "Upload This Device's Settings",
                    "Start this sync group with this device's settings.",
                ),
                FirstSyncChoice::Merge => (
                    "Merge",
                    "Keep settings from both; where both set a different value, the cloud value wins.",
                ),
                FirstSyncChoice::ReplaceLocal => (
                    "Replace This Device's Settings",
                    "Use the cloud copy on this device. Excluded settings stay as they are.",
                ),
                FirstSyncChoice::ReplaceRemote => (
                    "Replace Cloud Copy",
                    "Upload this device's settings, replacing what your other devices sync.",
                ),
            };
            let show_local = !option.local_changes.is_empty() || option.remote_changes.is_empty();
            let show_remote = !option.remote_changes.is_empty() || option.local_changes.is_empty();
            section = section.child(
                bordered_card(cx)
                    .gap_2()
                    .child(
                        spaced_row()
                            .flex_wrap()
                            .child(div().flex_1().min_w_0().child(Label::new(title)))
                            .child(debug_tagged(
                                "settings-sync-first-sync-choose",
                                sync_button(
                                    "settings-sync-first-sync-choose",
                                    "Choose",
                                    ButtonStyle::Filled,
                                    self.operation_in_flight,
                                    tab_stops,
                                    cx,
                                    move |modal, _, cx| {
                                        modal.choose_first_sync(choice, preview.clone(), cx)
                                    },
                                ),
                            )),
                    )
                    .child(muted_label(description))
                    .child(
                        v_flex()
                            .id("settings-sync-first-sync-preview")
                            .debug_selector(|| String::from("settings-sync-first-sync-preview"))
                            .max_h(rems(20.))
                            .overflow_y_scroll()
                            .track_scroll(&self.preview_scroll_handle)
                            .gap_2()
                            .when(show_local, |preview| {
                                preview.child(render_changes(
                                    "Changes to this device's settings.json:",
                                    &option.local_changes,
                                    cx,
                                ))
                            })
                            .when(show_remote, |preview| {
                                preview.child(render_changes(
                                    "Changes to the cloud copy:",
                                    &option.remote_changes,
                                    cx,
                                ))
                            }),
                    ),
            );
        }
        (
            modal_header(headline),
            section,
            self.render_turn_off(tab_stops, cx),
        )
    }

    fn render_turn_off(&self, tab_stops: &mut ModalTabStops, cx: &mut Context<Self>) -> AnyElement {
        h_flex()
            .gap_2()
            .when(self.operation_in_flight, |footer| {
                footer.child(muted_label("Working…"))
            })
            .child(sync_button(
                "settings-sync-turn-off",
                "Turn Off Settings Sync",
                ButtonStyle::Outlined,
                self.operation_in_flight,
                tab_stops,
                cx,
                |modal, _, cx| modal.turn_off(cx),
            ))
            .into_any_element()
    }
}

impl EventEmitter<DismissEvent> for SettingsSyncDecisionModal {}

impl Focusable for SettingsSyncDecisionModal {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ModalView for SettingsSyncDecisionModal {
    fn on_before_dismiss(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DismissDecision {
        if self.dismissing_for_hidden_workspace || self.turn_off_failed {
            return DismissDecision::Dismiss(true);
        }
        if matches!(self.decision, Some(PendingDecision::Consent { .. }))
            && matches!(
                self.engine.read(cx).pending_decision(),
                Some(PendingDecision::Consent { .. })
            )
        {
            self.turn_off(cx);
            return DismissDecision::Pending;
        }
        DismissDecision::Dismiss(true)
    }
}

impl Render for SettingsSyncDecisionModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut tab_stops = mem::take(&mut self.tab_stops);
        tab_stops.begin_frame();
        let (header, section, end_slot) = match &self.decision {
            Some(PendingDecision::Consent { .. }) | None => {
                self.last_rendered_first_sync = None;
                self.render_consent(&mut tab_stops, cx)
            }
            Some(PendingDecision::JoinGroup { .. }) => {
                self.last_rendered_first_sync = None;
                self.render_join_group(&mut tab_stops, cx)
            }
            Some(PendingDecision::FirstSync(preview)) => {
                let preview = preview.clone();
                self.last_rendered_first_sync = self
                    .selected_first_sync_option()
                    .map(|option| (preview.clone(), option.choice));
                self.render_first_sync(preview, &mut tab_stops, cx)
            }
        };
        tab_stops.end_frame();
        self.tab_stops = tab_stops;
        let width = if matches!(self.decision, Some(PendingDecision::FirstSync(_))) {
            rems(44.)
        } else {
            rems(36.)
        };
        modal_shell("settings-sync-decision-modal", width, window, cx)
            .key_context("SettingsSyncDecisionModal")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::confirm))
            .child(header)
            .child(
                modal_body("settings-sync-decision-body", &self.scroll_handle, cx).child(section),
            )
            .children(render_errors(self.error.clone(), cx))
            .child(ModalFooter::new().end_slot(end_slot))
    }
}

fn engine_can_restore_history(engine: &SettingsSyncEngine, cx: &App) -> bool {
    let activity = engine.activity(cx);
    (activity == SyncActivity::On || activity == SyncActivity::Failing)
        && !engine.update_required_notified()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MetadataKey<Extra> {
    account_id: Option<u32>,
    group_id: Option<String>,
    server_version: Option<u64>,
    extra: Extra,
}

impl<Extra> MetadataKey<Extra> {
    fn current(engine: &SettingsSyncEngine, extra: Extra) -> Self {
        Self {
            account_id: engine.account_id(),
            group_id: engine.state().and_then(|state| state.group_id.clone()),
            server_version: engine
                .state()
                .and_then(|state| state.base.as_ref())
                .map(|base| base.server_version),
            extra,
        }
    }
}

struct MetadataSlot<T, K> {
    value: Option<T>,
    loaded_for: Option<K>,
    failed_for: Option<K>,
    error: Option<SharedString>,
    loading: bool,
    task: Task<()>,
}

impl<T, K> Default for MetadataSlot<T, K> {
    fn default() -> Self {
        Self {
            value: None,
            loaded_for: None,
            failed_for: None,
            error: None,
            loading: false,
            task: Task::ready(()),
        }
    }
}

impl<T, K> MetadataSlot<T, K> {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn invalidate(&mut self) {
        self.loaded_for = None;
        self.failed_for = None;
        self.loading = false;
        self.task = Task::ready(());
    }

    fn mark_cleared(&mut self, key: K) {
        self.loaded_for = Some(key);
        self.failed_for = None;
        self.loading = false;
        self.task = Task::ready(());
        self.error = None;
    }

    fn needs_reload(&self, target: &K, can_fetch: bool) -> bool
    where
        K: PartialEq,
    {
        (!can_fetch || !self.loading)
            && self.loaded_for.as_ref() != Some(target)
            && self.failed_for.as_ref() != Some(target)
    }

    fn can_retry(&self) -> bool {
        self.error.is_some() && !self.loading
    }
}

struct SlotReload<T, K> {
    error_prefix: &'static str,
    current_key: fn(&Entity<SettingsSyncEngine>, &App) -> K,
    fetch_account_id: fn(&K) -> Option<u32>,
    value_account_id: fn(&T) -> u32,
    slot: fn(&mut SettingsSyncStatusModal) -> &mut MetadataSlot<T, K>,
    fetch: fn(&SettingsSyncEngine, u32, &mut Context<SettingsSyncEngine>) -> Task<Result<T>>,
    apply: fn(
        &mut SettingsSyncStatusModal,
        Option<T>,
        &mut Window,
        &mut Context<SettingsSyncStatusModal>,
    ),
}

const HOSTS_RELOAD: SlotReload<SyncedSettingsHosts, MetadataKey<u64>> = SlotReload {
    error_prefix: "Could not load devices",
    current_key: |engine, cx| {
        let engine = engine.read(cx);
        MetadataKey::current(engine, engine.hosts_revision())
    },
    fetch_account_id: |key| key.account_id,
    value_account_id: |hosts| hosts.account_id,
    slot: |modal| &mut modal.hosts,
    fetch: SettingsSyncEngine::list_hosts,
    apply: SettingsSyncStatusModal::set_hosts,
};

const HISTORY_RELOAD: SlotReload<SyncedSettingsHistory, MetadataKey<bool>> = SlotReload {
    error_prefix: "Could not load history",
    current_key: |engine, cx| {
        MetadataKey::current(engine.read(cx), cx.has_flag::<SettingsSyncFeatureFlag>())
    },
    fetch_account_id: |key| key.account_id.filter(|_| key.extra),
    value_account_id: |history| history.account_id,
    slot: |modal| &mut modal.history,
    fetch: SettingsSyncEngine::list_history,
    apply: |modal, history, _, _| modal.history.value = history,
};

struct SettingsSyncStatusModal {
    engine: Entity<SettingsSyncEngine>,
    focus_handle: FocusHandle,
    tab_stops: ModalTabStops,
    scroll_handle: ScrollHandle,
    conflicts_scroll_handle: ScrollHandle,
    label_editor: Entity<Editor>,
    hosts: MetadataSlot<SyncedSettingsHosts, MetadataKey<u64>>,
    history: MetadataSlot<SyncedSettingsHistory, MetadataKey<bool>>,
    observed_account_id: Option<u32>,
    exclusions: Vec<String>,
    operation_error: Option<SharedString>,
    last_websocket_connected: bool,
    operation_in_flight: bool,
    operation_generation: u64,
    operation_task: Option<Task<()>>,
    _engine_subscription: Subscription,
    _flag_subscription: Subscription,
    _settings_subscription: Subscription,
    _workspace_subscription: Option<Subscription>,
}

impl SettingsSyncStatusModal {
    fn open(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
        if let Some(modal) = workspace.active_modal::<Self>(cx) {
            let focus_handle = modal.focus_handle(cx);
            if !focus_handle.contains_focused(window, cx) {
                window.focus(&focus_handle, cx);
            }
            return;
        }
        let Some(engine) = settings_sync::engine(cx) else {
            return;
        };
        workspace.toggle_modal(window, cx, |window, cx| Self::new(engine, window, cx));
    }

    fn new(
        engine: Entity<SettingsSyncEngine>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let label_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Name for this device", window, cx);
            editor
        });
        let engine_subscription = cx.observe_in(&engine, window, |modal, _, window, cx| {
            modal.reload_if_needed(window, cx);
            cx.notify();
        });
        let flag_subscription =
            cx.observe_flag::<SettingsSyncFeatureFlag, _>(window, |_, modal, window, cx| {
                modal.reload_if_needed(window, cx);
                cx.notify();
            });
        let (exclusions, settings_subscription) =
            watch_exclusions(cx, |modal: &mut Self| &mut modal.exclusions);
        let workspace_subscription = dismiss_on_workspace_change(window, cx, |_| {});
        engine.update(cx, |engine, cx| engine.ensure_state_loaded(cx));
        let (observed_account_id, last_websocket_connected) = {
            let engine = engine.read(cx);
            (engine.account_id(), engine.is_websocket_connected())
        };
        let mut modal = Self {
            engine,
            focus_handle: cx.focus_handle(),
            tab_stops: ModalTabStops::default(),
            scroll_handle: ScrollHandle::new(),
            conflicts_scroll_handle: ScrollHandle::new(),
            label_editor,
            hosts: MetadataSlot::default(),
            history: MetadataSlot::default(),
            observed_account_id,
            exclusions,
            operation_error: None,
            last_websocket_connected,
            operation_in_flight: false,
            operation_generation: 0,
            operation_task: None,
            _engine_subscription: engine_subscription,
            _flag_subscription: flag_subscription,
            _settings_subscription: settings_subscription,
            _workspace_subscription: workspace_subscription,
        };
        modal.reload(window, cx);
        modal
    }

    fn sync_account(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let current_account_id = self.engine.read(cx).account_id();
        if current_account_id == self.observed_account_id {
            return false;
        }
        self.observed_account_id = current_account_id;
        self.hosts.reset();
        self.history.reset();
        self.operation_error = None;
        self.operation_in_flight = false;
        self.operation_generation = self.operation_generation.wrapping_add(1);
        self.operation_task = None;
        self.label_editor.update(cx, |editor, cx| {
            if !editor.text(cx).is_empty() {
                editor.set_text(String::new(), window, cx);
            }
        });
        true
    }

    fn reload_if_needed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_account(window, cx);
        let websocket_connected = self.engine.read(cx).is_websocket_connected();
        let websocket_reconnected = !self.last_websocket_connected && websocket_connected;
        self.last_websocket_connected = websocket_connected;
        if websocket_reconnected {
            self.hosts.invalidate();
            self.history.invalidate();
        }
        if self.operation_in_flight {
            return;
        }
        self.reload_slot_if_needed(&HOSTS_RELOAD, window, cx);
        self.reload_slot_if_needed(&HISTORY_RELOAD, window, cx);
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_account(window, cx);
        self.reload_slot(&HOSTS_RELOAD, window, cx);
        self.reload_slot(&HISTORY_RELOAD, window, cx);
    }

    fn reload_slot_if_needed<T: 'static, K: PartialEq + Clone + 'static>(
        &mut self,
        spec: &'static SlotReload<T, K>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = (spec.current_key)(&self.engine, cx);
        if (spec.slot)(self).needs_reload(&target, (spec.fetch_account_id)(&target).is_some()) {
            self.reload_slot(spec, window, cx);
        }
    }

    fn reload_slot<T: 'static, K: PartialEq + Clone + 'static>(
        &mut self,
        spec: &'static SlotReload<T, K>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.sync_account(window, cx) {
            self.reload(window, cx);
            return;
        }
        let requested_for = (spec.current_key)(&self.engine, cx);
        let Some(account_id) = (spec.fetch_account_id)(&requested_for) else {
            (spec.slot)(self).mark_cleared(requested_for);
            (spec.apply)(self, None, window, cx);
            cx.notify();
            return;
        };
        let request = self
            .engine
            .update(cx, |engine, cx| (spec.fetch)(engine, account_id, cx));
        let slot = (spec.slot)(self);
        slot.failed_for = None;
        slot.loading = true;
        slot.task = cx.spawn_in(window, async move |modal, cx| {
            let result = request.await;
            modal
                .update_in(cx, |modal, window, cx| {
                    (spec.slot)(modal).loading = false;
                    if modal.sync_account(window, cx) {
                        modal.reload(window, cx);
                        return;
                    }
                    if (spec.current_key)(&modal.engine, cx) != requested_for {
                        modal.reload_slot(spec, window, cx);
                        return;
                    }
                    match result {
                        Ok(value) if (spec.value_account_id)(&value) == account_id => {
                            let slot = (spec.slot)(modal);
                            slot.loaded_for = Some(requested_for);
                            slot.failed_for = None;
                            slot.error = None;
                            (spec.apply)(modal, Some(value), window, cx);
                        }
                        Ok(_) => {
                            modal.reload_slot(spec, window, cx);
                            return;
                        }
                        Err(error) => {
                            let prefix = spec.error_prefix;
                            let slot = (spec.slot)(modal);
                            slot.loaded_for = None;
                            slot.failed_for = Some(requested_for);
                            slot.error = Some(SharedString::from(format!("{prefix}: {error:#}")));
                            (spec.apply)(modal, None, window, cx);
                        }
                    }
                    cx.notify();
                })
                .ok();
        });
        cx.notify();
    }

    fn hosts_for_current_account(&self, cx: &App) -> Option<&SyncedSettingsHosts> {
        let account_id = self.engine.read(cx).account_id()?;
        self.hosts
            .value
            .as_ref()
            .filter(|hosts| hosts.account_id == account_id)
    }

    fn history_for_current_account(&self, cx: &App) -> Option<&SyncedSettingsHistory> {
        let account_id = self.engine.read(cx).account_id()?;
        self.history
            .value
            .as_ref()
            .filter(|history| history.account_id == account_id)
    }

    fn can_restore_history(&self, cx: &App) -> bool {
        let Some(history_state) = self.history_for_current_account(cx) else {
            return false;
        };
        engine_can_restore_history(self.engine.read(cx), cx)
            && !self.operation_in_flight
            && !self.history.loading
            && history_state.group_id.is_some()
    }

    fn hosts_account_id(&self, cx: &App) -> Option<u32> {
        Some(self.hosts_for_current_account(cx)?.account_id)
    }

    fn this_host(&self, cx: &App) -> Option<&SyncedSettingsHost> {
        let this_system_id = self.engine.read(cx).this_system_id()?;
        let hosts = &self.hosts_for_current_account(cx)?.hosts;
        hosts.iter().find(|host| host.system_id == this_system_id)
    }

    fn current_group_id(&self, cx: &App) -> Option<String> {
        let engine = self.engine.read(cx);
        let account_id = engine.account_id()?;
        if !self.hosts.loading
            && self.hosts.loaded_for.as_ref().is_some_and(|loaded| {
                loaded.account_id == Some(account_id)
                    && loaded.group_id.as_deref()
                        == engine.state().and_then(|state| state.group_id.as_deref())
                    && loaded.extra == engine.hosts_revision()
            })
            && let Some(hosts) = self
                .hosts
                .value
                .as_ref()
                .filter(|hosts| hosts.account_id == account_id)
        {
            let this_system_id = engine.this_system_id()?;
            return hosts
                .hosts
                .iter()
                .find(|host| host.system_id == this_system_id)
                .map(|host| host.group_id.clone());
        }
        engine
            .state()
            .filter(|state| state.user_id == Some(account_id))
            .and_then(|state| state.group_id.clone())
    }

    fn set_hosts(
        &mut self,
        hosts: Option<SyncedSettingsHosts>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let previous_label = self.this_host(cx).map(|host| host.label.clone());
        self.hosts.value = hosts;
        let label = self
            .this_host(cx)
            .map(|host| host.label.clone())
            .unwrap_or_default();
        self.label_editor.update(cx, |editor, cx| {
            let text = editor.text(cx);
            if text != label
                && ((previous_label.is_none() && text.is_empty()) || Some(text) == previous_label)
            {
                editor.set_text(label, window, cx);
            }
        });
    }

    fn cancel(&mut self, _: &menu::Cancel, _: &mut Window, cx: &mut Context<Self>) {
        cx.emit(DismissEvent);
    }

    fn select_next(&mut self, _: &menu::SelectNext, window: &mut Window, cx: &mut Context<Self>) {
        self.focus_tab_stop(true, window, cx);
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_tab_stop(false, window, cx);
    }

    fn focus_tab_stop(&self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.tab_stops
            .focus_next(forward, &self.focus_handle, window, cx);
        cx.notify();
    }

    fn confirm(&mut self, _: &menu::Confirm, window: &mut Window, cx: &mut Context<Self>) {
        if self.label_editor.focus_handle(cx).is_focused(window) {
            self.rename_this_device(window, cx);
        } else {
            cx.propagate();
        }
    }

    fn run_operation<T: 'static>(
        &mut self,
        confirmation: Option<Confirmation>,
        window: &mut Window,
        cx: &mut Context<Self>,
        start: impl FnOnce(&mut SettingsSyncEngine, &mut Context<SettingsSyncEngine>) -> Task<Result<T>>
        + 'static,
    ) {
        if self.operation_in_flight {
            return;
        }
        self.operation_in_flight = true;
        self.operation_error = None;
        let started_account = self.engine.read(cx).account_id();
        self.operation_generation = self.operation_generation.wrapping_add(1);
        let generation = self.operation_generation;
        let answer = confirmation.map(|confirmation| {
            window.prompt(
                PromptLevel::Warning,
                &confirmation.message,
                Some(&confirmation.detail),
                &[confirmation.confirm, "Cancel"],
                cx,
            )
        });
        let engine = self.engine.clone();
        self.operation_task = Some(cx.spawn_in(window, async move |modal, cx| {
            if let Some(answer) = answer {
                let confirmed = answer.await.ok() == Some(0);
                let mut should_start = false;
                modal
                    .update_in(cx, |modal, window, cx| {
                        if modal.sync_account(window, cx) {
                            modal.reload(window, cx);
                            cx.notify();
                            return;
                        }
                        if modal.operation_generation != generation
                            || modal.engine.read(cx).account_id() != started_account
                        {
                            return;
                        }
                        if !confirmed {
                            modal.operation_in_flight = false;
                            modal.operation_task = None;
                            modal.reload_if_needed(window, cx);
                            cx.notify();
                            return;
                        }
                        should_start = true;
                    })
                    .ok();
                if !should_start {
                    return;
                }
            }
            let error = engine.update(cx, start).await.err();
            let had_error = error.is_some();
            finish_operation(&modal, error, cx, |modal, error, cx| {
                if modal.operation_generation != generation
                    || modal.engine.read(cx).account_id() != started_account
                {
                    return;
                }
                modal.operation_in_flight = false;
                modal.operation_error = error;
                cx.notify();
            });
            modal
                .update_in(cx, |modal, window, cx| {
                    if modal.sync_account(window, cx) {
                        modal.reload(window, cx);
                        cx.notify();
                        return;
                    }
                    if modal.operation_generation != generation
                        || modal.engine.read(cx).account_id() != started_account
                    {
                        return;
                    }
                    modal.operation_task = None;
                    if had_error {
                        modal.reload(window, cx);
                    } else {
                        modal.reload_if_needed(window, cx);
                    }
                })
                .ok();
        }));
        cx.notify();
    }

    fn rename_this_device(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.operation_in_flight || self.hosts.loading {
            return;
        }
        let Some(account_id) = self.hosts_account_id(cx) else {
            return;
        };
        let Some(this_host) = self.this_host(cx) else {
            return;
        };
        let system_id = this_host.system_id.clone();
        let expected_device_id = this_host.id.clone();
        let text = self.label_editor.read(cx).text(cx);
        let label = text.trim().to_string();
        if label.is_empty() {
            self.operation_error = Some(SharedString::from("Enter a name for this device"));
            cx.notify();
            return;
        }
        if label != text {
            self.label_editor.update(cx, |editor, cx| {
                editor.set_text(label.clone(), window, cx);
            });
        }
        self.run_operation(None, window, cx, move |engine, cx| {
            engine.update_host(
                account_id,
                system_id,
                UpdateSyncedSettingsHostBody {
                    label: Some(label),
                    group: None,
                    expected_device_id,
                    expected_current_group_id: None,
                },
                cx,
            )
        });
    }

    fn move_this_device(
        &mut self,
        choice: GroupChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.operation_in_flight
            || self.hosts.loading
            || self.engine.read(cx).membership_change_in_flight()
        {
            return;
        }
        let Some(account_id) = self.hosts_account_id(cx) else {
            return;
        };
        let Some(this_host) = self.this_host(cx) else {
            return;
        };
        let expected_device_id = this_host.id.clone();
        let expected_current_group_id = this_host.group_id.clone();
        let last_device_note = self.last_device_note(this_host, cx);
        let confirmation = Confirmation {
            message: choice.confirmation_question,
            detail: format!(
                "This device stops syncing with its current group. If its settings differ from \
                 the new group's, you choose how to combine them before anything changes.\
                 {last_device_note}"
            ),
            confirm: "Move",
        };
        let target = choice.target;
        self.run_operation(Some(confirmation), window, cx, move |engine, cx| {
            engine.move_current_host(
                account_id,
                expected_device_id,
                expected_current_group_id,
                target,
                cx,
            )
        });
    }

    fn remove_host(
        &mut self,
        host: SyncedSettingsHost,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.operation_in_flight || self.hosts.loading {
            return;
        }
        let Some(account_id) = self.hosts_account_id(cx) else {
            return;
        };
        let label = &host.label;
        let confirmation = Confirmation {
            message: format!("Remove {label} from settings sync?"),
            detail: format!(
                "That device stops syncing until it joins a sync group again. \
                 Its settings file is not changed.{}",
                self.last_device_note(&host, cx)
            ),
            confirm: "Remove",
        };
        self.run_operation(Some(confirmation), window, cx, move |engine, cx| {
            engine.remove_host(account_id, host.system_id, host.id, host.group_id, cx)
        });
    }

    fn restore_revision(&mut self, version: u64, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_restore_history(cx) {
            return;
        }
        let Some((account_id, group_id)) =
            self.history_for_current_account(cx).and_then(|history| {
                history
                    .revisions
                    .iter()
                    .any(|revision| revision.version == version)
                    .then_some(())?;
                Some((history.account_id, history.group_id.clone()?))
            })
        else {
            return;
        };
        let confirmation = Confirmation {
            message: format!("Restore settings from version {version}?"),
            detail: String::from(
                "Synced settings in your settings.json are replaced with that version; \
                 excluded settings stay as they are. The result then syncs to your other devices.",
            ),
            confirm: "Restore",
        };
        self.run_operation(Some(confirmation), window, cx, move |engine, cx| {
            if !engine_can_restore_history(engine, cx) {
                return Task::ready(Err(anyhow::anyhow!(
                    "settings sync is not ready to restore history; restore cancelled"
                )));
            }
            engine.restore_revision(version, account_id, group_id, cx)
        });
    }

    fn last_device_note(&self, host: &SyncedSettingsHost, cx: &App) -> &'static str {
        let group_size = self
            .hosts_for_current_account(cx)
            .into_iter()
            .flat_map(|hosts| &hosts.hosts)
            .filter(|other| other.group_id == host.group_id)
            .count();
        if group_size == 1 {
            " It is the last device in its sync group, so that group's cloud copy and history \
             are deleted."
        } else {
            " If no other device is left in its sync group by then, that group's cloud copy \
             and history are deleted."
        }
    }

    fn erase(
        &mut self,
        scope: SyncedSettingsErasureScope,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.operation_in_flight {
            return;
        }
        if scope == SyncedSettingsErasureScope::Group
            && (self.hosts.loading || self.hosts.error.is_some())
        {
            return;
        }
        let Some(account_id) = self.engine.read(cx).account_id() else {
            self.operation_error = Some(SharedString::from("Sign in to Zed to erase cloud copies"));
            cx.notify();
            return;
        };
        let (expected_group_id, expected_device_id) = match scope {
            SyncedSettingsErasureScope::Group => {
                let Some(this_host) = self.this_host(cx) else {
                    return;
                };
                (Some(this_host.group_id.clone()), Some(this_host.id.clone()))
            }
            SyncedSettingsErasureScope::Account => (None, None),
        };
        let confirmation = match scope {
            SyncedSettingsErasureScope::Group => Confirmation {
                message: String::from("Erase this sync group's cloud copy?"),
                detail: String::from(
                    "The cloud copy and history of this sync group are deleted. \
                     Settings sync turns off on this device; your local settings stay in place. \
                     The other devices of this group ask before they sync again, \
                     and upload their settings again if you accept there.",
                ),
                confirm: "Erase",
            },
            SyncedSettingsErasureScope::Account => Confirmation {
                message: String::from("Erase all your cloud copies?"),
                detail: String::from(
                    "The cloud copies and history of every sync group on your account are deleted. \
                     Settings sync turns off on this device; your local settings stay in place. \
                     Your other devices ask before they sync again, \
                     and upload their settings again if you accept there.",
                ),
                confirm: "Erase All",
            },
        };
        self.run_operation(Some(confirmation), window, cx, move |engine, cx| {
            engine.erase_cloud_data(scope, account_id, expected_group_id, expected_device_id, cx)
        });
    }

    fn set_enabled(&mut self, enabled: bool, window: &mut Window, cx: &mut Context<Self>) {
        if enabled && !cx.has_flag::<SettingsSyncFeatureFlag>() {
            return;
        }
        self.run_operation(None, window, cx, move |_, cx| {
            set_sync_enabled(enabled, <dyn Fs>::global(cx), cx)
        });
    }

    fn retry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.operation_in_flight {
            return;
        }
        let feature_enabled = cx.has_flag::<SettingsSyncFeatureFlag>();
        let can_retry_sync = can_retry_activity(self.engine.read(cx).activity(cx));
        if feature_enabled && can_retry_sync {
            self.engine.update(cx, |engine, cx| engine.retry(cx));
        }
        if self.hosts.can_retry() {
            self.reload_slot(&HOSTS_RELOAD, window, cx);
        }
        if self.history.can_retry() {
            self.reload_slot(&HISTORY_RELOAD, window, cx);
        }
    }

    fn reset_and_reconcile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.run_operation(None, window, cx, |engine, cx| {
            engine.reset_pending_pushes_and_reconcile(cx)
        });
    }

    fn render_status(
        &self,
        feature_enabled: bool,
        tab_stops: &mut ModalTabStops,
        cx: &mut Context<Self>,
    ) -> Section {
        let engine = self.engine.read(cx);
        let last_error = engine.status().last_error.clone();
        let activity = engine.activity(cx);
        let has_pending_decision = engine.pending_decision().is_some();
        let group_id = self.current_group_id(cx);
        let server_version = engine
            .state()
            .and_then(|state| state.base.as_ref())
            .map(|base| base.server_version);
        let enabled = activity != SyncActivity::Off;
        let can_retry = can_retry_activity(activity);
        let show_reset =
            feature_enabled && activity == SyncActivity::Paused(PauseReason::PendingPushLimit);
        let has_load_error = self.hosts.error.is_some() || self.history.error.is_some();
        let live_updates_unavailable =
            activity == SyncActivity::On && !engine.is_websocket_connected();
        let state = match activity {
            SyncActivity::Off => "Off",
            SyncActivity::FeatureUnavailable => "Not available for this account yet",
            SyncActivity::SignedOut => "Waiting for sign-in",
            SyncActivity::Paused(PauseReason::UnverifiableApply) => {
                "Paused, fix settings.json to resume"
            }
            SyncActivity::Paused(PauseReason::RepeatedConflicts) => {
                "Paused after repeated remote changes"
            }
            SyncActivity::Paused(PauseReason::PendingPushLimit) => {
                "Paused, too many unresolved uploads"
            }
            SyncActivity::WaitingForDecision => "Waiting for your choice",
            SyncActivity::Failing => "Failing, see the last error",
            SyncActivity::On => "On",
        };
        let last_synced = engine
            .last_synced_at()
            .map(|time| format_timestamp(OffsetDateTime::from(time)))
            .unwrap_or_else(|| String::from("Not since Zed started"));
        let version = server_version
            .map(|version| version.to_string())
            .unwrap_or_else(|| String::from("Unknown"));
        let hosts = self.hosts_for_current_account(cx);
        let sync_group = match (&group_id, hosts) {
            (None, _) => String::from("None"),
            (Some(group_id), Some(hosts)) => hosts_by_group(&hosts.hosts)
                .get(group_id.as_str())
                .map_or_else(
                    || String::from("Joined"),
                    |group_hosts| group_label(group_hosts),
                ),
            (Some(_), None) => String::from(unavailable_text(self.hosts.loading)),
        };
        let retry_disabled = self.operation_in_flight
            || !((feature_enabled && can_retry)
                || self.hosts.can_retry()
                || self.history.can_retry());
        let show_toggle = feature_enabled || enabled;
        let show_retry = (feature_enabled && can_retry) || has_load_error;
        let show_pending_decision = feature_enabled && has_pending_decision;
        let show_buttons = show_toggle || show_retry || show_reset || show_pending_decision;
        titled_section("Status")
            .child(render_property("Settings sync", state))
            .when(!feature_enabled, |section| {
                section.child(debug_tagged(
                    "settings-sync-feature-disabled",
                    muted_label("Settings Sync is currently disabled for this account."),
                ))
            })
            .when(live_updates_unavailable, |section| {
                section.child(debug_tagged(
                    "settings-sync-live-updates-unavailable",
                    muted_label("Live updates unavailable; checking periodically."),
                ))
            })
            .when(feature_enabled, |section| {
                section
                    .child(render_property("Last synced", last_synced))
                    .child(render_property("Cloud version", version))
            })
            .when(feature_enabled || group_id.is_some(), |section| {
                section.child(render_property("Sync group", sync_group))
            })
            .when_some(last_error.filter(|_| feature_enabled), |section, error| {
                section.child(render_property("Last error", error))
            })
            .when(show_buttons, |section| {
                section.child(
                    h_flex()
                        .debug_selector(|| String::from("settings-sync-status-buttons"))
                        .flex_wrap()
                        .gap_2()
                        .when(show_toggle, |buttons| {
                            buttons.child(sync_button(
                                "settings-sync-toggle",
                                if enabled {
                                    "Turn Off Settings Sync"
                                } else {
                                    "Turn On Settings Sync"
                                },
                                ButtonStyle::Outlined,
                                self.operation_in_flight,
                                tab_stops,
                                cx,
                                move |modal, window, cx| modal.set_enabled(!enabled, window, cx),
                            ))
                        })
                        .when(show_retry, |buttons| {
                            buttons.child(sync_button(
                                "settings-sync-retry",
                                "Retry",
                                ButtonStyle::Filled,
                                retry_disabled,
                                tab_stops,
                                cx,
                                |modal, window, cx| modal.retry(window, cx),
                            ))
                        })
                        .when(show_reset, |buttons| {
                            buttons.child(sync_button(
                                "settings-sync-reset-reconcile",
                                "Reset & Reconcile",
                                ButtonStyle::Outlined,
                                self.operation_in_flight,
                                tab_stops,
                                cx,
                                |modal, window, cx| modal.reset_and_reconcile(window, cx),
                            ))
                        })
                        .when(show_pending_decision, |buttons| {
                            buttons.child(sync_button(
                                "settings-sync-review-decision",
                                "Review Pending Choice",
                                ButtonStyle::Filled,
                                self.operation_in_flight,
                                tab_stops,
                                cx,
                                |modal, window, cx| {
                                    open_decision_modal(
                                        modal.engine.clone(),
                                        Some(window.window_handle()),
                                        cx,
                                    )
                                },
                            ))
                        }),
                )
            })
    }

    fn render_conflicts(
        &self,
        tab_stops: &mut ModalTabStops,
        cx: &mut Context<Self>,
    ) -> Option<Section> {
        let batch = self.engine.read(cx).recent_conflicts()?.clone();
        if batch.conflicts.is_empty() {
            return None;
        }
        let disabled = self.operation_in_flight;
        let all_paths = batch
            .conflicts
            .iter()
            .map(|conflict| conflict.path.clone())
            .collect::<Vec<_>>();
        let mut list = v_flex()
            .id("settings-sync-conflicts-list")
            .debug_selector(|| String::from("settings-sync-conflicts-list"))
            .max_h(rems(16.))
            .overflow_y_scroll()
            .track_scroll(&self.conflicts_scroll_handle)
            .gap_2();
        for (index, conflict) in batch.conflicts.iter().enumerate() {
            let path = conflict.path.clone();
            let path_string = conflict.path.to_string();
            let attribution = conflict
                .changed_by
                .as_ref()
                .map(|host| format!("Changed on {host}"));
            let (action_label, cloud_heading, local_heading, local_empty) =
                match conflict.resolution {
                    ConflictResolution::KeptRemote => (
                        "Use Mine",
                        "Cloud value (kept):",
                        "This device's value:",
                        "unset",
                    ),
                    ConflictResolution::KeptLocalForExclusions => (
                        if conflict.remote.is_some() {
                            "Use Cloud"
                        } else {
                            "Remove Locally"
                        },
                        "Cloud value:",
                        "This device's value (kept to protect excluded settings):",
                        "excluded settings only",
                    ),
                };
            let confirmation =
                conflict_revert_confirmation(std::slice::from_ref(conflict), action_label);
            let remote = format_optional_value(conflict.remote.as_ref(), "removed");
            let local = format_optional_value(conflict.local.as_ref(), local_empty);
            list = list.child(
                bordered_card(cx)
                    .min_w_0()
                    .w_full()
                    .gap_1()
                    .debug_selector(move || format!("settings-sync-conflict-{index}"))
                    .child(
                        spaced_row()
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .child(code_label(path_string, cx))
                                    .when_some(attribution, |column, text| {
                                        column.child(muted_label(text))
                                    }),
                            )
                            .child(small_button(
                                ("settings-sync-use-mine", index),
                                action_label,
                                disabled,
                                tab_stops,
                                cx,
                                move |modal, window, cx| {
                                    let path = path.clone();
                                    modal.run_operation(
                                        confirmation.clone(),
                                        window,
                                        cx,
                                        move |engine, cx| engine.revert_conflicts(&[path], cx),
                                    );
                                },
                            )),
                    )
                    .child(muted_label(cloud_heading))
                    .child(code_label(remote, cx))
                    .child(muted_label(local_heading))
                    .child(code_label(local, cx)),
            );
        }
        let mut section = titled_section("Recent Conflicts").child(list);
        if all_paths.len() > 1 {
            let revert_all_label =
                if batch.conflicts.iter().all(|conflict| {
                    conflict.resolution == ConflictResolution::KeptLocalForExclusions
                }) {
                    if batch
                        .conflicts
                        .iter()
                        .all(|conflict| conflict.remote.is_none())
                    {
                        "Remove All Locally"
                    } else {
                        "Use Cloud for All"
                    }
                } else if batch
                    .conflicts
                    .iter()
                    .all(|conflict| conflict.resolution == ConflictResolution::KeptRemote)
                {
                    "Use Mine for All"
                } else {
                    "Revert All"
                };
            let confirmation = conflict_revert_confirmation(&batch.conflicts, revert_all_label);
            section = section.child(h_flex().child(small_button(
                "settings-sync-use-mine-all",
                revert_all_label,
                disabled,
                tab_stops,
                cx,
                move |modal, window, cx| {
                    let all_paths = all_paths.clone();
                    modal.run_operation(confirmation.clone(), window, cx, move |engine, cx| {
                        engine.revert_conflicts(&all_paths, cx)
                    });
                },
            )));
        }
        Some(section)
    }

    fn render_devices(
        &self,
        this_system_id: Option<&str>,
        tab_stops: &mut ModalTabStops,
        cx: &mut Context<Self>,
    ) -> Section {
        let section = titled_section("Devices");
        let Some(hosts) = self.hosts_for_current_account(cx).map(|hosts| &hosts.hosts) else {
            return section.child(muted_label(unavailable_text(self.hosts.loading)));
        };
        if hosts.is_empty() {
            return section.child(muted_label("No devices sync settings yet."));
        }
        let this_group = hosts
            .iter()
            .find(|host| Some(host.system_id.as_str()) == this_system_id)
            .map(|host| host.group_id.as_str());
        let move_choices = this_group
            .map(|group_id| move_group_choices(hosts, group_id))
            .unwrap_or_default();
        let mut other_groups = 0;
        let groups = hosts_by_group(hosts)
            .into_iter()
            .map(|(group_id, group_hosts)| {
                let number = (this_group != Some(group_id)).then(|| {
                    other_groups += 1;
                    other_groups
                });
                (number, group_hosts)
            })
            .collect::<Vec<_>>();
        let mut section = section;
        let mut host_index = 0;
        for (number, group_hosts) in groups {
            let heading = match number {
                Some(number) => format!("Other sync group {number}"),
                None => String::from("This device's sync group"),
            };
            section = section.child(muted_label(heading).mt_1());
            for host in group_hosts {
                section = section.child(self.render_host(
                    host_index,
                    host,
                    this_system_id,
                    &move_choices,
                    tab_stops,
                    cx,
                ));
                host_index += 1;
            }
        }
        section
    }

    fn render_host(
        &self,
        index: usize,
        host: &SyncedSettingsHost,
        this_system_id: Option<&str>,
        move_choices: &[GroupChoice],
        tab_stops: &mut ModalTabStops,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_this_device = this_system_id == Some(host.system_id.as_str());
        let label = &host.label;
        let name = if is_this_device {
            format!("{label} (this device)")
        } else {
            label.clone()
        };
        let last_synced = capitalize(&format_last_synced(host.last_synced_at.as_ref()));
        let details = match host.last_synced_version {
            Some(version) => format!("{last_synced}, version {version}"),
            None => last_synced,
        };
        let disabled = self.operation_in_flight || self.hosts.loading;
        let move_disabled = disabled || self.engine.read(cx).membership_change_in_flight();

        let row = spaced_row()
            .child(
                v_flex()
                    .min_w_0()
                    .child(Label::new(name).size(LabelSize::Small))
                    .child(
                        Label::new(details)
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    ),
            )
            .when(!is_this_device, |row| {
                let host = host.clone();
                row.child(small_button(
                    ("settings-sync-remove-host", index),
                    "Remove",
                    disabled,
                    tab_stops,
                    cx,
                    move |modal, window, cx| modal.remove_host(host.clone(), window, cx),
                ))
            });
        v_flex()
            .gap_1()
            .py_1()
            .child(row)
            .when(is_this_device, |container| {
                let label_focus_handle = self
                    .label_editor
                    .focus_handle(cx)
                    .tab_index(0)
                    .tab_stop(true);
                tab_stops.register_handle(label_focus_handle.clone());
                container
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .px_2()
                                    .py_1()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(cx.theme().colors().border)
                                    .track_focus(&label_focus_handle)
                                    .focus(|style| {
                                        style.border_color(cx.theme().colors().border_focused)
                                    })
                                    .child(self.label_editor.clone()),
                            )
                            .child(small_button(
                                "settings-sync-rename-device",
                                "Rename",
                                disabled,
                                tab_stops,
                                cx,
                                |modal, window, cx| modal.rename_this_device(window, cx),
                            )),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(muted_label("Move this device"))
                            .child(render_group_choices(
                                "settings-sync-move-this-device",
                                move_choices,
                                None,
                                move_disabled,
                                tab_stops,
                                cx,
                                |modal, choice, window, cx| {
                                    modal.move_this_device(choice, window, cx)
                                },
                            )),
                    )
            })
            .into_any_element()
    }

    fn render_history(&self, tab_stops: &mut ModalTabStops, cx: &mut Context<Self>) -> Section {
        let section = titled_section("Recent History");
        let Some(history_state) = self.history_for_current_account(cx) else {
            return section.child(muted_label(unavailable_text(self.history.loading)));
        };
        let history = &history_state.revisions;
        if history.is_empty() {
            return section.child(muted_label("No synced versions yet."));
        }
        let disabled = !self.can_restore_history(cx);
        let mut section = section;
        for (index, revision) in history.iter().enumerate() {
            let version = revision.version;
            let time = format_cloud_timestamp(&revision.created_at);
            section = section.child(
                spaced_row()
                    .child(
                        Label::new(format!("Version {version}, {time}"))
                            .size(LabelSize::Small)
                            .truncate(),
                    )
                    .child(small_button(
                        ("settings-sync-restore", index),
                        "Restore",
                        disabled,
                        tab_stops,
                        cx,
                        move |modal, window, cx| modal.restore_revision(version, window, cx),
                    )),
            );
        }
        section
    }

    fn render_erase(
        &self,
        signed_in: bool,
        has_group: bool,
        tab_stops: &mut ModalTabStops,
        cx: &mut Context<Self>,
    ) -> Section {
        let group_erase_disabled = self.operation_in_flight
            || self.hosts.loading
            || self.hosts.error.is_some()
            || self.this_host(cx).is_none();
        let account_erase_disabled = self.operation_in_flight;
        let section = titled_section("Cloud Data");
        if !signed_in {
            return section.child(muted_label("Sign in to Zed to erase cloud copies."));
        }
        section.child(
            h_flex()
                .flex_wrap()
                .gap_2()
                .when(has_group, |buttons| {
                    buttons.child(debug_tagged(
                        "settings-sync-erase-group",
                        sync_button(
                            "settings-sync-erase-group",
                            "Erase This Group's Cloud Copy",
                            ButtonStyle::Outlined,
                            group_erase_disabled,
                            tab_stops,
                            cx,
                            |modal, window, cx| {
                                modal.erase(SyncedSettingsErasureScope::Group, window, cx)
                            },
                        )
                        .color(Color::Error),
                    ))
                })
                .child(debug_tagged(
                    "settings-sync-erase-account",
                    sync_button(
                        "settings-sync-erase-account",
                        "Erase All My Cloud Copies",
                        ButtonStyle::Outlined,
                        account_erase_disabled,
                        tab_stops,
                        cx,
                        |modal, window, cx| {
                            modal.erase(SyncedSettingsErasureScope::Account, window, cx)
                        },
                    )
                    .color(Color::Error),
                )),
        )
    }
}

impl EventEmitter<DismissEvent> for SettingsSyncStatusModal {}

impl Focusable for SettingsSyncStatusModal {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ModalView for SettingsSyncStatusModal {}

impl Render for SettingsSyncStatusModal {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let feature_enabled = cx.has_flag::<SettingsSyncFeatureFlag>();
        let signed_in = self.engine.read(cx).account_id().is_some();
        let this_system_id = self.engine.read(cx).this_system_id();
        let has_group = self.current_group_id(cx).is_some();
        let errors = self
            .operation_error
            .iter()
            .chain(self.hosts.error.iter())
            .chain(self.history.error.iter())
            .cloned();
        let busy = self.hosts.loading || self.history.loading || self.operation_in_flight;

        let mut tab_stops = mem::take(&mut self.tab_stops);
        tab_stops.begin_frame();
        let body = modal_body("settings-sync-status-body", &self.scroll_handle, cx)
            .child(self.render_status(feature_enabled, &mut tab_stops, cx))
            .when(feature_enabled, |body| {
                body.children(self.render_conflicts(&mut tab_stops, cx))
                    .child(self.render_devices(this_system_id.as_deref(), &mut tab_stops, cx))
                    .child(self.render_history(&mut tab_stops, cx))
            })
            .child(self.render_erase(signed_in, has_group, &mut tab_stops, cx))
            .child(Section::new().child(render_exclusions(&self.exclusions)));
        tab_stops.end_frame();
        self.tab_stops = tab_stops;

        modal_shell("settings-sync-status-modal", rems(40.), window, cx)
            .key_context("SettingsSyncStatusModal")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::cancel))
            .on_action(cx.listener(Self::select_next))
            .on_action(cx.listener(Self::select_previous))
            .on_action(cx.listener(Self::confirm))
            .child(modal_header("Settings Sync"))
            .child(body)
            .children(render_errors(errors, cx))
            .child(ModalFooter::new().end_slot::<Label>(busy.then(|| muted_label("Working…"))))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use cloud_api_client::SyncedSettings;
    use futures::channel::oneshot;
    use gpui::{
        Action as _, KeyBinding, KeyDownEvent, KeyUpEvent, Keystroke, Modifiers, MouseButton,
        MouseDownEvent, MouseUpEvent, PlatformInput, TestAppContext, VisualTestContext, size,
    };
    use serde_json::{Map, Value, json};
    use settings_sync::{FakeSettingsSyncBackend, FakeSettingsSyncServer};

    use super::*;
    use crate::zed::settings_sync_notifications::tests::{
        add_workspace, has_notification, init_test, read_settings, settle, turn_sync_on,
        write_settings,
    };

    #[gpui::test]
    async fn test_consent_acceptance_and_failed_turn_off_second_cancel_dismisses(
        cx: &mut TestAppContext,
    ) {
        let server = FakeSettingsSyncServer::new();
        let (fs, engine) = init_test(server, cx).await;
        let account_id = engine.read_with(cx, |engine, _| engine.account_id().unwrap());
        let (workspace, cx) = add_workspace(&fs, cx).await;
        cx.simulate_resize(size(px(1100.), px(640.)));

        turn_sync_on(cx).await;
        assert_eq!(
            shown_decision(&workspace, cx),
            Some(PendingDecision::Consent { account_id })
        );
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.debug_bounds(CONSENT_SYSTEM_ID_DISCLOSURE).is_some());
        assert!(cx.debug_bounds("settings-sync-exclusions").is_some());

        fs.set_write_error(paths::settings_file(), Some("permission denied"));
        let cancel_bounds = cx.debug_bounds("settings-sync-consent-cancel").unwrap();
        cx.simulate_click(cancel_bounds.center(), Modifiers::none());
        settle(cx);
        assert_eq!(
            (
                shown_decision(&workspace, cx),
                decision_modal(&workspace, cx).read_with(cx, |modal, _| (
                    modal.error.is_some(),
                    modal.turn_off_failed
                )),
            ),
            (Some(PendingDecision::Consent { account_id }), (true, true))
        );

        cx.update(|window, cx| window.draw(cx).clear(cx));
        let cancel_bounds = cx.debug_bounds("settings-sync-consent-cancel").unwrap();
        cx.simulate_click(cancel_bounds.center(), Modifiers::none());
        settle(cx);
        assert_eq!(
            (
                shown_decision(&workspace, cx),
                has_notification::<SettingsSyncDecisionNotification>(&workspace, cx),
            ),
            (None, true)
        );

        fs.set_write_error(paths::settings_file(), None);
        cx.update(|window, cx| {
            open_decision_modal(engine.clone(), Some(window.window_handle()), cx);
        });
        settle(cx);
        decision_modal(&workspace, cx).update(cx, |modal, cx| modal.accept_consent(cx));
        settle(cx);
        assert_eq!(
            (
                shown_decision(&workspace, cx),
                engine.read_with(cx, |engine, cx| engine.activity(cx)),
            ),
            (None, SyncActivity::On)
        );
    }

    #[gpui::test]
    async fn test_join_group_picker_and_first_sync_complete_untruncated_preview(
        cx: &mut TestAppContext,
    ) {
        let backend = Arc::new(FakeSettingsSyncBackend::default());
        let existing_device = FakeSettingsSyncServer::in_group(backend.clone(), "existing-group");
        let long_remote_value = "r".repeat(140);
        let long_local_value = "l".repeat(140);
        let mut remote_languages = Map::new();
        for index in 0..210 {
            remote_languages.insert(
                format!("lang_{index:03}"),
                json!({ "tab_size": (index % 8) + 1 }),
            );
        }
        existing_device.set_doc(SyncedSettings {
            version: 1,
            schema_epoch: 1,
            doc: json!({
                "theme": long_remote_value,
                "languages": Value::Object(remote_languages),
            }),
            updated_by_system_id: String::from("existing-device"),
            provenance: BTreeMap::new(),
            last_redaction_version: 0,
            tombstone_floor_version: 0,
        });

        let server = FakeSettingsSyncServer::unregistered(backend);
        let (fs, _engine) = init_test(server.clone(), cx).await;
        write_settings(&fs, json!({ "theme": long_local_value })).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        cx.simulate_resize(size(px(1100.), px(720.)));

        turn_sync_on(cx).await;
        decision_modal(&workspace, cx).update(cx, |modal, cx| modal.accept_consent(cx));
        settle(cx);
        assert!(matches!(
            shown_decision(&workspace, cx),
            Some(PendingDecision::JoinGroup { .. })
        ));

        decision_modal(&workspace, cx).update(cx, |modal, cx| {
            modal.join_group(
                SyncedSettingsGroupTarget::Existing {
                    group_id: String::from("existing-group"),
                },
                cx,
            );
        });
        settle(cx);
        assert!(matches!(
            shown_decision(&workspace, cx),
            Some(PendingDecision::FirstSync(_))
        ));

        let (local_change_count, has_full_remote_line) =
            decision_modal(&workspace, cx).read_with(cx, |modal, _| {
                let option = modal
                    .first_sync_options
                    .iter()
                    .find(|option| option.choice == FirstSyncChoice::ReplaceLocal)
                    .unwrap();
                let expected_theme_change =
                    format!("change /theme: \"{long_local_value}\" → \"{long_remote_value}\"");
                let has_exact_line = option
                    .local_changes
                    .iter()
                    .any(|line| line.as_ref() == expected_theme_change);
                (option.local_changes.len(), has_exact_line)
            });
        assert_eq!(local_change_count, 211);
        assert!(has_full_remote_line);

        decision_modal(&workspace, cx).update(cx, |modal, cx| {
            modal.select_first_sync_choice(FirstSyncChoice::ReplaceLocal, cx);
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(
            cx.debug_bounds("settings-sync-first-sync-preview")
                .is_some()
        );

        decision_modal(&workspace, cx).update(cx, |modal, cx| {
            let (preview, choice) = modal.last_rendered_first_sync.clone().unwrap();
            assert_eq!(choice, FirstSyncChoice::ReplaceLocal);
            modal.choose_first_sync(choice, preview, cx);
        });
        settle(cx);

        assert_eq!(
            (
                shown_decision(&workspace, cx),
                server.group_id(),
                read_settings(&fs).await["theme"].as_str().map(String::from),
            ),
            (
                None,
                Some(String::from("existing-group")),
                Some(long_remote_value)
            )
        );
    }

    #[gpui::test]
    async fn test_status_modal_reconnect_invalidates_cached_and_in_flight_metadata(
        cx: &mut TestAppContext,
    ) {
        let backend = Arc::new(FakeSettingsSyncBackend::default());
        let server = FakeSettingsSyncServer::in_group(backend.clone(), "group-a");
        let (fs, engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        cx.simulate_resize(size(px(1100.), px(720.)));
        enable_and_consent(&workspace, cx).await;

        let modal = open_status_modal(&workspace, cx);
        assert_eq!(open_status_modal(&workspace, cx), modal);
        let initial_history_calls = backend.list_history_calls();
        assert_eq!(
            modal.read_with(cx, |modal, _| (
                modal.hosts.value.as_ref().map(|hosts| hosts.hosts.len()),
                modal.hosts.loaded_for.is_some(),
                modal.history.loaded_for.is_some(),
            )),
            (Some(1), true, true)
        );

        server.set_websocket_connected(false);
        settle(cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(
            cx.debug_bounds("settings-sync-live-updates-unavailable")
                .is_some()
        );

        let _second_device = FakeSettingsSyncServer::in_group(backend.clone(), "group-b");
        server.set_websocket_connected(true);
        settle(cx);
        let history_calls_after_first_reconnect = backend.list_history_calls();
        assert_eq!(
            modal.read_with(cx, |modal, _| (
                modal.hosts.value.as_ref().map(|hosts| hosts.hosts.len()),
                modal.hosts.loading,
                modal.history.loading,
            )),
            (Some(2), false, false)
        );
        assert!(history_calls_after_first_reconnect > initial_history_calls);

        server.set_websocket_connected(false);
        settle(cx);
        let hosts_cancelled = Arc::new(AtomicBool::new(false));
        let history_cancelled = Arc::new(AtomicBool::new(false));
        let (_hosts_tx, hosts_rx) = oneshot::channel::<()>();
        let (_history_tx, history_rx) = oneshot::channel::<()>();
        modal.update(cx, |modal, cx| {
            modal.hosts.loading = true;
            modal.history.loading = true;
            modal.hosts.loaded_for = None;
            modal.history.loaded_for = None;
            let hosts_flag = hosts_cancelled.clone();
            modal.hosts.task = cx.background_spawn(async move {
                let _guard = DropFlag(hosts_flag);
                hosts_rx.await.ok();
            });
            let history_flag = history_cancelled.clone();
            modal.history.task = cx.background_spawn(async move {
                let _guard = DropFlag(history_flag);
                history_rx.await.ok();
            });
        });
        cx.run_until_parked();

        let _third_device = FakeSettingsSyncServer::in_group(backend.clone(), "group-c");
        server.set_websocket_connected(true);
        settle(cx);
        assert_eq!(
            (
                hosts_cancelled.load(Ordering::SeqCst),
                history_cancelled.load(Ordering::SeqCst),
                modal.read_with(cx, |modal, _| (
                    modal.hosts.value.as_ref().map(|hosts| hosts.hosts.len()),
                    modal.hosts.loading,
                    modal.history.loading,
                )),
                engine.read_with(cx, |engine, cx| engine.activity(cx)),
            ),
            (true, true, (Some(3), false, false), SyncActivity::On)
        );
        assert!(backend.list_history_calls() > history_calls_after_first_reconnect);
    }

    #[gpui::test]
    async fn test_status_modal_rename_move_this_device_and_evict_host(cx: &mut TestAppContext) {
        let backend = Arc::new(FakeSettingsSyncBackend::default());
        let server = FakeSettingsSyncServer::in_group(backend.clone(), "group-a");
        let peer_in_group_a = FakeSettingsSyncServer::in_group(backend.clone(), "group-a");
        let _device_in_group_b = FakeSettingsSyncServer::in_group(backend.clone(), "group-b");
        let (fs, _engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        cx.simulate_resize(size(px(1100.), px(720.)));
        enable_and_consent(&workspace, cx).await;

        let modal = open_status_modal(&workspace, cx);
        let history_calls_before_rename = backend.list_history_calls();

        modal.update_in(cx, |modal, window, cx| {
            modal.label_editor.update(cx, |editor, cx| {
                editor.set_text("  Work Laptop  ", window, cx);
            });
            modal.rename_this_device(window, cx);
        });
        settle(cx);

        assert_eq!(
            (
                modal.read_with(cx, |modal, cx| (
                    modal.this_host(cx).map(|host| host.label.clone()),
                    modal.label_editor.read(cx).text(cx),
                )),
                backend.list_history_calls(),
            ),
            (
                (
                    Some(String::from("Work Laptop")),
                    String::from("Work Laptop")
                ),
                history_calls_before_rename,
            )
        );

        let peer_host = modal.read_with(cx, |modal, cx| {
            let this_system_id = modal.engine.read(cx).this_system_id().unwrap();
            modal
                .hosts_for_current_account(cx)
                .unwrap()
                .hosts
                .iter()
                .find(|host| host.group_id == "group-a" && host.system_id != this_system_id)
                .cloned()
                .unwrap()
        });
        let removed_system_id = peer_host.system_id.clone();
        modal.update_in(cx, |modal, window, cx| {
            modal.remove_host(peer_host, window, cx);
        });
        answer_prompt("Remove", cx);
        assert_eq!(
            (
                peer_in_group_a.group_id(),
                modal.read_with(cx, |modal, cx| {
                    modal
                        .hosts_for_current_account(cx)
                        .unwrap()
                        .hosts
                        .iter()
                        .any(|host| host.system_id == removed_system_id)
                }),
            ),
            (None, false)
        );

        let move_to_group_b = modal.read_with(cx, |modal, cx| {
            let hosts = &modal.hosts_for_current_account(cx).unwrap().hosts;
            move_group_choices(hosts, "group-a")
                .into_iter()
                .find(|choice| {
                    choice.target
                        == SyncedSettingsGroupTarget::Existing {
                            group_id: String::from("group-b"),
                        }
                })
                .unwrap()
        });
        modal.update_in(cx, |modal, window, cx| {
            modal.move_this_device(move_to_group_b, window, cx);
        });
        answer_prompt("Move", cx);
        assert_eq!(server.group_id(), Some(String::from("group-b")));
    }

    #[gpui::test]
    async fn test_status_modal_conflicts_history_restore_and_cloud_erasure(
        cx: &mut TestAppContext,
    ) {
        let server = FakeSettingsSyncServer::new();
        let (fs, engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        cx.simulate_resize(size(px(1100.), px(720.)));
        enable_and_consent(&workspace, cx).await;
        write_settings(
            &fs,
            json!({ "settings_sync": { "enabled": true }, "tab_size": 4 }),
        )
        .await;
        settle(cx);
        let tab_size_4_version = server.doc().unwrap().version;
        assert_eq!(tab_size_4_version, 2);

        write_settings(
            &fs,
            json!({ "settings_sync": { "enabled": true }, "tab_size": 6 }),
        )
        .await;
        settle(cx);
        assert_eq!(server.doc().unwrap().version, 3);

        let long_remote = "c".repeat(120);
        let long_local = "m".repeat(120);
        let synced = server.doc().unwrap();
        server.set_doc(SyncedSettings {
            version: synced.version + 1,
            doc: json!({ "tab_size": 8, "theme": long_remote }),
            updated_by_system_id: String::from("other-host"),
            ..synced
        });
        write_settings(
            &fs,
            json!({
                "settings_sync": { "enabled": true },
                "tab_size": 2,
                "theme": long_local,
            }),
        )
        .await;
        settle(cx);

        let modal = open_status_modal(&workspace, cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            (
                cx.debug_bounds("settings-sync-conflicts-list").is_some(),
                cx.debug_bounds("settings-sync-conflict-0").is_some(),
                cx.debug_bounds("settings-sync-conflict-1").is_some(),
            ),
            (true, true, true)
        );
        let formatted_theme_conflict = engine.read_with(cx, |engine, _| {
            let conflict = engine
                .recent_conflicts()
                .unwrap()
                .conflicts
                .iter()
                .find(|conflict| conflict.path.to_string() == "/theme")
                .unwrap();
            format_conflict(conflict)
        });
        assert_eq!(
            formatted_theme_conflict,
            format!("kept \"{long_remote}\"; yours was \"{long_local}\"")
        );

        modal.update_in(cx, |modal, window, cx| {
            let paths = modal
                .engine
                .read(cx)
                .recent_conflicts()
                .unwrap()
                .conflicts
                .iter()
                .map(|conflict| conflict.path.clone())
                .collect::<Vec<_>>();
            modal.run_operation(None, window, cx, move |engine, cx| {
                engine.revert_conflicts(&paths, cx)
            });
        });
        settle(cx);
        assert_eq!(
            (
                engine.read_with(cx, |engine, _| engine.recent_conflicts().is_none()),
                read_settings(&fs).await["tab_size"].clone(),
                read_settings(&fs).await["theme"].as_str().map(String::from),
            ),
            (true, json!(2), Some(long_local))
        );

        modal.update_in(cx, |modal, window, cx| {
            modal.restore_revision(tab_size_4_version, window, cx);
        });
        answer_prompt("Restore", cx);
        assert_eq!(read_settings(&fs).await["tab_size"], json!(4));

        modal.update_in(cx, |modal, window, cx| {
            modal.erase(SyncedSettingsErasureScope::Group, window, cx);
        });
        answer_prompt("Erase", cx);
        assert_eq!(
            (
                engine.read_with(cx, |engine, cx| engine.activity(cx)),
                server.doc().is_none(),
            ),
            (SyncActivity::Off, true)
        );

        modal.update_in(cx, |modal, window, cx| {
            modal.erase(SyncedSettingsErasureScope::Account, window, cx);
        });
        answer_prompt("Erase All", cx);
        assert_eq!(
            (
                engine.read_with(cx, |engine, cx| engine.activity(cx)),
                server.group_id(),
            ),
            (SyncActivity::Off, None)
        );
    }

    #[gpui::test]
    async fn test_first_sync_choose_binds_to_rendered_preview_snapshot(cx: &mut TestAppContext) {
        let backend = Arc::new(FakeSettingsSyncBackend::default());
        let existing_device = FakeSettingsSyncServer::in_group(backend.clone(), "existing-group");
        existing_device.set_doc(SyncedSettings {
            version: 1,
            schema_epoch: 1,
            doc: json!({ "tab_size": 4 }),
            updated_by_system_id: String::from("existing-device"),
            provenance: BTreeMap::new(),
            last_redaction_version: 0,
            tombstone_floor_version: 0,
        });

        let server = FakeSettingsSyncServer::unregistered(backend);
        let (fs, engine) = init_test(server, cx).await;
        write_settings(&fs, json!({ "tab_size": 2, "theme": "local-theme" })).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        cx.simulate_resize(size(px(1100.), px(720.)));

        turn_sync_on(cx).await;
        decision_modal(&workspace, cx).update(cx, |modal, cx| modal.accept_consent(cx));
        settle(cx);
        decision_modal(&workspace, cx).update(cx, |modal, cx| {
            modal.join_group(
                SyncedSettingsGroupTarget::Existing {
                    group_id: String::from("existing-group"),
                },
                cx,
            );
        });
        settle(cx);

        decision_modal(&workspace, cx).update(cx, |modal, cx| {
            modal.select_first_sync_choice(FirstSyncChoice::ReplaceLocal, cx);
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let choose_bounds = cx.debug_bounds("settings-sync-first-sync-choose").unwrap();

        existing_device.set_doc(SyncedSettings {
            version: 2,
            schema_epoch: 1,
            doc: json!({ "tab_size": 8 }),
            updated_by_system_id: String::from("existing-device"),
            provenance: BTreeMap::new(),
            last_redaction_version: 0,
            tombstone_floor_version: 0,
        });
        let modal = decision_modal(&workspace, cx);
        let stale_click_position = choose_bounds.center();
        cx.update(|window, cx| {
            modal.update(cx, |modal, cx| {
                if let Some(PendingDecision::FirstSync(preview)) = modal.decision.as_mut() {
                    preview.remote_version = Some(2);
                    for (path, value) in &mut preview.remote {
                        if path.to_string() == "/tab_size" {
                            *value = json!(8);
                        }
                    }
                }
                modal.confirm(&menu::Confirm, window, cx);
            });
            window.dispatch_event(
                PlatformInput::MouseDown(MouseDownEvent {
                    button: MouseButton::Left,
                    position: stale_click_position,
                    modifiers: Modifiers::none(),
                    click_count: 1,
                    first_mouse: false,
                }),
                cx,
            );
            let mouse_up = window.dispatch_event(
                PlatformInput::MouseUp(MouseUpEvent {
                    button: MouseButton::Left,
                    position: stale_click_position,
                    modifiers: Modifiers::none(),
                    click_count: 1,
                }),
                cx,
            );
            assert!(!mouse_up.propagate);
        });
        engine.update(cx, |engine, cx| engine.retry(cx));
        settle(cx);
        assert_eq!(
            (
                read_settings(&fs).await["tab_size"].clone(),
                shown_decision(&workspace, cx).and_then(|decision| match decision {
                    PendingDecision::FirstSync(preview) => preview.remote_version,
                    _ => None,
                }),
            ),
            (json!(2), Some(2))
        );

        cx.update(|window, cx| window.draw(cx).clear(cx));
        let choose_bounds = cx.debug_bounds("settings-sync-first-sync-choose").unwrap();
        cx.simulate_click(choose_bounds.center(), Modifiers::none());
        settle(cx);
        assert_eq!(
            (
                shown_decision(&workspace, cx),
                read_settings(&fs).await["tab_size"].clone(),
                read_settings(&fs).await.get("theme").cloned(),
            ),
            (None, json!(8), None)
        );
    }

    #[gpui::test]
    async fn test_decision_modal_keyboard_navigation(cx: &mut TestAppContext) {
        let backend = Arc::new(FakeSettingsSyncBackend::default());
        let existing_device = FakeSettingsSyncServer::in_group(backend.clone(), "existing-group");
        existing_device.set_doc(SyncedSettings {
            version: 1,
            schema_epoch: 1,
            doc: json!({ "tab_size": 4 }),
            updated_by_system_id: String::from("existing-device"),
            provenance: BTreeMap::new(),
            last_redaction_version: 0,
            tombstone_floor_version: 0,
        });

        let server = FakeSettingsSyncServer::unregistered(backend);
        let (fs, _engine) = init_test(server.clone(), cx).await;
        write_settings(&fs, json!({ "tab_size": 2, "theme": "local-theme" })).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        cx.simulate_resize(size(px(1100.), px(720.)));

        turn_sync_on(cx).await;
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(
            decision_modal(&workspace, cx).read_with(cx, |modal, _| modal.selected_consent_choice),
            ConsentChoice::Cancel
        );

        cx.dispatch_action(menu::SelectNext);
        assert_eq!(
            decision_modal(&workspace, cx).read_with(cx, |modal, _| modal.selected_consent_choice),
            ConsentChoice::Enable
        );
        cx.dispatch_action(menu::SelectPrevious);
        assert_eq!(
            decision_modal(&workspace, cx).read_with(cx, |modal, _| modal.selected_consent_choice),
            ConsentChoice::Cancel
        );
        cx.dispatch_action(menu::SelectNext);
        cx.dispatch_action(menu::Confirm);
        settle(cx);

        assert_eq!(
            decision_modal(&workspace, cx)
                .read_with(cx, |modal, _| modal.selected_join_group_target.clone()),
            Some(SyncedSettingsGroupTarget::Existing {
                group_id: String::from("existing-group"),
            })
        );
        cx.dispatch_action(menu::SelectNext);
        assert_eq!(
            decision_modal(&workspace, cx)
                .read_with(cx, |modal, _| modal.selected_join_group_target.clone()),
            Some(SyncedSettingsGroupTarget::New)
        );
        cx.dispatch_action(menu::SelectPrevious);
        assert_eq!(
            decision_modal(&workspace, cx)
                .read_with(cx, |modal, _| modal.selected_join_group_target.clone()),
            Some(SyncedSettingsGroupTarget::Existing {
                group_id: String::from("existing-group"),
            })
        );
        cx.dispatch_action(menu::Confirm);
        settle(cx);
        assert!(matches!(
            shown_decision(&workspace, cx),
            Some(PendingDecision::FirstSync(_))
        ));
        assert_eq!(
            decision_modal(&workspace, cx)
                .read_with(cx, |modal, _| modal.selected_first_sync_choice),
            Some(FirstSyncChoice::Merge)
        );
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.update(|window, cx| {
            window.dispatch_action(menu::SelectNext.boxed_clone(), cx);
            window.dispatch_action(menu::Confirm.boxed_clone(), cx);
        });
        settle(cx);
        assert!(matches!(
            shown_decision(&workspace, cx),
            Some(PendingDecision::FirstSync(_))
        ));
        assert_eq!(
            decision_modal(&workspace, cx)
                .read_with(cx, |modal, _| modal.selected_first_sync_choice),
            Some(FirstSyncChoice::ReplaceLocal)
        );
        assert_eq!(read_settings(&fs).await["tab_size"], json!(2));
        cx.dispatch_action(menu::SelectNext);
        assert_eq!(
            decision_modal(&workspace, cx)
                .read_with(cx, |modal, _| modal.selected_first_sync_choice),
            Some(FirstSyncChoice::ReplaceRemote)
        );
        cx.dispatch_action(menu::SelectPrevious);
        assert_eq!(
            decision_modal(&workspace, cx)
                .read_with(cx, |modal, _| modal.selected_first_sync_choice),
            Some(FirstSyncChoice::ReplaceLocal)
        );
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.dispatch_action(menu::Confirm);
        settle(cx);

        assert_eq!(
            (
                shown_decision(&workspace, cx),
                server.group_id(),
                read_settings(&fs).await["tab_size"].clone(),
                read_settings(&fs).await.get("theme").cloned(),
            ),
            (None, Some(String::from("existing-group")), json!(4), None)
        );
    }

    #[gpui::test]
    async fn test_status_modal_reloads_hosts_after_sync_and_clears_on_account_switch(
        cx: &mut TestAppContext,
    ) {
        let backend = Arc::new(FakeSettingsSyncBackend::default());
        let server = FakeSettingsSyncServer::in_group(backend, "group-a");
        let (fs, engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        cx.simulate_resize(size(px(1100.), px(720.)));
        enable_and_consent(&workspace, cx).await;

        let modal = open_status_modal(&workspace, cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let pane_focused = Arc::new(AtomicBool::new(false));
        let pane_focus_handle = workspace.read_with(cx, |workspace, cx| {
            workspace.active_pane().read(cx).focus_handle(cx)
        });
        let _pane_focus_subscription = cx.update(|window, cx| {
            let pane_focused = pane_focused.clone();
            window.on_focus_in(&pane_focus_handle, cx, move |_, _| {
                pane_focused.store(true, Ordering::SeqCst);
            })
        });
        let tab_stops = modal.read_with(cx, |modal, _| modal.tab_stops.rendered.clone());
        assert!(tab_stops.len() >= 3);
        for expected in &tab_stops {
            cx.dispatch_action(menu::SelectNext);
            assert_eq!(
                cx.update(|window, cx| {
                    let focus_handle = modal.focus_handle(cx);
                    (
                        focus_handle.contains_focused(window, cx),
                        focus_handle.is_focused(window),
                        expected.contains_focused(window, cx),
                    )
                }),
                (true, false, true)
            );
        }
        cx.dispatch_action(menu::SelectNext);
        assert!(cx.update(|window, cx| tab_stops[0].contains_focused(window, cx)));
        cx.dispatch_action(menu::SelectPrevious);
        assert!(
            cx.update(|window, cx| tab_stops[tab_stops.len() - 1].contains_focused(window, cx))
        );
        assert!(!pane_focused.load(Ordering::SeqCst));
        let initial_version = modal.read_with(cx, |modal, cx| {
            modal
                .this_host(cx)
                .and_then(|host| host.last_synced_version)
        });
        assert_eq!(initial_version, Some(1));

        write_settings(
            &fs,
            json!({ "settings_sync": { "enabled": true }, "tab_size": 4 }),
        )
        .await;
        settle(cx);
        let updated_version = modal.read_with(cx, |modal, cx| {
            modal
                .this_host(cx)
                .and_then(|host| host.last_synced_version)
        });
        assert_eq!(updated_version, Some(2));

        let stale_operation_started = Arc::new(AtomicBool::new(false));
        let stale_started_flag = stale_operation_started.clone();
        modal.update_in(cx, |modal, window, cx| {
            modal.run_operation(
                Some(Confirmation {
                    message: String::from("Confirm stale operation?"),
                    detail: String::from("Should not run after account switch."),
                    confirm: "Confirm",
                }),
                window,
                cx,
                move |_, _| {
                    stale_started_flag.store(true, Ordering::SeqCst);
                    Task::ready(Ok(()))
                },
            );
        });
        cx.run_until_parked();
        assert!(modal.read_with(cx, |modal, _| modal.operation_in_flight));

        server.set_account(Some(2), None);
        engine.update(cx, |engine, cx| engine.retry(cx));
        settle(cx);
        assert_eq!(
            modal.read_with(cx, |modal, cx| (
                modal.operation_in_flight,
                modal.hosts.value.as_ref().map(|hosts| hosts.account_id),
                modal
                    .hosts_for_current_account(cx)
                    .map(|hosts| hosts.hosts.len()),
            )),
            (false, Some(2), Some(0))
        );
        answer_prompt("Confirm", cx);
        assert!(!stale_operation_started.load(Ordering::SeqCst));
    }

    #[gpui::test]
    async fn test_kept_local_for_exclusions_conflict_requires_confirmation(
        cx: &mut TestAppContext,
    ) {
        let server = FakeSettingsSyncServer::new();
        let (fs, engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        cx.simulate_resize(size(px(1100.), px(720.)));
        enable_and_consent(&workspace, cx).await;

        write_settings(
            &fs,
            json!({
                "settings_sync": {
                    "enabled": true,
                    "exclude": ["/terminal/env"],
                },
                "tab_size": 4,
                "terminal": {
                    "font_size": 14,
                    "env": { "TERM_SECRET": "keep-local" },
                },
            }),
        )
        .await;
        settle(cx);

        let synced = server.doc().unwrap();
        server.set_doc(SyncedSettings {
            version: synced.version + 1,
            doc: json!({ "tab_size": 8, "terminal": serde_json::Value::Null }),
            updated_by_system_id: String::from("other-host"),
            ..synced
        });
        write_settings(
            &fs,
            json!({
                "settings_sync": {
                    "enabled": true,
                    "exclude": ["/terminal/env"],
                },
                "tab_size": 2,
                "terminal": {
                    "font_size": 14,
                    "env": { "TERM_SECRET": "keep-local" },
                },
            }),
        )
        .await;
        settle(cx);

        let conflicts = engine
            .read_with(cx, |engine, _| engine.recent_conflicts().cloned())
            .unwrap()
            .conflicts;
        let kept_remote = conflicts
            .iter()
            .find(|conflict| conflict.resolution == ConflictResolution::KeptRemote)
            .unwrap();
        let kept_local = conflicts
            .iter()
            .find(|conflict| conflict.resolution == ConflictResolution::KeptLocalForExclusions)
            .unwrap();

        assert!(
            conflict_revert_confirmation(std::slice::from_ref(kept_remote), "Use Mine").is_none()
        );
        let single_confirmation =
            conflict_revert_confirmation(std::slice::from_ref(kept_local), "Use Cloud").unwrap();
        assert_eq!(single_confirmation.confirm, "Use Cloud");
        assert_eq!(
            single_confirmation.detail,
            "Excluded local settings under /terminal will be removed from your settings.json and replaced with the cloud value."
        );
        let batch_confirmation = conflict_revert_confirmation(&conflicts, "Revert All").unwrap();
        assert_eq!(batch_confirmation.confirm, "Revert All");
        assert_eq!(
            batch_confirmation.detail,
            "Excluded local settings under /terminal will be removed from your settings.json."
        );
    }

    #[gpui::test]
    async fn test_decision_modal_tab_focuses_secondary_buttons_and_confirm_propagates(
        cx: &mut TestAppContext,
    ) {
        let backend = Arc::new(FakeSettingsSyncBackend::default());
        let existing_device = FakeSettingsSyncServer::in_group(backend.clone(), "existing-group");
        existing_device.set_doc(SyncedSettings {
            version: 1,
            schema_epoch: 1,
            doc: json!({ "tab_size": 4 }),
            updated_by_system_id: String::from("existing-device"),
            provenance: BTreeMap::new(),
            last_redaction_version: 0,
            tombstone_floor_version: 0,
        });

        let server = FakeSettingsSyncServer::unregistered(backend);
        let (fs, engine) = init_test(server.clone(), cx).await;
        write_settings(&fs, json!({ "tab_size": 2 })).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        cx.simulate_resize(size(px(1100.), px(720.)));
        cx.update(|_, cx| {
            cx.bind_keys([
                KeyBinding::new("tab", menu::SelectNext, None),
                KeyBinding::new("shift-tab", menu::SelectPrevious, None),
                KeyBinding::new("down", menu::SelectNext, None),
                KeyBinding::new("up", menu::SelectPrevious, None),
                KeyBinding::new("enter", menu::Confirm, None),
            ]);
        });

        turn_sync_on(cx).await;
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let modal = decision_modal(&workspace, cx);
        cx.simulate_keystrokes("tab");
        assert_eq!(
            cx.update(|window, cx| {
                let modal_ref = modal.read(cx);
                let privacy_focused = modal_ref
                    .tab_stops
                    .handle_for("settings-sync-privacy-policy")
                    .is_some_and(|handle| handle.is_focused(window));
                (modal_ref.selected_consent_choice, privacy_focused)
            }),
            (ConsentChoice::Cancel, true)
        );

        cx.dispatch_action(menu::Confirm);
        settle(cx);
        assert!(matches!(
            shown_decision(&workspace, cx),
            Some(PendingDecision::Consent { .. })
        ));

        cx.simulate_keystrokes("shift-tab");
        assert!(cx.update(|window, cx| {
            modal
                .read(cx)
                .tab_stops
                .handle_for("settings-sync-consent-enable")
                .is_some_and(|handle| handle.is_focused(window))
        }));

        cx.simulate_keystrokes("down");
        assert_eq!(
            cx.update(|window, cx| {
                let modal_ref = modal.read(cx);
                (
                    modal_ref.focus_handle.is_focused(window),
                    modal_ref.selected_consent_choice,
                )
            }),
            (true, ConsentChoice::Enable)
        );
        cx.dispatch_action(menu::Confirm);
        settle(cx);
        assert!(matches!(
            shown_decision(&workspace, cx),
            Some(PendingDecision::JoinGroup { .. })
        ));

        let modal = decision_modal(&workspace, cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.simulate_keystrokes("shift-tab");
        assert!(cx.update(|window, cx| {
            modal
                .read(cx)
                .tab_stops
                .handle_for("settings-sync-turn-off")
                .is_some_and(|handle| handle.is_focused(window))
        }));

        cx.dispatch_action(menu::Confirm);
        settle(cx);
        assert_eq!(
            (
                matches!(
                    shown_decision(&workspace, cx),
                    Some(PendingDecision::JoinGroup { .. })
                ),
                server.group_id(),
            ),
            (true, None)
        );

        press_enter(cx);
        settle(cx);
        assert_eq!(
            (
                shown_decision(&workspace, cx),
                server.group_id(),
                engine.read_with(cx, |engine, cx| engine.activity(cx)),
            ),
            (None, None, SyncActivity::Off)
        );
    }

    #[gpui::test]
    async fn test_first_sync_preview_redacts_delete_excluded_changes(cx: &mut TestAppContext) {
        let backend = Arc::new(FakeSettingsSyncBackend::default());
        let existing_device = FakeSettingsSyncServer::in_group(backend.clone(), "existing-group");
        let secret = "super-secret-excluded-token";
        existing_device.set_doc(SyncedSettings {
            version: 1,
            schema_epoch: 1,
            doc: json!({
                "tab_size": 4,
                "terminal": {
                    "env": { "API_TOKEN": secret },
                },
            }),
            updated_by_system_id: String::from("existing-device"),
            provenance: BTreeMap::new(),
            last_redaction_version: 0,
            tombstone_floor_version: 0,
        });

        let server = FakeSettingsSyncServer::unregistered(backend);
        let (fs, _engine) = init_test(server, cx).await;
        write_settings(
            &fs,
            json!({
                "settings_sync": { "exclude": ["/terminal/env"] },
                "tab_size": 2,
            }),
        )
        .await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        cx.simulate_resize(size(px(1100.), px(720.)));

        turn_sync_on(cx).await;
        decision_modal(&workspace, cx).update(cx, |modal, cx| modal.accept_consent(cx));
        settle(cx);
        decision_modal(&workspace, cx).update(cx, |modal, cx| {
            modal.join_group(
                SyncedSettingsGroupTarget::Existing {
                    group_id: String::from("existing-group"),
                },
                cx,
            );
        });
        settle(cx);
        assert!(matches!(
            shown_decision(&workspace, cx),
            Some(PendingDecision::FirstSync(_))
        ));

        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(
            cx.debug_bounds("settings-sync-first-sync-preview")
                .is_some()
        );

        let (merge_remote_changes, leaks_secret) =
            decision_modal(&workspace, cx).read_with(cx, |modal, _| {
                let merge_option = modal
                    .first_sync_options
                    .iter()
                    .find(|option| option.choice == FirstSyncChoice::Merge)
                    .unwrap();
                let leaks_secret = modal.first_sync_options.iter().any(|option| {
                    option
                        .local_changes
                        .iter()
                        .chain(&option.remote_changes)
                        .any(|line| line.as_ref().contains(secret))
                });
                (merge_option.remote_changes.clone(), leaks_secret)
            });
        assert_eq!(
            merge_remote_changes.as_slice(),
            [
                SharedString::from("remove /terminal/env/API_TOKEN (excluded; value redacted)"),
                SharedString::from("add /settings_sync/exclude = [\n  \"/terminal/env\"\n]"),
            ]
        );
        assert!(!leaks_secret);
    }

    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    fn shown_decision(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Option<PendingDecision> {
        workspace
            .read_with(cx, |workspace, cx| {
                workspace
                    .active_modal::<SettingsSyncDecisionModal>(cx)
                    .map(|modal| modal.read(cx).decision.clone())
            })
            .flatten()
    }

    fn decision_modal(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Entity<SettingsSyncDecisionModal> {
        workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_modal::<SettingsSyncDecisionModal>(cx)
            })
            .unwrap()
    }

    async fn enable_and_consent(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) {
        turn_sync_on(cx).await;
        decision_modal(workspace, cx).update(cx, |modal, cx| modal.accept_consent(cx));
        settle(cx);
    }

    fn open_status_modal(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Entity<SettingsSyncStatusModal> {
        workspace.update_in(cx, SettingsSyncStatusModal::open);
        settle(cx);
        workspace
            .read_with(cx, |workspace, cx| {
                workspace.active_modal::<SettingsSyncStatusModal>(cx)
            })
            .unwrap()
    }

    fn answer_prompt(answer: &str, cx: &mut VisualTestContext) {
        cx.run_until_parked();
        cx.simulate_prompt_answer(answer);
        settle(cx);
    }

    fn press_enter(cx: &mut VisualTestContext) {
        let keystroke = Keystroke::parse("enter").unwrap();
        cx.update(|window, cx| {
            window.dispatch_event(
                PlatformInput::KeyDown(KeyDownEvent {
                    keystroke: keystroke.clone(),
                    is_held: false,
                    prefer_character_input: false,
                }),
                cx,
            );
            window.dispatch_event(PlatformInput::KeyUp(KeyUpEvent { keystroke }), cx);
        });
    }
}
