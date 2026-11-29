use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Result;
use fs::Fs;
use gpui::{
    Action as _, AnyElement, App, AppContext as _, Context, DismissEvent, Entity, Global, Task,
    Window,
};
use settings_sync::{
    Conflict, ConflictResolution, PauseReason, SettingsSyncEngine, SettingsSyncEvent, SyncActivity,
};
use ui::{Label, prelude::*};
use workspace::Workspace;
use workspace::notifications::{
    Notification, NotificationId, dismiss_app_notification, show_app_notification,
    simple_message_notification::MessageNotification,
};

use super::migrate::enqueue_settings_migration;
use super::settings_sync_ui::{self, format_conflict, show_operation_failure};

pub fn init(cx: &mut App) {
    let Some(engine) = settings_sync::engine(cx) else {
        return;
    };
    settings_sync_ui::init(cx);
    if let Some(tracker) = try_tracker_mut(cx) {
        tracker.active_conflicts = None;
        for (_, previous_id) in tracker.active_ids.drain().collect::<Vec<_>>() {
            dismiss_app_notification(&previous_id, cx);
        }
    }
    cx.set_global(SettingsSyncNotificationsTracker::default());
    cx.observe(&engine, |engine, cx| {
        let (dismissals, current_conflicts) = {
            let engine = engine.read(cx);
            (
                [
                    (
                        engine.pending_decision().is_none(),
                        NotificationSlot::Decision,
                    ),
                    (
                        engine.activity(cx) != SyncActivity::Off,
                        NotificationSlot::Erased,
                    ),
                    (
                        engine.status().last_error.is_none() || engine.paused(),
                        NotificationSlot::Failed,
                    ),
                    (
                        !engine.update_required_notified(),
                        NotificationSlot::UpdateRequired,
                    ),
                    (
                        !engine.migration_required_notified(),
                        NotificationSlot::MigrationRequired,
                    ),
                    (!engine.paused(), NotificationSlot::Paused),
                ],
                engine.recent_conflicts().map(|batch| {
                    (
                        batch.account_id,
                        batch.group_id.clone(),
                        batch.conflicts.clone(),
                    )
                }),
            )
        };
        for (cause_is_gone, slot) in dismissals {
            if cause_is_gone {
                dismiss_notification_slot(slot, cx);
            }
        }
        match current_conflicts {
            None => {
                if let Some(tracker) = try_tracker_mut(cx) {
                    tracker.active_conflicts = None;
                }
                dismiss_notification_slot(NotificationSlot::Conflicts, cx);
            }
            Some((account_id, group_id, conflicts)) => {
                if active_conflicts(cx)
                    .is_some_and(|active| !active.matches(account_id, &group_id, &conflicts))
                {
                    show_conflicts_notification(&engine, cx);
                }
            }
        }
    })
    .detach();
    cx.subscribe(&engine, move |engine, event, cx| match event {
        SettingsSyncEvent::ConflictsResolved => {
            let already_active = engine.read(cx).recent_conflicts().is_some_and(|batch| {
                active_conflicts(cx).is_some_and(|active| {
                    active.matches(batch.account_id, &batch.group_id, &batch.conflicts)
                })
            });
            if !already_active {
                show_conflicts_notification(&engine, cx);
            }
        }
        SettingsSyncEvent::SyncFailed => {
            show_episodic_notification::<SettingsSyncFailedNotification, _>(
                NotificationSlot::Failed,
                cx,
                |cx| {
                    cx.new(|cx| {
                        with_retry_and_status(
                            MessageNotification::new_from_builder(cx, |_, cx| {
                                let error = settings_sync::engine(cx)
                                    .and_then(|engine| engine.read(cx).status().last_error.clone())
                                    .unwrap_or_default();
                                notification_label(format!("Settings sync failed: {error}"))
                            })
                            .show_suppress_button(false),
                        )
                    })
                },
            );
        }
        SettingsSyncEvent::Paused(reason) => {
            let reason = *reason;
            show_episodic_notification::<SettingsSyncPausedNotification, _>(
                NotificationSlot::Paused,
                cx,
                move |cx| {
                    cx.new(|cx| match reason {
                        PauseReason::UnverifiableApply => selector_notification(
                            "Settings sync is paused: synced changes could not be applied safely \
                             to settings.json, for example because it has duplicate keys. Fix the \
                             file to resume.",
                            cx,
                        )
                        .primary_message("Open Settings")
                        .primary_on_click(open_settings_file),
                        PauseReason::RepeatedConflicts => with_retry_and_status(
                            selector_notification(
                                "Settings sync is paused after repeated remote changes. Retry when ready.",
                                cx,
                            ),
                        ),
                        PauseReason::PendingPushLimit => selector_notification(
                            "Settings sync is paused because too many prior uploads are still \
                             unresolved. Retry when ready, or reset and reconcile to compare \
                             local and cloud settings.",
                            cx,
                        )
                        .primary_message("Retry")
                        .primary_on_click(|_, cx| retry_engine(cx))
                        .secondary_message("Reset & Reconcile")
                        .secondary_on_click(|_, cx| {
                            if let Some(engine) = settings_sync::engine(cx) {
                                let task = engine.update(cx, |engine, cx| {
                                    engine.reset_pending_pushes_and_reconcile(cx)
                                });
                                detach_and_show_failure(task, cx);
                            }
                        }),
                    })
                },
            );
        }
        SettingsSyncEvent::UpdateRequired => {
            show_text_notification::<SettingsSyncUpdateRequiredNotification>(
                NotificationSlot::UpdateRequired,
                "Settings sync stopped: a newer version of Zed saved the synced \
                 settings. Update Zed to keep syncing.",
                cx,
                |notification| {
                    notification
                        .primary_message("Check for Updates")
                        .primary_on_click(|window, cx| {
                            window.dispatch_action(auto_update::Check.boxed_clone(), cx);
                        })
                },
            );
        }
        SettingsSyncEvent::MigrationRequired => {
            show_text_notification::<SettingsSyncMigrationRequiredNotification>(
                NotificationSlot::MigrationRequired,
                "Settings sync stopped: settings.json uses deprecated settings. \
                 Update it to keep syncing; a backup is saved first.",
                cx,
                |notification| {
                    notification
                        .primary_message("Backup and Update")
                        .primary_on_click(|_, cx| migrate_settings_file(cx))
                        .secondary_message("Open Settings")
                        .secondary_on_click(open_settings_file)
                },
            );
        }
        SettingsSyncEvent::DecisionRequired => {
            settings_sync_ui::open_decision_modal(engine, cx.active_window(), cx);
        }
        SettingsSyncEvent::Erased => {
            show_text_notification::<SettingsSyncErasedNotification>(
                NotificationSlot::Erased,
                "Cloud copy erased; settings sync is now off on this device",
                cx,
                |notification| notification,
            );
        }
    })
    .detach();
}

pub(super) struct SettingsSyncPausedNotification;
pub(super) struct SettingsSyncErasedNotification;
pub(super) struct SettingsSyncConflictsNotification;
pub(super) struct SettingsSyncFailedNotification;
pub(super) struct SettingsSyncMigrationRequiredNotification;
pub(super) struct SettingsSyncUpdateRequiredNotification;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum NotificationSlot {
    Decision,
    Erased,
    Failed,
    UpdateRequired,
    MigrationRequired,
    Paused,
    OperationFailed,
    Conflicts,
}

pub(super) fn show_episodic_notification<T: 'static, V: Notification + 'static>(
    slot: NotificationSlot,
    cx: &mut App,
    build: impl Fn(&mut Context<Workspace>) -> Entity<V> + 'static + Send + Sync,
) -> NotificationId {
    let id = next_notification_id::<T>();
    replace_notification_slot(slot, id.clone(), cx);
    show_app_notification(id.clone(), cx, build);
    id
}

pub(super) fn dismiss_notification_slot(slot: NotificationSlot, cx: &mut App) {
    if let Some(id) = try_tracker_mut(cx).and_then(|tracker| tracker.active_ids.remove(&slot)) {
        dismiss_app_notification(&id, cx);
    }
}

pub(super) fn migrate_settings_file(cx: &mut App) {
    let migration = enqueue_settings_migration(<dyn Fs>::global(cx), cx);
    let task = cx.spawn(async move |cx| {
        let result = migration.await;
        if result.is_err() {
            cx.update(retry_engine);
        }
        result
    });
    detach_and_show_failure(task, cx);
}

static NEXT_NOTIFICATION_EPISODE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct SettingsSyncNotificationsTracker {
    active_ids: HashMap<NotificationSlot, NotificationId>,
    active_conflicts: Option<ActiveConflictsNotification>,
}

impl Global for SettingsSyncNotificationsTracker {}

struct ActiveConflictsNotification {
    id: NotificationId,
    account_id: u32,
    group_id: String,
    conflicts: Vec<Conflict>,
}

impl ActiveConflictsNotification {
    fn matches(&self, account_id: u32, group_id: &str, conflicts: &[Conflict]) -> bool {
        self.account_id == account_id && self.group_id == group_id && self.conflicts == conflicts
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConflictBatchKind {
    AllKeptLocal,
    AllKeptRemote,
    Mixed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConflictToastButtons {
    ReviewOnly,
    RevertSingle(&'static str),
    ReviewAndRevertAll(&'static str),
}

fn conflict_toast_buttons(
    batch_kind: ConflictBatchKind,
    single_conflict: bool,
) -> ConflictToastButtons {
    if batch_kind != ConflictBatchKind::AllKeptRemote {
        ConflictToastButtons::ReviewOnly
    } else if single_conflict {
        ConflictToastButtons::RevertSingle("Use Mine")
    } else {
        ConflictToastButtons::ReviewAndRevertAll("Use Mine for All")
    }
}

impl ConflictBatchKind {
    fn classify(conflicts: &[Conflict]) -> Self {
        if conflicts
            .iter()
            .all(|conflict| conflict.resolution == ConflictResolution::KeptLocalForExclusions)
        {
            Self::AllKeptLocal
        } else if conflicts
            .iter()
            .all(|conflict| conflict.resolution == ConflictResolution::KeptRemote)
        {
            Self::AllKeptRemote
        } else {
            Self::Mixed
        }
    }
}

fn show_text_notification<T: 'static>(
    slot: NotificationSlot,
    text: &'static str,
    cx: &mut App,
    configure: impl Fn(MessageNotification) -> MessageNotification + 'static + Send + Sync,
) {
    show_episodic_notification::<T, _>(slot, cx, move |cx| {
        cx.new(|cx| configure(selector_notification(text, cx)))
    });
}

fn with_retry_and_status(notification: MessageNotification) -> MessageNotification {
    notification
        .primary_message("Retry")
        .primary_on_click(|_, cx| retry_engine(cx))
        .secondary_message("Open Status")
        .secondary_on_click(open_status)
}

fn replace_notification_slot(slot: NotificationSlot, id: NotificationId, cx: &mut App) {
    if let Some(previous_id) = cx
        .default_global::<SettingsSyncNotificationsTracker>()
        .active_ids
        .insert(slot, id)
    {
        dismiss_app_notification(&previous_id, cx);
    }
}

fn active_conflicts(cx: &App) -> Option<&ActiveConflictsNotification> {
    cx.try_global::<SettingsSyncNotificationsTracker>()
        .and_then(|tracker| tracker.active_conflicts.as_ref())
}

fn clear_active_conflicts_notification(notification_id: &NotificationId, cx: &mut App) -> bool {
    let Some(tracker) = try_tracker_mut(cx) else {
        return false;
    };
    let cleared = tracker
        .active_conflicts
        .as_ref()
        .is_some_and(|active| active.id == *notification_id);
    if cleared {
        tracker.active_conflicts = None;
        if tracker.active_ids.get(&NotificationSlot::Conflicts) == Some(notification_id) {
            tracker.active_ids.remove(&NotificationSlot::Conflicts);
        }
    }
    cleared
}

fn try_tracker_mut(cx: &mut App) -> Option<&mut SettingsSyncNotificationsTracker> {
    cx.has_global::<SettingsSyncNotificationsTracker>()
        .then(|| cx.global_mut::<SettingsSyncNotificationsTracker>())
}

fn next_notification_id<T: 'static>() -> NotificationId {
    let episode_id = NEXT_NOTIFICATION_EPISODE_ID.fetch_add(1, Ordering::Relaxed);
    let id = NotificationId::composite::<T>(episode_id);
    #[cfg(test)]
    tests::record_issued_notification_id(id.clone());
    id
}

fn retry_engine(cx: &mut App) {
    if let Some(engine) = settings_sync::engine(cx) {
        engine.update(cx, |engine, cx| engine.retry(cx));
    }
}

fn open_status(window: &mut Window, cx: &mut Context<MessageNotification>) {
    window.dispatch_action(zed_actions::settings_sync::OpenStatus.boxed_clone(), cx);
}

fn open_settings_file(window: &mut Window, cx: &mut Context<MessageNotification>) {
    window.dispatch_action(zed_actions::OpenSettingsFile.boxed_clone(), cx);
}

fn notification_label(text: impl Into<SharedString>) -> AnyElement {
    let text = text.into();
    div()
        .debug_selector({
            let text = text.clone();
            move || String::from(text.as_ref())
        })
        .child(Label::new(text))
        .into_any_element()
}

fn selector_notification(
    text: impl Into<SharedString>,
    cx: &mut Context<MessageNotification>,
) -> MessageNotification {
    let text = text.into();
    MessageNotification::new_from_builder(cx, move |_, _| notification_label(text.clone()))
        .show_suppress_button(false)
}

fn show_conflicts_notification(engine: &Entity<SettingsSyncEngine>, cx: &mut App) {
    let notification_id = next_notification_id::<SettingsSyncConflictsNotification>();
    let (batch_kind, message, single_conflict, paths, active) = {
        let engine = engine.read(cx);
        let Some(batch) = engine.recent_conflicts() else {
            return;
        };
        let batch_kind = ConflictBatchKind::classify(&batch.conflicts);
        let message = conflicts_message(&batch.conflicts, batch_kind);
        let single_conflict = batch.conflicts.len() == 1;
        let paths = batch
            .conflicts
            .iter()
            .map(|conflict| conflict.path.clone())
            .collect::<Vec<_>>();
        let active = ActiveConflictsNotification {
            id: notification_id.clone(),
            account_id: batch.account_id,
            group_id: batch.group_id.clone(),
            conflicts: batch.conflicts.clone(),
        };
        (batch_kind, message, single_conflict, paths, active)
    };
    let engine = engine.downgrade();
    cx.default_global::<SettingsSyncNotificationsTracker>()
        .active_conflicts = Some(active);
    replace_notification_slot(NotificationSlot::Conflicts, notification_id.clone(), cx);
    show_app_notification(notification_id.clone(), cx, move |cx| {
        let paths = paths.clone();
        let engine = engine.clone();
        let message = message.clone();
        let notification_id = notification_id.clone();
        let workspace = cx.entity().downgrade();
        let notification = cx.new(|cx| {
            cx.on_release({
                let notification_id = notification_id.clone();
                move |_, cx| {
                    if workspace.upgrade().is_some()
                        && clear_active_conflicts_notification(&notification_id, cx)
                    {
                        dismiss_app_notification(&notification_id, cx);
                    }
                }
            })
            .detach();
            let notification = selector_notification(message, cx);
            let revert_conflicts = move |_: &mut Window, cx: &mut Context<MessageNotification>| {
                if let Some(engine) = engine.upgrade() {
                    let task = engine.update(cx, |engine, cx| engine.revert_conflicts(&paths, cx));
                    detach_and_show_failure(task, cx);
                }
            };
            match conflict_toast_buttons(batch_kind, single_conflict) {
                ConflictToastButtons::ReviewOnly => notification
                    .primary_message("Review")
                    .primary_on_click(open_status),
                ConflictToastButtons::RevertSingle(action_label) => notification
                    .primary_message(action_label)
                    .primary_on_click(revert_conflicts),
                ConflictToastButtons::ReviewAndRevertAll(secondary_label) => notification
                    .primary_message("Review")
                    .primary_on_click(open_status)
                    .secondary_message(secondary_label)
                    .secondary_on_click(revert_conflicts),
            }
        });
        cx.subscribe(&notification, move |_, _, _: &DismissEvent, cx| {
            clear_active_conflicts_notification(&notification_id, cx);
        })
        .detach();
        notification
    });
}

fn conflicts_message(conflicts: &[Conflict], batch_kind: ConflictBatchKind) -> String {
    let [conflict] = conflicts else {
        let count = conflicts.len();
        return match batch_kind {
            ConflictBatchKind::AllKeptLocal => format!(
                "Settings sync kept local values to protect excluded settings for {count} conflicts"
            ),
            ConflictBatchKind::AllKeptRemote => {
                format!("Settings sync kept the cloud values for {count} conflicting settings")
            }
            ConflictBatchKind::Mixed => {
                format!(
                    "Settings sync kept local values to protect excluded settings for some of {count} conflicts"
                )
            }
        };
    };
    let path = &conflict.path;
    let summary = format_conflict(conflict);
    format!("Settings sync conflict at {path}: {summary}")
}

fn detach_and_show_failure(task: Task<Result<()>>, cx: &mut App) {
    cx.spawn(async move |cx| {
        if let Err(error) = task.await {
            cx.update(|cx| show_operation_failure(&error, cx));
        }
    })
    .detach();
}

#[cfg(test)]
pub(super) mod tests {
    use std::any::TypeId;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use cloud_api_client::SyncedSettings;
    use feature_flags::FeatureFlagAppExt as _;
    use fs::FakeFs;
    use gpui::{Focusable as _, TestAppContext, VisualTestContext};
    use http_client::StatusCode;
    use parking_lot::{Mutex, MutexGuard};
    use project::Project;
    use semver::Version;
    use serde_json::json;
    use settings_sync::{
        FakeSettingsSyncServer, PauseReason, SettingsSyncEngine, SyncActivity, set_sync_enabled,
    };
    use workspace::{
        AppState, ClearAllNotifications, MultiWorkspace, SuppressNotification, Workspace,
    };

    use super::*;
    use crate::zed::settings_sync_ui::SettingsSyncOperationFailedNotification;

    static PROCESS_WIDE_APP_NOTIFICATIONS: Mutex<()> = Mutex::new(());
    static ISSUED_NOTIFICATION_IDS: Mutex<Vec<NotificationId>> = Mutex::new(Vec::new());

    thread_local! {
        static ONE_TEST_AT_A_TIME: MutexGuard<'static, ()> = PROCESS_WIDE_APP_NOTIFICATIONS.lock();
    }

    #[gpui::test]
    async fn test_paused_and_erased_notifications_lifecycle_and_episodic_resurfacing(
        cx: &mut TestAppContext,
    ) {
        let (server, fs, engine, workspace, cx) = init_synced_workspace(cx).await;

        bump_remote_doc(&server, json!({ "tab_size": 8 }), 0);
        fs.atomic_write(
            paths::settings_file().clone(),
            String::from(
                r#"{ "settings_sync": { "enabled": true }, "tab_size": 2, "tab_size": 5 }"#,
            ),
        )
        .await
        .unwrap();
        settle(cx);
        assert_eq!(
            (
                has_notification::<SettingsSyncPausedNotification>(&workspace, cx),
                has_notification::<SettingsSyncErasedNotification>(&workspace, cx),
            ),
            (true, false)
        );
        write_tab_size(&fs, 2, cx).await;
        assert!(!has_notification::<SettingsSyncPausedNotification>(
            &workspace, cx
        ));

        server.other_devices_win_the_next_pushes(3);
        write_tab_size(&fs, 3, cx).await;
        settle(cx);
        assert_eq!(
            engine.read_with(cx, |engine, _| engine.pause_reason()),
            Some(PauseReason::RepeatedConflicts)
        );
        suppress_and_assert_dismissed::<SettingsSyncPausedNotification>(&workspace, cx);
        retry_and_settle(&engine, cx);
        assert_eq!(
            engine.read_with(cx, |engine, cx| engine.activity(cx)),
            SyncActivity::On
        );
        server.other_devices_win_the_next_pushes(3);
        write_tab_size(&fs, 5, cx).await;
        settle(cx);
        assert!(has_notification::<SettingsSyncPausedNotification>(
            &workspace, cx
        ));
        retry_and_settle(&engine, cx);
        assert!(!has_notification::<SettingsSyncPausedNotification>(
            &workspace, cx
        ));

        let account_id = engine.read_with(cx, |engine, _| engine.account_id().unwrap());
        engine
            .update(cx, |engine, cx| {
                engine.erase_cloud_data(
                    cloud_api_client::SyncedSettingsErasureScope::Account,
                    account_id,
                    None,
                    None,
                    cx,
                )
            })
            .await
            .unwrap();
        settle(cx);
        assert!(has_notification::<SettingsSyncErasedNotification>(
            &workspace, cx
        ));

        turn_sync_on(cx).await;
        assert!(!has_notification::<SettingsSyncErasedNotification>(
            &workspace, cx
        ));

        cx.update(|_, cx| show_operation_failure(&anyhow::anyhow!("first failure"), cx));
        settle(cx);
        suppress_and_assert_dismissed::<SettingsSyncOperationFailedNotification>(&workspace, cx);
        cx.update(|_, cx| show_operation_failure(&anyhow::anyhow!("second failure"), cx));
        settle(cx);
        assert!(has_notification::<SettingsSyncOperationFailedNotification>(
            &workspace, cx
        ));
    }

    #[gpui::test]
    async fn test_failure_update_and_migration_notifications_lifecycle_and_resurfacing(
        cx: &mut TestAppContext,
    ) {
        let (server, fs, engine, workspace, cx) = init_synced_workspace(cx).await;

        server.set_fetch_failure(Some(StatusCode::BAD_GATEWAY));
        write_tab_size(&fs, 2, cx).await;
        suppress_and_assert_dismissed::<SettingsSyncFailedNotification>(&workspace, cx);
        server.set_fetch_failure(None);
        retry_and_settle(&engine, cx);
        server.set_fetch_failure(Some(StatusCode::INTERNAL_SERVER_ERROR));
        write_tab_size(&fs, 3, cx).await;
        assert!(has_notification::<SettingsSyncFailedNotification>(
            &workspace, cx
        ));
        server.set_fetch_failure(None);
        retry_and_settle(&engine, cx);
        assert!(!has_notification::<SettingsSyncFailedNotification>(
            &workspace, cx
        ));

        shift_remote_epoch(&server, 1);
        retry_and_settle(&engine, cx);
        suppress_and_assert_dismissed::<SettingsSyncUpdateRequiredNotification>(&workspace, cx);
        shift_remote_epoch(&server, -1);
        write_tab_size(&fs, 4, cx).await;
        shift_remote_epoch(&server, 1);
        retry_and_settle(&engine, cx);
        assert!(has_notification::<SettingsSyncUpdateRequiredNotification>(
            &workspace, cx
        ));
        shift_remote_epoch(&server, -1);
        write_tab_size(&fs, 5, cx).await;
        assert!(!has_notification::<SettingsSyncUpdateRequiredNotification>(
            &workspace, cx
        ));

        let legacy_settings = legacy_excluded_settings();
        write_settings(&fs, legacy_settings.clone()).await;
        settle(cx);
        suppress_and_assert_dismissed::<SettingsSyncMigrationRequiredNotification>(&workspace, cx);
        write_tab_size(&fs, 6, cx).await;
        write_settings(&fs, legacy_settings.clone()).await;
        settle(cx);
        assert!(has_notification::<SettingsSyncMigrationRequiredNotification>(&workspace, cx));

        cx.update(|_, cx| {
            dismiss_notification_slot(NotificationSlot::MigrationRequired, cx);
            migrate_settings_file(cx);
        });
        settle(cx);
        let legacy_text = fs.load(paths::settings_file()).await.unwrap();
        let refusal = settings_sync::ensure_migration_keeps_exclusions(
            &legacy_text,
            &migrator::migrate_settings(&legacy_text).unwrap().unwrap(),
        )
        .unwrap_err();
        assert_eq!(
            (
                has_notification::<SettingsSyncMigrationRequiredNotification>(&workspace, cx),
                copyable_messages(&workspace, cx),
                read_settings(&fs).await == legacy_settings,
            ),
            (
                true,
                vec![SharedString::from(format!("Settings sync: {refusal}"))],
                true
            )
        );

        write_tab_size(&fs, 7, cx).await;
        assert!(!has_notification::<SettingsSyncMigrationRequiredNotification>(&workspace, cx));
    }

    #[gpui::test]
    async fn test_partial_conflict_revert_refreshes_unless_explicitly_dismissed(
        cx: &mut TestAppContext,
    ) {
        let (server, fs, engine, workspace, cx) = init_synced_workspace(cx).await;

        trigger_two_conflicts(&server, &fs, 0, cx).await;
        assert_eq!(conflict_count(&engine, cx), 2);
        assert_conflict_toast_refreshes_and_dismisses(&engine, &workspace, cx).await;

        trigger_two_conflicts(&server, &fs, 2, cx).await;
        let notification = workspace.read_with(cx, |workspace, _| {
            workspace
                .notification_views()
                .into_iter()
                .find_map(|view| view.downcast::<MessageNotification>().ok())
                .unwrap()
        });
        notification.update(cx, |notification, cx| notification.dismiss(cx));
        settle(cx);
        assert!(!has_conflicts_toast(&workspace, cx));

        revert_first_conflict(&engine, cx).await;
        assert!(!has_conflicts_toast(&workspace, cx));
    }

    #[gpui::test]
    async fn test_conflict_toast_dismissal_prevents_resurrection_across_workspaces(
        cx: &mut TestAppContext,
    ) {
        let server = FakeSettingsSyncServer::new();
        let (fs, engine) = init_test(server.clone(), cx).await;
        let mut first_cx = cx.clone();
        let (first_workspace, first_visual_cx) = add_workspace(&fs, &mut first_cx).await;
        let mut second_cx = cx.clone();
        let (second_workspace, second_visual_cx) = add_workspace(&fs, &mut second_cx).await;
        enable_and_consent(&engine, first_visual_cx).await;

        for (index, action) in [
            menu::Cancel.boxed_clone(),
            SuppressNotification.boxed_clone(),
            ClearAllNotifications.boxed_clone(),
        ]
        .into_iter()
        .enumerate()
        {
            trigger_two_conflicts(&server, &fs, index as i64 * 2, first_visual_cx).await;
            assert_eq!(
                (
                    conflict_count(&engine, first_visual_cx),
                    has_conflicts_toast(&first_workspace, first_visual_cx),
                    has_conflicts_toast(&second_workspace, second_visual_cx),
                ),
                (2, true, true)
            );

            dispatch_workspace_action(&first_workspace, action, first_visual_cx);
            assert_eq!(
                (
                    has_conflicts_toast(&first_workspace, first_visual_cx),
                    has_conflicts_toast(&second_workspace, second_visual_cx),
                ),
                (false, false)
            );

            {
                let mut third_cx = cx.clone();
                let (third_workspace, third_visual_cx) = add_workspace(&fs, &mut third_cx).await;
                settle(third_visual_cx);
                assert!(!has_conflicts_toast(&third_workspace, third_visual_cx));
                close_workspace(third_workspace, third_visual_cx);
            }
            settle(first_visual_cx);

            revert_first_conflict(&engine, first_visual_cx).await;
            assert_eq!(
                (
                    conflict_count(&engine, first_visual_cx),
                    has_conflicts_toast(&first_workspace, first_visual_cx),
                    has_conflicts_toast(&second_workspace, second_visual_cx),
                ),
                (1, false, false)
            );

            revert_first_conflict(&engine, first_visual_cx).await;
            assert!(!has_conflicts_toast(&first_workspace, first_visual_cx));
        }
    }

    #[gpui::test]
    async fn test_closing_last_workspace_conflict_toast_reopen_and_cancel_remote_shrink(
        cx: &mut TestAppContext,
    ) {
        let server = FakeSettingsSyncServer::new();
        let (fs, engine) = init_test(server.clone(), cx).await;
        {
            let mut first_cx = cx.clone();
            let (first_workspace, first_visual_cx) = add_workspace(&fs, &mut first_cx).await;
            enable_and_consent(&engine, first_visual_cx).await;

            trigger_two_conflicts(&server, &fs, 0, first_visual_cx).await;
            assert!(has_conflicts_toast(&first_workspace, first_visual_cx));
            close_workspace(first_workspace, first_visual_cx);
        }
        settle(cx);
        assert!(cx.windows().is_empty());
        assert!(cx.update(|cx| {
            cx.global::<SettingsSyncNotificationsTracker>()
                .active_conflicts
                .is_some()
        }));

        {
            let mut reopened_app_cx = cx.clone();
            let (reopened_workspace, reopened_cx) = add_workspace(&fs, &mut reopened_app_cx).await;
            settle(reopened_cx);
            assert!(has_conflicts_toast(&reopened_workspace, reopened_cx));
            assert_conflict_toast_refreshes_and_dismisses(
                &engine,
                &reopened_workspace,
                reopened_cx,
            )
            .await;

            trigger_two_conflicts(&server, &fs, 2, reopened_cx).await;
            dispatch_workspace_action(&reopened_workspace, menu::Cancel.boxed_clone(), reopened_cx);
            assert!(!has_conflicts_toast(&reopened_workspace, reopened_cx));
            close_workspace(reopened_workspace, reopened_cx);
        }
        settle(cx);
        assert!(cx.windows().is_empty());

        bump_remote_doc(
            &server,
            json!({ "buffer_font_size": 22, "tab_size": 10 }),
            0,
        );
        engine.update(cx, |engine, cx| engine.retry(cx));
        settle(cx);
        assert_eq!(
            engine.read_with(cx, |engine, _| {
                engine.recent_conflicts().unwrap().conflicts.len()
            }),
            1
        );

        let (final_workspace, final_cx) = add_workspace(&fs, cx).await;
        settle(final_cx);
        assert!(!has_conflicts_toast(&final_workspace, final_cx));
    }

    #[gpui::test]
    async fn test_kept_local_for_exclusions_conflict_toast_opens_status_without_deleting_exclusions(
        cx: &mut TestAppContext,
    ) {
        assert_eq!(
            (
                conflict_toast_buttons(ConflictBatchKind::AllKeptLocal, true),
                conflict_toast_buttons(ConflictBatchKind::AllKeptLocal, false),
                conflict_toast_buttons(ConflictBatchKind::Mixed, false),
                conflict_toast_buttons(ConflictBatchKind::AllKeptRemote, true),
                conflict_toast_buttons(ConflictBatchKind::AllKeptRemote, false),
            ),
            (
                ConflictToastButtons::ReviewOnly,
                ConflictToastButtons::ReviewOnly,
                ConflictToastButtons::ReviewOnly,
                ConflictToastButtons::RevertSingle("Use Mine"),
                ConflictToastButtons::ReviewAndRevertAll("Use Mine for All"),
            )
        );

        let (server, fs, engine, workspace, cx) = init_synced_workspace(cx).await;
        cx.simulate_resize(gpui::size(px(1100.), px(720.)));

        write_settings(
            &fs,
            json!({
                "settings_sync": {
                    "enabled": true,
                },
                "tab_size": 4,
                "context_servers": {
                    "private": {
                        "command": "srv",
                        "env": { "API_KEY": "local-secret" },
                    },
                },
            }),
        )
        .await;
        settle(cx);

        let synced = server.doc().unwrap();
        server.set_doc(SyncedSettings {
            version: synced.version + 1,
            doc: json!({ "tab_size": 4 }),
            updated_by_system_id: String::from("other-host"),
            ..synced
        });
        retry_and_settle(&engine, cx);

        let expected_single_message = "Settings sync conflict at /context_servers/private: kept local to protect excluded settings; cloud removed it";
        let conflict = engine.read_with(cx, |engine, _| {
            engine.recent_conflicts().unwrap().conflicts.clone()
        });
        assert_eq!(conflict.len(), 1);
        assert_eq!(
            (
                conflict[0].resolution,
                conflict[0].remote.is_none(),
                has_conflicts_toast(&workspace, cx),
                has_debug_bounds(expected_single_message, cx),
            ),
            (ConflictResolution::KeptLocalForExclusions, true, true, true)
        );
        let content_bounds = cx.debug_bounds(expected_single_message).unwrap();
        cx.simulate_click(
            gpui::point(
                content_bounds.left() + px(16.),
                content_bounds.bottom() + px(18.),
            ),
            gpui::Modifiers::none(),
        );
        settle(cx);

        let settings_after_click = read_settings(&fs).await;
        assert_eq!(
            (
                has_debug_bounds("settings-sync-status-modal", cx),
                conflict_count(&engine, cx),
                settings_after_click["context_servers"]["private"]["env"]["API_KEY"].as_str(),
            ),
            (true, 1, Some("local-secret"))
        );
    }

    pub(in crate::zed) fn record_issued_notification_id(id: NotificationId) {
        ISSUED_NOTIFICATION_IDS.lock().push(id);
    }

    pub(in crate::zed) async fn init_test(
        server: Arc<FakeSettingsSyncServer>,
        cx: &mut TestAppContext,
    ) -> (Arc<FakeFs>, Entity<SettingsSyncEngine>) {
        ONE_TEST_AT_A_TIME.with(|_| ());
        let fs = cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            let app_state = AppState::test(cx);
            AppState::set_global(app_state.clone(), cx);
            release_channel::init(Version::new(0, 0, 0), cx);
            editor::init(cx);
            for id in std::mem::take(&mut *ISSUED_NOTIFICATION_IDS.lock()) {
                dismiss_app_notification(&id, cx);
            }
            app_state.fs.as_fake()
        });
        fs.insert_tree(paths::config_dir(), json!({ "settings.json": "{}" }))
            .await;
        let engine = cx.update(|cx| {
            cx.set_staff(true);
            let engine = settings_sync::init_test(
                server,
                fs.clone(),
                PathBuf::from("/settings_sync/state.json"),
                cx,
            );
            init(cx);
            engine
        });
        (fs, engine)
    }

    pub(in crate::zed) async fn add_workspace<'a>(
        fs: &Arc<FakeFs>,
        cx: &'a mut TestAppContext,
    ) -> (Entity<Workspace>, &'a mut VisualTestContext) {
        let project = Project::test(fs.clone(), [], cx).await;
        let (multi_workspace, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace =
            multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
        (workspace, cx)
    }

    pub(in crate::zed) fn settle(cx: &mut TestAppContext) {
        for _ in 0..3 {
            cx.run_until_parked();
            cx.executor().advance_clock(Duration::from_secs(2));
        }
        cx.run_until_parked();
    }

    pub(in crate::zed) fn has_notification<T: 'static>(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> bool {
        let target_type = TypeId::of::<T>();
        workspace.read_with(cx, |workspace, _| {
            workspace.notification_ids().into_iter().any(|id| match id {
                NotificationId::Unique(type_id) | NotificationId::Composite(type_id, _) => {
                    type_id == target_type
                }
                NotificationId::Named(_) => false,
            })
        })
    }

    pub(in crate::zed) async fn turn_sync_on(cx: &mut VisualTestContext) {
        cx.update(|_, cx| set_sync_enabled(true, <dyn Fs>::global(cx), cx))
            .await
            .unwrap();
        settle(cx);
    }

    pub(in crate::zed) async fn write_settings(fs: &Arc<FakeFs>, settings: serde_json::Value) {
        fs.atomic_write(
            paths::settings_file().clone(),
            serde_json::to_string_pretty(&settings).unwrap(),
        )
        .await
        .unwrap();
    }

    pub(in crate::zed) async fn read_settings(fs: &Arc<FakeFs>) -> serde_json::Value {
        let text = fs.load(paths::settings_file()).await.unwrap();
        settings::parse_json_with_comments(&text).unwrap()
    }

    fn has_conflicts_toast(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> bool {
        has_notification::<SettingsSyncConflictsNotification>(workspace, cx)
    }

    fn copyable_messages(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> Vec<SharedString> {
        workspace.read_with(cx, |workspace, cx| {
            workspace
                .notification_views()
                .into_iter()
                .filter_map(|view| view.downcast::<MessageNotification>().ok())
                .filter_map(|notification| notification.read(cx).copied_text().cloned())
                .collect()
        })
    }

    async fn init_synced_workspace(
        cx: &mut TestAppContext,
    ) -> (
        Arc<FakeSettingsSyncServer>,
        Arc<FakeFs>,
        Entity<SettingsSyncEngine>,
        Entity<Workspace>,
        &mut VisualTestContext,
    ) {
        let server = FakeSettingsSyncServer::new();
        let (fs, engine) = init_test(server.clone(), cx).await;
        let (workspace, cx) = add_workspace(&fs, cx).await;
        enable_and_consent(&engine, cx).await;
        (server, fs, engine, workspace, cx)
    }

    async fn enable_and_consent(engine: &Entity<SettingsSyncEngine>, cx: &mut VisualTestContext) {
        turn_sync_on(cx).await;
        let account_id = engine.read_with(cx, |engine, _| engine.account_id().unwrap());
        engine
            .update(cx, |engine, cx| engine.accept_consent(account_id, cx))
            .await
            .unwrap();
        settle(cx);
    }

    async fn write_tab_size(fs: &Arc<FakeFs>, tab_size: i64, cx: &mut VisualTestContext) {
        write_settings(
            fs,
            json!({ "settings_sync": { "enabled": true }, "tab_size": tab_size }),
        )
        .await;
        settle(cx);
    }

    async fn trigger_two_conflicts(
        server: &FakeSettingsSyncServer,
        fs: &Arc<FakeFs>,
        offset: i64,
        cx: &mut VisualTestContext,
    ) {
        bump_remote_doc(
            server,
            json!({ "buffer_font_size": 18 + offset, "tab_size": 8 + offset }),
            0,
        );
        write_settings(
            fs,
            json!({
                "settings_sync": { "enabled": true },
                "buffer_font_size": 12 + offset,
                "tab_size": 2 + offset,
            }),
        )
        .await;
        settle(cx);
    }

    async fn assert_conflict_toast_refreshes_and_dismisses(
        engine: &Entity<SettingsSyncEngine>,
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) {
        assert!(has_debug_bounds(
            "Settings sync kept the cloud values for 2 conflicting settings",
            cx
        ));
        revert_first_conflict(engine, cx).await;
        assert_eq!(
            (
                has_debug_bounds(
                    "Settings sync kept the cloud values for 2 conflicting settings",
                    cx
                ),
                has_debug_bounds(
                    "Settings sync conflict at /tab_size: kept 8; yours was 2",
                    cx
                ),
            ),
            (false, true)
        );
        revert_first_conflict(engine, cx).await;
        assert!(!has_conflicts_toast(workspace, cx));
    }

    fn retry_and_settle(engine: &Entity<SettingsSyncEngine>, cx: &mut VisualTestContext) {
        engine.update(cx, |engine, cx| engine.retry(cx));
        settle(cx);
    }

    fn shift_remote_epoch(server: &FakeSettingsSyncServer, epoch_delta: i64) {
        bump_remote_doc(server, server.doc().unwrap().doc, epoch_delta);
    }

    fn has_debug_bounds(selector: &'static str, cx: &mut VisualTestContext) -> bool {
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.debug_bounds(selector).is_some()
    }

    fn close_workspace(workspace: Entity<Workspace>, visual_cx: &mut VisualTestContext) {
        drop(workspace);
        visual_cx.update(|window, _| window.remove_window());
    }

    fn suppress_and_assert_dismissed<T: 'static>(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) {
        assert!(has_notification::<T>(workspace, cx));
        dispatch_workspace_action(workspace, SuppressNotification.boxed_clone(), cx);
        assert!(!has_notification::<T>(workspace, cx));
    }

    fn bump_remote_doc(server: &FakeSettingsSyncServer, doc: serde_json::Value, epoch_delta: i64) {
        let synced = server.doc().unwrap();
        server.set_doc(SyncedSettings {
            version: synced.version + 1,
            schema_epoch: synced.schema_epoch.saturating_add_signed(epoch_delta),
            doc,
            ..synced
        });
    }

    fn conflict_count(engine: &Entity<SettingsSyncEngine>, cx: &mut VisualTestContext) -> usize {
        engine.read_with(cx, |engine, _| {
            engine.recent_conflicts().unwrap().conflicts.len()
        })
    }

    async fn revert_first_conflict(
        engine: &Entity<SettingsSyncEngine>,
        cx: &mut VisualTestContext,
    ) {
        let task = engine.update(cx, |engine, cx| {
            let path = engine.recent_conflicts().unwrap().conflicts[0].path.clone();
            engine.revert_conflicts(&[path], cx)
        });
        task.await.unwrap();
        settle(cx);
    }

    fn legacy_excluded_settings() -> serde_json::Value {
        json!({
            "settings_sync": {
                "enabled": true,
                "exclude": ["/context_servers/private/command/args"]
            },
            "context_servers": {
                "private": { "command": { "path": "server", "args": ["--token=SECRET"] } }
            }
        })
    }

    fn dispatch_workspace_action(
        workspace: &Entity<Workspace>,
        action: Box<dyn gpui::Action>,
        cx: &mut VisualTestContext,
    ) {
        cx.update(|window, cx| {
            let focus = workspace.focus_handle(cx);
            window.focus(&focus, cx);
            window.dispatch_action(action, cx);
        });
        settle(cx);
    }
}
