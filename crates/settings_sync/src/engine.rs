use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::ops::Bound;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context as _, Result};
use cloud_api_client::{
    CheckedVersionStatus, ClientApiError, GetSyncedSettingsResponse, JoinSyncedSettingsGroupBody,
    SYNCED_SETTINGS_KIND_SETTINGS, SyncedSettings, SyncedSettingsErasureScope,
    SyncedSettingsGroupTarget, SyncedSettingsHost, SyncedSettingsRevision,
    SyncedSettingsRevisionSummary, UpdateSyncedSettingsBody, UpdateSyncedSettingsHostBody,
    UpdateSyncedSettingsResponse, UpdateSyncedSettingsResult,
};
use feature_flags::{FeatureFlagAppExt as _, FeatureFlagStore, SettingsSyncFeatureFlag};
use fs::{FileLock, FileLockKind, Fs, RenameOptions};
use futures::channel::{mpsc, oneshot};
#[cfg(test)]
use futures::future::LocalBoxFuture;
use futures::lock::{Mutex, OwnedMutexGuard};
use futures::{FutureExt as _, StreamExt};
use gpui::{App, AppContext as _, AsyncApp, Context, EventEmitter, Subscription, Task, WeakEntity};
use http_client::StatusCode;
use rand::Rng as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use settings::{SettingsStore, watch_config_file};
use settings_json::parse_json_with_comments;
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use crate::merge::{
    ExclusionSet, MAX_EXCLUSION_BYTES, MAX_EXCLUSIONS, PathMap, SETTINGS_SYNC_ENABLED_KEY,
    SETTINGS_SYNC_KEY, SyncOp, ThreeWayMerge, deduplicate_ancestor_paths, diff_paths,
    has_ambiguous_missing_base_leaf, has_missing_base_leaf, invalid_exclusion_list,
    merge_three_way, merged_exclusion_list, merged_exclusion_list_from_docs,
    strip_redacted_from_base, union_exclusion_list, value_under,
};
use crate::server::{SettingsSyncServer, SyncNotImplementedError};
use crate::strategy::{SettingsJsonStrategy, SyncStrategy};
use crate::sync_path::SyncPath;
use crate::{set_sync_enabled_if, sync_enabled};

pub(crate) const MAX_PUSH_ATTEMPTS: usize = 3;
pub(crate) const MAX_PENDING_PUSHES: usize = 16;
pub(crate) const SYNC_DEBOUNCE: Duration = Duration::from_secs(1);
pub(crate) const SYNC_RETRY_INITIAL_DELAY: Duration = Duration::from_secs(10);
pub(crate) const WS_DISCONNECTED_POLL_INTERVAL: Duration = Duration::from_secs(60);
pub(crate) const WS_CONNECTED_RECONCILE_INTERVAL: Duration = Duration::from_secs(5 * 60);
const HISTORY_LIMIT: u32 = 20;
const SYNC_RETRY_MAX_DELAY: Duration = Duration::from_secs(600);
const PUSH_RETRY_BACKOFF: Duration = Duration::from_millis(500);
const PUSH_RETRY_MAX_JITTER_MILLIS: u64 = 250;

const SYNC_STATE_FORMAT_VERSION: u64 = 1;
const STATE_WRITE_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
const PRE_APPLY_BACKUP_SLOTS: usize = 3;
const OTHER_ACCOUNT_ERROR: &str =
    "no longer signed into the account these devices belong to, not changing settings sync";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SyncState {
    pub format_version: u64,
    pub user_id: Option<u32>,
    #[serde(default)]
    pub consented: bool,
    pub group_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
    pub base: Option<SyncBase>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_pushes: Vec<PendingPush>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_apply: Option<PendingApply>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub force_first_sync: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_server_bump: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingPush {
    pub operation_id: String,
    pub group_id: String,
    pub expected_version: u64,
    pub base: SyncBase,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingApply {
    pub group_id: String,
    pub expected_settings_hash: String,
    pub target_settings_hash: String,
    pub next_base: SyncBase,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncBase {
    pub server_version: u64,
    pub schema_epoch: u64,
    pub doc: Value,
}

pub struct SyncedDocument {
    pub kind: &'static str,
    pub file_path: PathBuf,
    pub build_strategy: fn() -> Arc<dyn SyncStrategy>,
}

impl SyncedDocument {
    pub fn user_settings() -> Self {
        Self {
            kind: SYNCED_SETTINGS_KIND_SETTINGS,
            file_path: paths::settings_file().clone(),
            build_strategy: SettingsJsonStrategy::user_settings,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstSyncChoice {
    Merge,
    ReplaceLocal,
    ReplaceRemote,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PreviewChange {
    Set { path: SyncPath, value: Value },
    Delete { path: SyncPath },
    DeleteExcluded { path: SyncPath },
}

impl PreviewChange {
    pub fn path(&self) -> &SyncPath {
        match self {
            Self::Set { path, .. } | Self::Delete { path } | Self::DeleteExcluded { path } => path,
        }
    }
}

impl From<SyncOp> for PreviewChange {
    fn from(op: SyncOp) -> Self {
        match op {
            SyncOp::Set { path, value } => Self::Set { path, value },
            SyncOp::Delete { path } => Self::Delete { path },
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FirstSyncPreview {
    pub account_id: u32,
    pub group_id: String,
    pub remote_version: Option<u64>,
    pub local: PathMap,
    pub remote: PathMap,
    pub remote_excluded_removals: Vec<SyncPath>,
}

impl FirstSyncPreview {
    pub fn choices(&self) -> Vec<FirstSyncChoice> {
        if self.remote_version.is_none() {
            return Vec::from([FirstSyncChoice::ReplaceRemote]);
        }
        Vec::from([
            FirstSyncChoice::Merge,
            FirstSyncChoice::ReplaceLocal,
            FirstSyncChoice::ReplaceRemote,
        ])
    }

    pub fn changes(&self, choice: FirstSyncChoice) -> (Vec<PreviewChange>, Vec<PreviewChange>) {
        let merged = self.apply_choice(choice, None).merged;
        let local_changes = diff_paths(&self.local, &merged)
            .into_iter()
            .map(PreviewChange::from)
            .collect::<Vec<_>>();
        let (mut remote_deletes, remote_sets): (Vec<_>, Vec<_>) = diff_paths(&self.remote, &merged)
            .into_iter()
            .map(PreviewChange::from)
            .partition(|change| matches!(change, PreviewChange::Delete { .. }));
        remote_deletes.extend(
            self.remote_excluded_removals
                .iter()
                .cloned()
                .map(|path| PreviewChange::DeleteExcluded { path }),
        );
        remote_deletes.sort_by(|left, right| left.path().cmp(right.path()));
        remote_deletes.extend(remote_sets);
        (local_changes, remote_deletes)
    }

    fn apply_choice(
        &self,
        choice: FirstSyncChoice,
        strategy: Option<&dyn SyncStrategy>,
    ) -> ThreeWayMerge {
        let replaced_with = match choice {
            FirstSyncChoice::ReplaceRemote => &self.local,
            FirstSyncChoice::ReplaceLocal => &self.remote,
            FirstSyncChoice::Merge => {
                return match strategy {
                    Some(strategy) => {
                        strategy.merge(&PathMap::new(), &self.local, &self.local, &self.remote)
                    }
                    None => merge_three_way(&PathMap::new(), &self.local, &self.remote),
                };
            }
        };
        let mut merged = replaced_with.clone();
        union_exclusion_list(&mut merged, &self.local, &self.remote);
        ThreeWayMerge {
            merged,
            conflicts: Vec::new(),
        }
    }
}

pub struct SyncedSettingsHistory {
    pub account_id: u32,
    pub group_id: Option<String>,
    pub revisions: Vec<SyncedSettingsRevisionSummary>,
}

pub struct SyncedSettingsHosts {
    pub account_id: u32,
    pub hosts: Vec<SyncedSettingsHost>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PendingDecision {
    Consent {
        account_id: u32,
    },
    JoinGroup {
        account_id: u32,
        hosts: Vec<SyncedSettingsHost>,
    },
    FirstSync(FirstSyncPreview),
}

impl PendingDecision {
    fn same_context(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Consent { account_id: a }, Self::Consent { account_id: b })
            | (Self::JoinGroup { account_id: a, .. }, Self::JoinGroup { account_id: b, .. }) => {
                a == b
            }
            (Self::FirstSync(a), Self::FirstSync(b)) => {
                a.account_id == b.account_id && a.group_id == b.group_id
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictResolution {
    KeptRemote,
    KeptLocalForExclusions,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Conflict {
    pub path: SyncPath,
    pub local: Option<Value>,
    pub(crate) local_unredacted: Option<Value>,
    pub remote: Option<Value>,
    pub changed_by: Option<String>,
    pub resolution: ConflictResolution,
}

impl Conflict {
    pub fn kept_value(&self) -> Option<&Value> {
        match self.resolution {
            ConflictResolution::KeptRemote => self.remote.as_ref(),
            ConflictResolution::KeptLocalForExclusions => self.local.as_ref(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConflictBatch {
    pub account_id: u32,
    pub group_id: String,
    pub conflicts: Vec<Conflict>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseReason {
    UnverifiableApply,
    RepeatedConflicts,
    PendingPushLimit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncActivity {
    Off,
    FeatureUnavailable,
    SignedOut,
    Paused(PauseReason),
    WaitingForDecision,
    Failing,
    On,
}

#[derive(Debug, Clone)]
pub enum SettingsSyncEvent {
    ConflictsResolved,
    Paused(PauseReason),
    UpdateRequired,
    MigrationRequired,
    DecisionRequired,
    SyncFailed,
    Erased,
}

#[derive(Default)]
pub struct SettingsSyncStatus {
    pub last_error: Option<String>,
    last_synced: BTreeMap<u32, SystemTime>,
}

pub struct SettingsSyncEngine {
    storage: StateStore,
    server: Arc<dyn SettingsSyncServer>,
    document: SyncedDocument,
    strategy: Option<Arc<dyn SyncStrategy>>,
    state: Option<SyncState>,
    last_seen_text: Option<String>,
    pause_reason: Option<PauseReason>,
    pending_decision: Option<PendingDecision>,
    approved_first_sync: Option<ApprovedFirstSync>,
    recent_conflicts: Option<ConflictBatch>,
    unannounced_conflict_paths: BTreeSet<SyncPath>,
    status: SettingsSyncStatus,
    update_required_notified: bool,
    migration_required_notified: bool,
    cloud_unavailable: bool,
    flag_gate_notified: bool,
    signed_in_account: Option<u32>,
    syncing_account: Option<u32>,
    last_sync_enabled: bool,
    websocket_connected: bool,
    failure_notified: bool,
    hosts_revision: u64,
    state_generation: u64,
    account_lifecycle_generation: u64,
    erase_in_flight: bool,
    state_load_task: Task<()>,
    membership_changes_in_flight: usize,
    owned_tasks: BTreeMap<usize, Task<()>>,
    next_owned_task_id: usize,
    sync_tx: mpsc::UnboundedSender<SyncTrigger>,
    #[cfg(test)]
    test_hooks: TestHooks,
    _tasks: Vec<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<SettingsSyncEvent> for SettingsSyncEngine {}

impl SettingsSyncEngine {
    pub fn retry(&mut self, cx: &mut Context<Self>) {
        self.clear_transient_pause();
        self.failure_notified = false;
        self.update_required_notified = false;
        self.migration_required_notified = false;
        self.sync_now();
        cx.notify();
    }

    pub fn reset_pending_pushes_and_reconcile(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if let Err(error) = self.ensure_no_lifecycle_op_in_flight() {
            return Task::ready(Err(error));
        }
        let Some(account_id) = self.server.account_id() else {
            return Task::ready(Err(anyhow::anyhow!("not signed in")));
        };
        self.mutate_account_state(
            account_id,
            cx,
            |state| {
                state.clear_sync_progress();
                state.force_first_sync = true;
                state.require_server_bump = true;
            },
            move |engine| engine.clear_group_runtime_state(Some(account_id)),
        )
    }

    pub fn paused(&self) -> bool {
        self.pause_reason.is_some()
    }

    pub fn pause_reason(&self) -> Option<PauseReason> {
        self.pause_reason
    }

    #[cfg(test)]
    pub(crate) fn set_after_pending_apply_stage_hook(
        &mut self,
        hook: impl FnOnce() -> LocalBoxFuture<'static, ()> + 'static,
    ) {
        self.test_hooks.after_pending_apply_stage = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn set_before_apply_write_hook(
        &mut self,
        hook: impl FnOnce() -> LocalBoxFuture<'static, ()> + 'static,
    ) {
        self.test_hooks.before_apply_write = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn set_after_pending_push_persist_hook(
        &mut self,
        hook: impl FnOnce() -> LocalBoxFuture<'static, ()> + 'static,
    ) {
        self.test_hooks.after_pending_push_persist = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn set_before_reconcile_pending_apply_persist_hook(
        &mut self,
        hook: impl FnOnce() -> LocalBoxFuture<'static, ()> + 'static,
    ) {
        self.test_hooks.before_reconcile_pending_apply_persist = Some(Box::new(hook));
    }

    #[cfg(test)]
    pub(crate) fn state_write_lock(&self) -> Arc<Mutex<()>> {
        self.storage.write_lock.clone()
    }

    pub fn is_websocket_connected(&self) -> bool {
        self.websocket_connected
    }

    pub fn update_required_notified(&self) -> bool {
        self.update_required_notified
    }

    pub fn migration_required_notified(&self) -> bool {
        self.migration_required_notified
    }

    pub fn state(&self) -> Option<&SyncState> {
        let account_id = self.server.account_id()?;
        self.state
            .as_ref()
            .filter(|state| state.user_id == Some(account_id))
    }

    pub fn ensure_state_loaded(&mut self, cx: &mut Context<Self>) {
        if self.state.is_some() {
            return;
        }
        let storage = self.storage.clone();
        let generation = self.state_generation;
        self.state_load_task = cx.spawn(async move |engine, cx| {
            let state = match storage.load().await {
                Ok(LoadedStateFile::Present { state, .. }) => Some(state),
                Ok(LoadedStateFile::Missing) => Some(SyncState::default()),
                Ok(LoadedStateFile::Corrupt { .. }) => None,
                Ok(LoadedStateFile::UpdateRequired) => return,
                Err(error) => {
                    log::warn!("settings sync: failed to load the sync state: {error:#}");
                    return;
                }
            };
            engine
                .update(cx, |engine, cx| {
                    if engine.state.is_none() && engine.state_generation == generation {
                        engine.state = state;
                        cx.notify();
                    }
                })
                .ok();
        });
    }

    pub fn status(&self) -> &SettingsSyncStatus {
        &self.status
    }

    pub fn last_synced_at(&self) -> Option<SystemTime> {
        let account_id = self.server.account_id()?;
        self.status.last_synced.get(&account_id).copied()
    }

    pub fn activity(&self, cx: &App) -> SyncActivity {
        if !sync_enabled(cx) {
            SyncActivity::Off
        } else if !cx.has_flag::<SettingsSyncFeatureFlag>() || self.cloud_unavailable {
            SyncActivity::FeatureUnavailable
        } else if !self.server.is_ready() {
            SyncActivity::SignedOut
        } else if let Some(reason) = self.pause_reason {
            SyncActivity::Paused(reason)
        } else if self.pending_decision.is_some() {
            SyncActivity::WaitingForDecision
        } else if self.status.last_error.is_some() {
            SyncActivity::Failing
        } else {
            SyncActivity::On
        }
    }

    pub fn pending_decision(&self) -> Option<&PendingDecision> {
        self.pending_decision.as_ref()
    }

    pub fn recent_conflicts(&self) -> Option<&ConflictBatch> {
        self.recent_conflicts
            .as_ref()
            .filter(|recent| self.in_group(recent.account_id, &recent.group_id))
    }

    pub fn this_system_id(&self) -> Option<String> {
        self.server.system_id()
    }

    pub fn account_id(&self) -> Option<u32> {
        self.server.account_id()
    }

    pub fn hosts_revision(&self) -> u64 {
        self.hosts_revision
    }

    pub fn membership_change_in_flight(&self) -> bool {
        self.membership_changes_in_flight > 0 || self.erase_in_flight
    }

    pub fn accept_consent(&mut self, account_id: u32, cx: &mut Context<Self>) -> Task<Result<()>> {
        self.mutate_account_state(
            account_id,
            cx,
            |state| {
                state.consented = true;
            },
            |engine| {
                engine.pending_decision = None;
            },
        )
    }

    pub fn choose_first_sync(
        &mut self,
        preview: FirstSyncPreview,
        choice: FirstSyncChoice,
        cx: &mut Context<Self>,
    ) {
        self.approved_first_sync = Some(ApprovedFirstSync { preview, choice });
        self.pending_decision = None;
        cx.notify();
        self.sync_now();
    }

    pub fn join_group(
        &mut self,
        account_id: u32,
        group: SyncedSettingsGroupTarget,
        label: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<SyncedSettingsHost>> {
        self.run_membership_change(account_id, cx, async move |server| {
            server
                .join_group(account_id, JoinSyncedSettingsGroupBody { label, group })
                .await
        })
    }

    pub fn move_current_host(
        &mut self,
        account_id: u32,
        expected_device_id: String,
        expected_current_group_id: String,
        group: SyncedSettingsGroupTarget,
        cx: &mut Context<Self>,
    ) -> Task<Result<SyncedSettingsHost>> {
        let Some(host_system_id) = self.server.system_id() else {
            return Task::ready(Err(anyhow::anyhow!("this device has no system id")));
        };
        self.run_membership_change(account_id, cx, async move |server| {
            server
                .update_host(
                    account_id,
                    &host_system_id,
                    UpdateSyncedSettingsHostBody {
                        label: None,
                        group: Some(group),
                        expected_device_id,
                        expected_current_group_id: Some(expected_current_group_id),
                    },
                )
                .await
        })
    }

    pub fn list_hosts(
        &self,
        expected_account_id: u32,
        cx: &mut Context<Self>,
    ) -> Task<Result<SyncedSettingsHosts>> {
        if self.server.account_id() != Some(expected_account_id) {
            return Task::ready(Err(anyhow::Error::from(ClientApiError::NotSignedIn)));
        }
        let server = self.server.clone();
        cx.background_spawn(async move {
            if server.account_id() != Some(expected_account_id) {
                return Err(anyhow::Error::from(ClientApiError::NotSignedIn));
            }
            let hosts = server.list_hosts(expected_account_id).await?;
            Ok(SyncedSettingsHosts {
                account_id: expected_account_id,
                hosts,
            })
        })
    }

    pub fn update_host(
        &mut self,
        account_id: u32,
        host_system_id: String,
        body: UpdateSyncedSettingsHostBody,
        cx: &mut Context<Self>,
    ) -> Task<Result<SyncedSettingsHost>> {
        self.host_operation(account_id, cx, async move |server| {
            server.update_host(account_id, &host_system_id, body).await
        })
    }

    pub fn remove_host(
        &mut self,
        account_id: u32,
        host_system_id: String,
        expected_device_id: String,
        expected_current_group_id: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.host_operation(account_id, cx, async move |server| {
            server
                .delete_host(
                    account_id,
                    &host_system_id,
                    &expected_device_id,
                    &expected_current_group_id,
                )
                .await
        })
    }

    pub fn list_history(
        &self,
        expected_account_id: u32,
        cx: &mut Context<Self>,
    ) -> Task<Result<SyncedSettingsHistory>> {
        if self.server.account_id() != Some(expected_account_id) {
            return Task::ready(Err(anyhow::Error::from(ClientApiError::NotSignedIn)));
        }
        let server = self.server.clone();
        let kind = self.document.kind;
        cx.background_spawn(async move {
            if server.account_id() != Some(expected_account_id) {
                return Err(anyhow::Error::from(ClientApiError::NotSignedIn));
            }
            let history = server
                .list_history(expected_account_id, kind, HISTORY_LIMIT)
                .await?;
            Ok(SyncedSettingsHistory {
                account_id: expected_account_id,
                group_id: history.group_id,
                revisions: history.revisions,
            })
        })
    }

    pub fn restore_revision(
        &mut self,
        version: u64,
        account_id: u32,
        group_id: String,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if !self.in_group(account_id, &group_id) {
            return Task::ready(Err(anyhow::anyhow!(
                "this history belongs to another account or sync group, not restoring it"
            )));
        }
        let generation = self.state_generation;
        let server = self.server.clone();
        let kind = self.document.kind;
        self.spawn_owned(cx, async move |engine, cx| {
            let fetched = server.get_revision(account_id, kind, version).await?;
            anyhow::ensure!(
                fetched.group_id == group_id,
                "this history belongs to another sync group, not restoring it"
            );
            let revision = fetched.revision;
            Self::write_local_target(
                &engine,
                cx,
                generation,
                account_id,
                group_id,
                move |strategy, local_full, exclusions| {
                    build_restored_target(revision, strategy, local_full, exclusions)
                },
            )
            .await
        })
    }

    pub fn revert_conflicts(
        &mut self,
        paths: &[SyncPath],
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let Some(recent) = &self.recent_conflicts else {
            return Task::ready(Ok(()));
        };
        if !self.in_group(recent.account_id, &recent.group_id) {
            return Task::ready(Err(anyhow::anyhow!(
                "these conflicts belong to another account or sync group, not reverting them"
            )));
        }
        let requested = paths.iter().collect::<BTreeSet<_>>();
        let (conflicts, reverted_paths): (Vec<_>, BTreeSet<_>) = recent
            .conflicts
            .iter()
            .filter(|conflict| requested.contains(&conflict.path))
            .map(|conflict| (conflict.clone(), conflict.path.clone()))
            .unzip();
        let (account_id, group_id) = (recent.account_id, recent.group_id.clone());
        let generation = self.state_generation;
        self.spawn_owned(cx, async move |engine, cx| {
            Self::write_local_target(
                &engine,
                cx,
                generation,
                account_id,
                group_id,
                move |_, local_full, exclusions| {
                    build_reverted_target(conflicts, local_full, exclusions)
                },
            )
            .await?;
            engine.update(cx, |engine, cx| {
                if let Some(recent) = &mut engine.recent_conflicts {
                    recent
                        .conflicts
                        .retain(|conflict| !reverted_paths.contains(&conflict.path));
                    engine
                        .unannounced_conflict_paths
                        .retain(|path| !reverted_paths.contains(path));
                    if recent.conflicts.is_empty() {
                        engine.recent_conflicts = None;
                        engine.unannounced_conflict_paths.clear();
                    }
                }
                cx.notify();
            })
        })
    }

    pub fn erase_cloud_data(
        &mut self,
        scope: SyncedSettingsErasureScope,
        account_id: u32,
        expected_group_id: Option<String>,
        expected_device_id: Option<String>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        if let Err(error) = self.ensure_lifecycle_ready(account_id) {
            return Task::ready(Err(error));
        }
        let expected_device_id = if scope == SyncedSettingsErasureScope::Group {
            if expected_group_id.is_none() {
                return Task::ready(Err(anyhow::anyhow!(
                    "this device is not in a sync group, nothing to erase"
                )));
            }
            let Some(device_id) = expected_device_id.filter(|id| !id.is_empty()).or_else(|| {
                self.state()
                    .filter(|state| state.group_id.as_deref() == expected_group_id.as_deref())
                    .and_then(|state| state.device_id.clone())
                    .filter(|id| !id.is_empty())
            }) else {
                return Task::ready(Err(anyhow::anyhow!(
                    "this device is not registered in that sync group, review the sync status and try again"
                )));
            };
            Some(device_id)
        } else {
            None
        };
        self.erase_in_flight = true;
        cx.notify();
        let lifecycle_generation = self.account_lifecycle_generation;
        let server = self.server.clone();
        let storage = self.storage.clone();
        self.spawn_owned(cx, async move |engine, cx| {
            let result = async {
                server
                    .erase(
                        account_id,
                        scope,
                        expected_group_id.as_deref(),
                        expected_device_id.as_deref(),
                    )
                    .await?;
                let Some(state) = storage
                    .update_locked(cx, |persisted| {
                        if server.account_id() != Some(account_id)
                            || persisted.user_id.is_some_and(|other| other != account_id)
                        {
                            return Ok(false);
                        }
                        *persisted = SyncState::for_account(account_id);
                        Ok(true)
                    })
                    .await
                    .context(
                        "the cloud copy is erased, but the sync state could not be saved on this device",
                    )?
                else {
                    return Ok(());
                };
                let switched_off = engine.update(cx, |engine, cx| {
                    if engine.server.account_id() != Some(account_id) {
                        return None;
                    }
                    let should_switch_off =
                        engine.account_lifecycle_generation == lifecycle_generation;
                    engine.state_generation += 1;
                    engine.account_lifecycle_generation += 1;
                    engine.state = Some(state);
                    engine.clear_group_runtime_state(Some(account_id));
                    cx.notify();
                    if !should_switch_off {
                        return None;
                    }
                    if !sync_enabled(cx) {
                        cx.emit(SettingsSyncEvent::Erased);
                        return None;
                    }
                    let post_erase_generation = engine.account_lifecycle_generation;
                    let engine_weak = cx.entity().downgrade();
                    Some(set_sync_enabled_if(
                        false,
                        storage.fs.clone(),
                        move |cx| {
                            engine_weak
                                .read_with(cx, |engine, _| {
                                    engine.account_lifecycle_generation == post_erase_generation
                                        && engine.server.account_id() == Some(account_id)
                                })
                                .unwrap_or(false)
                        },
                        cx,
                    ))
                })?;
                if let Some(switched_off) = switched_off {
                    let switched_off = switched_off.await.context(
                        "the cloud copy is erased, but settings sync could not be turned off on this device",
                    )?;
                    if switched_off {
                        engine.update(cx, |engine, cx| {
                            if engine.server.account_id() == Some(account_id) {
                                cx.emit(SettingsSyncEvent::Erased);
                            }
                        })?;
                    }
                }
                Ok(())
            }
            .await;
            engine.update(cx, |engine, cx| {
                engine.erase_in_flight = false;
                cx.notify();
                if result.is_err() || syncing_account(engine.server.as_ref(), cx).is_some() {
                    engine.sync_now();
                }
            })?;
            result
        })
    }

    pub(crate) fn new(
        server: Arc<dyn SettingsSyncServer>,
        fs: Arc<dyn Fs>,
        document: SyncedDocument,
        state_file_path: PathBuf,
        cx: &mut Context<Self>,
    ) -> Self {
        let (sync_tx, sync_rx) = mpsc::unbounded();

        let (mut document_file_rx, document_file_watcher) = watch_config_file(
            cx.background_executor(),
            fs.clone(),
            document.file_path.clone(),
        );
        let watch_task = cx.spawn(async move |engine, cx| {
            let _document_file_watcher = document_file_watcher;
            while let Some(content) = document_file_rx.next().await {
                if engine
                    .update(cx, |engine, cx| {
                        if engine.see_text(&content) {
                            if engine.pause_reason.is_some()
                                && engine.pause_reason != Some(PauseReason::PendingPushLimit)
                            {
                                engine.pause_reason = None;
                                cx.notify();
                            }
                            engine.schedule_sync();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        });

        let sync_task = cx.spawn(async move |engine, cx| {
            Self::run_sync_loop(engine, sync_rx, cx).await;
        });

        let websocket_connected = server.is_websocket_connected();
        let mut tasks = Vec::from([watch_task, sync_task]);
        if let Some(mut websocket_updates) = server.websocket_status_updates() {
            tasks.push(cx.spawn(async move |engine, cx| {
                let mut was_connected = websocket_connected;
                while let Some(connected) = websocket_updates.next().await {
                    if engine
                        .update(cx, |engine, cx| {
                            engine.websocket_connected = connected;
                            cx.notify();
                            if !was_connected && connected {
                                engine.sync_now();
                            } else if was_connected && !connected {
                                engine.send_trigger(SyncTrigger::PollScheduleChanged);
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                    was_connected = connected;
                }
            }));
        }

        let signed_in_account = server.account_id();
        let syncing_account = syncing_account(server.as_ref(), cx);
        let last_sync_enabled = sync_enabled(cx);
        Self {
            storage: StateStore::new(fs, state_file_path),
            server,
            document,
            strategy: None,
            state: None,
            last_seen_text: None,
            pause_reason: None,
            pending_decision: None,
            approved_first_sync: None,
            recent_conflicts: None,
            unannounced_conflict_paths: BTreeSet::new(),
            status: SettingsSyncStatus::default(),
            update_required_notified: false,
            migration_required_notified: false,
            cloud_unavailable: false,
            flag_gate_notified: false,
            signed_in_account,
            syncing_account,
            last_sync_enabled,
            websocket_connected,
            failure_notified: false,
            hosts_revision: 0,
            state_generation: 0,
            account_lifecycle_generation: 0,
            erase_in_flight: false,
            state_load_task: Task::ready(()),
            membership_changes_in_flight: 0,
            owned_tasks: BTreeMap::new(),
            next_owned_task_id: 0,
            sync_tx,
            #[cfg(test)]
            test_hooks: TestHooks::default(),
            _tasks: tasks,
            _subscriptions: Vec::from([
                cx.observe_global::<FeatureFlagStore>(Self::handle_inputs_changed),
                cx.observe_global::<SettingsStore>(Self::handle_inputs_changed),
            ]),
        }
    }

    pub(crate) fn handle_inputs_changed(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        let current_account = self.server.account_id();
        let account_changed = current_account != self.signed_in_account;
        let syncing_account = syncing_account(self.server.as_ref(), cx);
        let current_sync_enabled = sync_enabled(cx);
        let sync_reenabled = !self.last_sync_enabled && current_sync_enabled;
        self.last_sync_enabled = current_sync_enabled;
        let syncing_account_changed = syncing_account != self.syncing_account;
        if !syncing_account_changed && !account_changed && !sync_reenabled {
            return;
        }
        if account_changed {
            self.signed_in_account = current_account;
            self.state_generation += 1;
            self.account_lifecycle_generation += 1;
            self.state = None;
            self.owned_tasks.clear();
            self.erase_in_flight = false;
            self.membership_changes_in_flight = 0;
            self.state_load_task = Task::ready(());
            self.clear_group_runtime_state(None);
        } else {
            if sync_reenabled {
                self.account_lifecycle_generation += 1;
            }
            if syncing_account_changed {
                if self.syncing_account.is_some() {
                    self.state_generation += 1;
                }
                self.pause_reason = None;
                self.approved_first_sync = None;
                self.pending_decision = None;
                self.clear_failure();
            }
        }
        self.syncing_account = syncing_account;
        if account_changed || syncing_account_changed {
            if syncing_account.is_some() && !self.erase_in_flight {
                self.schedule_sync();
            } else {
                self.send_trigger(SyncTrigger::PollScheduleChanged);
            }
        }
    }

    pub(crate) fn handle_remote_invalidated(&mut self, cx: &mut Context<Self>) {
        self.state_generation += 1;
        self.bump_hosts_revision(cx);
        self.schedule_sync();
    }

    pub(crate) fn schedule_sync(&mut self) {
        self.send_trigger(SyncTrigger::Debounced);
    }

    pub(crate) fn pause(&mut self, reason: PauseReason, cx: &mut Context<Self>) {
        self.pause_reason = Some(reason);
        cx.emit(SettingsSyncEvent::Paused(reason));
        cx.notify();
    }

    pub(crate) fn handle_remote_changed(&mut self, group_id: &str, kind: &str, version: u64) {
        let same_group = self
            .state
            .as_ref()
            .and_then(|state| state.group_id.as_deref())
            .is_none_or(|our_group_id| our_group_id == group_id);
        if kind == self.document.kind && same_group {
            self.send_trigger(SyncTrigger::RemoteChanged { version });
        }
    }

    fn sync_now(&mut self) {
        self.send_trigger(SyncTrigger::Immediate);
    }

    fn host_operation<T: Send + 'static>(
        &mut self,
        account_id: u32,
        cx: &mut Context<Self>,
        request: impl AsyncFnOnce(Arc<dyn SettingsSyncServer>) -> Result<T> + 'static,
    ) -> Task<Result<T>> {
        if self.server.account_id() != Some(account_id) {
            return Task::ready(Err(anyhow::anyhow!(OTHER_ACCOUNT_ERROR)));
        }
        let server = self.server.clone();
        self.spawn_owned(cx, async move |engine, cx| {
            let result = request(server).await;
            if result.is_ok() {
                engine.update(cx, |engine, cx| engine.bump_hosts_revision(cx))?;
            }
            result
        })
    }

    fn bump_hosts_revision(&mut self, cx: &mut Context<Self>) {
        self.hosts_revision += 1;
        cx.notify();
    }

    fn already_synced(&self, trigger: &SyncTrigger) -> bool {
        match trigger {
            SyncTrigger::PollScheduleChanged => true,
            SyncTrigger::RemoteChanged { version } => self
                .state
                .as_ref()
                .filter(|state| state.pending_apply.is_none())
                .and_then(|state| state.base.as_ref())
                .is_some_and(|base| base.server_version >= *version),
            SyncTrigger::Debounced | SyncTrigger::Immediate => false,
        }
    }

    fn fence_holds(&self, generation: u64) -> bool {
        self.state_generation == generation
            && !self.erase_in_flight
            && self.membership_changes_in_flight == 0
    }

    fn cycle_may_proceed(&self, generation: u64, account_id: u32, cx: &App) -> bool {
        self.fence_holds(generation)
            && syncing_account(self.server.as_ref(), cx) == Some(account_id)
    }

    fn ensure_no_lifecycle_op_in_flight(&self) -> Result<()> {
        if self.erase_in_flight {
            anyhow::bail!("an erase is already in progress");
        }
        if self.membership_changes_in_flight > 0 {
            anyhow::bail!("a sync group change is already in progress");
        }
        Ok(())
    }

    fn ensure_lifecycle_ready(&self, account_id: u32) -> Result<()> {
        self.ensure_no_lifecycle_op_in_flight()?;
        if self.server.account_id() != Some(account_id) {
            anyhow::bail!(OTHER_ACCOUNT_ERROR);
        }
        Ok(())
    }

    fn mutate_account_state(
        &mut self,
        account_id: u32,
        cx: &mut Context<Self>,
        mut mutate: impl FnMut(&mut SyncState) + 'static,
        finish: impl FnOnce(&mut Self) + 'static,
    ) -> Task<Result<()>> {
        if let Err(error) = self.ensure_lifecycle_ready(account_id) {
            return Task::ready(Err(error));
        }
        let storage = self.storage.clone();
        self.spawn_owned(cx, async move |engine, cx| {
            let Some(state) = storage
                .update_locked(cx, |state| {
                    engine
                        .read_with(cx, |engine, _| engine.ensure_lifecycle_ready(account_id))??;
                    if state.user_id != Some(account_id) {
                        *state = SyncState::for_account(account_id);
                    }
                    mutate(state);
                    Ok(true)
                })
                .await?
            else {
                return Ok(());
            };
            engine.update(cx, |engine, cx| {
                engine.ensure_lifecycle_ready(account_id)?;
                engine.state_generation += 1;
                engine.account_lifecycle_generation += 1;
                engine.state = Some(state);
                finish(engine);
                cx.notify();
                engine.sync_now();
                Ok(())
            })?
        })
    }

    fn run_membership_change(
        &mut self,
        account_id: u32,
        cx: &mut Context<Self>,
        request: impl AsyncFnOnce(Arc<dyn SettingsSyncServer>) -> Result<SyncedSettingsHost> + 'static,
    ) -> Task<Result<SyncedSettingsHost>> {
        if let Err(error) = self.ensure_lifecycle_ready(account_id) {
            return Task::ready(Err(error));
        }
        self.membership_changes_in_flight += 1;
        cx.notify();
        let server = self.server.clone();
        let storage = self.storage.clone();
        self.spawn_owned(cx, async move |engine, cx| {
            let result = request(server.clone()).await;
            let finish_result = if let Ok(host) = &result {
                engine.update(cx, |engine, cx| {
                    engine.state_generation += 1;
                    engine.account_lifecycle_generation += 1;
                    engine.bump_hosts_revision(cx)
                })?;
                let update_result = storage
                    .update_locked(cx, |state| {
                        if server.account_id() != Some(account_id)
                            || state.user_id != Some(account_id)
                        {
                            return Ok(false);
                        }
                        state.group_id = Some(host.group_id.clone());
                        state.device_id = Some(host.id.clone());
                        state.clear_sync_progress();
                        Ok(true)
                    })
                    .await;
                let next_state = match &update_result {
                    Ok(Some(state)) => Some(state.clone()),
                    Ok(None) | Err(_) => None,
                };
                engine.update(cx, |engine, _| {
                    if engine.server.account_id() == Some(account_id) {
                        engine.state = next_state;
                        engine.clear_group_runtime_state(Some(account_id));
                    }
                })?;
                update_result.map(|_| ())
            } else {
                Ok(())
            };
            engine.update(cx, |engine, cx| {
                engine.membership_changes_in_flight -= 1;
                cx.notify();
                engine.sync_now();
            })?;
            finish_result?;
            result
        })
    }

    fn spawn_owned<T: Send + 'static>(
        &mut self,
        cx: &mut Context<Self>,
        operation: impl AsyncFnOnce(WeakEntity<Self>, &mut AsyncApp) -> Result<T> + 'static,
    ) -> Task<Result<T>> {
        let task_id = self.next_owned_task_id;
        self.next_owned_task_id += 1;
        let (result_tx, result_rx) = oneshot::channel();
        let task = cx.spawn(async move |engine, cx| {
            let result = operation(engine.clone(), cx).await;
            result_tx.send(result).ok();
            engine
                .update(cx, |engine, _| engine.owned_tasks.remove(&task_id))
                .ok();
        });
        self.owned_tasks.insert(task_id, task);
        cx.background_spawn(async move {
            result_rx
                .await
                .context("the settings sync operation was interrupted")?
        })
    }

    fn send_trigger(&mut self, trigger: SyncTrigger) {
        self.sync_tx.unbounded_send(trigger).ok();
    }

    fn record_cycle_result(&mut self, result: Result<CycleEnd>, cx: &mut Context<Self>) {
        match result {
            Ok(CycleEnd::Abandoned) => return,
            Ok(CycleEnd::Completed) => self.clear_failure(),
            Err(error) => {
                self.status.last_error = Some(format!("{error:#}"));
                self.cloud_unavailable = error.is::<SyncNotImplementedError>();
                let pause_reason = if error.is::<RepeatedConflicts>() {
                    Some(PauseReason::RepeatedConflicts)
                } else if error.is::<PendingPushLimitReached>() {
                    Some(PauseReason::PendingPushLimit)
                } else {
                    None
                };
                if let Some(reason) = pause_reason {
                    self.pause(reason, cx);
                }
                let update_required = error.is::<UpdateRequired>();
                let migration_required = error.is::<MigrationRequired>();
                if update_required {
                    self.pending_decision = None;
                    if !self.update_required_notified {
                        cx.emit(SettingsSyncEvent::UpdateRequired);
                    }
                }
                if migration_required && !self.migration_required_notified {
                    cx.emit(SettingsSyncEvent::MigrationRequired);
                }
                self.update_required_notified = update_required;
                self.migration_required_notified = migration_required;
                let reported_elsewhere = self.cloud_unavailable
                    || pause_reason.is_some()
                    || update_required
                    || migration_required
                    || error.is::<InvalidLocalDocument>()
                    || matches!(
                        error.downcast_ref::<ClientApiError>(),
                        Some(ClientApiError::ConnectionFailed { .. })
                    );
                if !self.failure_notified && !reported_elsewhere {
                    self.failure_notified = true;
                    cx.emit(SettingsSyncEvent::SyncFailed);
                }
            }
        }
        cx.notify();
    }

    fn see_text(&mut self, text: &str) -> bool {
        let is_new = self.last_seen_text.as_deref() != Some(text);
        if is_new {
            self.last_seen_text = Some(text.to_owned());
            self.failure_notified = false;
        }
        is_new
    }

    fn clear_group_runtime_state(&mut self, account_id: Option<u32>) {
        if let Some(account_id) = account_id {
            self.status.last_synced.remove(&account_id);
        }
        self.pause_reason = None;
        self.pending_decision = None;
        self.approved_first_sync = None;
        self.recent_conflicts = None;
        self.unannounced_conflict_paths.clear();
        self.clear_failure();
    }

    fn clear_transient_pause(&mut self) {
        if self.pause_reason == Some(PauseReason::RepeatedConflicts)
            || self.pause_reason == Some(PauseReason::PendingPushLimit)
        {
            self.pause_reason = None;
        }
    }

    fn clear_failure(&mut self) {
        self.status.last_error = None;
        self.cloud_unavailable = false;
        self.failure_notified = false;
        self.update_required_notified = false;
        self.migration_required_notified = false;
        self.clear_transient_pause();
    }

    fn set_pending_decision(&mut self, decision: Option<PendingDecision>, cx: &mut Context<Self>) {
        if self.pending_decision != decision {
            let announce = decision.as_ref().is_some_and(|decision| {
                self.pending_decision
                    .as_ref()
                    .is_none_or(|pending| !pending.same_context(decision))
            });
            self.pending_decision = decision;
            if announce {
                cx.emit(SettingsSyncEvent::DecisionRequired);
            }
            cx.notify();
        }
    }

    async fn ensure_strategy(
        engine: &WeakEntity<Self>,
        cx: &mut AsyncApp,
    ) -> Result<Arc<dyn SyncStrategy>> {
        let (strategy, build_strategy) = engine.read_with(cx, |engine, _| {
            (engine.strategy.clone(), engine.document.build_strategy)
        })?;
        if let Some(strategy) = strategy {
            return Ok(strategy);
        }
        let strategy = cx.background_spawn(async move { build_strategy() }).await;
        engine.update(cx, |engine, _| {
            engine.strategy = Some(strategy.clone());
        })?;
        Ok(strategy)
    }

    async fn write_local_target(
        engine: &WeakEntity<Self>,
        cx: &mut AsyncApp,
        generation: u64,
        account_id: u32,
        group_id: String,
        build_target: impl 'static
        + Send
        + FnOnce(&dyn SyncStrategy, &PathMap, &ExclusionSet) -> Result<PathMap>,
    ) -> Result<()> {
        let strategy = Self::ensure_strategy(engine, cx).await?;
        let (fs, document_path) = engine.read_with(cx, |engine, _| {
            (engine.storage.fs.clone(), engine.document.file_path.clone())
        })?;
        let text = fs
            .load(&document_path)
            .await
            .context("loading the settings file")?;
        let (text, new_text) = cx
            .background_spawn(async move {
                let local_doc = parse_local_document(&text)?;
                if let Some(problem) = invalid_exclusion_list(&local_doc)
                    .or_else(|| strategy.partial_exclusion(&local_doc))
                {
                    anyhow::bail!("{problem}, not changing the settings until it is fixed");
                }
                let local_full = strategy.flatten(&local_doc);
                let mut exclusions = strategy.built_in_exclusions();
                exclusions.extend_from_doc(&local_doc);
                let target = build_target(strategy.as_ref(), &local_full, &exclusions)?;
                let new_text = strategy.apply(&text, &local_full, &target)?;
                anyhow::Ok((text, new_text))
            })
            .await?;
        if new_text != text {
            let request = LocalApplyRequest {
                document_path,
                expected_settings_text: text,
                new_settings_text: new_text,
                account_id,
                group_id: group_id.clone(),
                commit: None,
            };
            match Self::apply_local_document(engine, cx, request, move |engine, _| {
                engine.fence_holds(generation) && engine.in_group(account_id, &group_id)
            })
            .await?
            {
                LocalApplyOutcome::Committed => {}
                LocalApplyOutcome::Failed(error) => return Err(error),
                _ => anyhow::bail!(
                    "the settings file or the sync group changed while writing synced settings, try again"
                ),
            }
        }
        engine.update(cx, |engine, _| engine.sync_now())
    }

    async fn apply_local_document(
        engine: &WeakEntity<Self>,
        cx: &mut AsyncApp,
        request: LocalApplyRequest,
        still_valid: impl 'static + Fn(&Self, &App) -> bool,
    ) -> Result<LocalApplyOutcome> {
        let (result_tx, result_rx) = oneshot::channel();
        let engine = engine.clone();
        cx.update(|cx| {
            cx.global::<SettingsStore>()
                .enqueue_settings_file_job(move |mut cx| {
                    async move {
                        let result = Self::apply_local_document_inner(
                            &engine,
                            &mut cx,
                            request,
                            still_valid,
                        )
                        .await;
                        result_tx.send(result).ok();
                        Ok(())
                    }
                    .boxed_local()
                })
        });
        result_rx
            .await
            .context("the settings file write was dropped")?
    }

    async fn apply_local_document_inner(
        engine: &WeakEntity<Self>,
        cx: &mut AsyncApp,
        request: LocalApplyRequest,
        still_valid: impl Fn(&Self, &App) -> bool,
    ) -> Result<LocalApplyOutcome> {
        let LocalApplyRequest {
            document_path,
            expected_settings_text,
            new_settings_text,
            account_id,
            group_id,
            commit,
        } = request;
        let is_valid = |cx: &AsyncApp| engine.read_with(cx, |engine, cx| still_valid(engine, cx));
        let aborted = LocalApplyOutcome::Aborted { rolled_back: None };
        if !is_valid(cx)? {
            return Ok(aborted);
        }
        let storage = engine.read_with(cx, |engine, _| engine.storage.clone())?;
        let _guard = storage.lock(cx).await?;
        if !is_valid(cx)? {
            return Ok(aborted);
        }
        let (persisted_state, persisted_text) = match storage.load().await? {
            LoadedStateFile::Present { state, text } => (state, text),
            LoadedStateFile::Missing | LoadedStateFile::Corrupt { .. } => return Ok(aborted),
            LoadedStateFile::UpdateRequired => return Err(anyhow::Error::new(UpdateRequired)),
        };
        let state_matches = commit
            .as_ref()
            .is_none_or(|c| c.expected_state_text.as_deref() == Some(persisted_text.as_str()));
        if persisted_state.user_id != Some(account_id)
            || !persisted_state.consented
            || persisted_state.group_id.as_deref() != Some(group_id.as_str())
            || persisted_state.pending_apply.is_some()
            || !state_matches
            || !file_matches(storage.fs.as_ref(), &document_path, &expected_settings_text).await
        {
            return Ok(aborted);
        }
        write_pre_apply_backup(storage.fs.as_ref(), &storage.path, &expected_settings_text).await;
        if !is_valid(cx)? {
            return Ok(aborted);
        }

        let rollback = async |cx: &mut AsyncApp, mut state: SyncState, reason: &str| {
            state.pending_apply = None;
            match storage.write_locked(&state).await {
                Ok(text) => {
                    engine
                        .update(cx, |engine, cx| {
                            if still_valid(engine, cx) {
                                engine.state = Some(state.clone());
                            }
                        })
                        .ok();
                    Some((state, text))
                }
                Err(error) => {
                    log::warn!(
                        "settings sync: failed to roll back pending apply after {reason}: {error:#}"
                    );
                    None
                }
            }
        };

        let staged = if let Some(commit) = commit {
            let mut staged_state = commit.staged_base_state;
            staged_state.format_version = SYNC_STATE_FORMAT_VERSION;
            staged_state.pending_apply = Some(PendingApply {
                group_id,
                expected_settings_hash: sha256_hex(&expected_settings_text),
                target_settings_hash: sha256_hex(&new_settings_text),
                next_base: commit.next_base.clone(),
            });
            if let Err(error) = storage.write_locked(&staged_state).await {
                return Ok(LocalApplyOutcome::Failed(error));
            }
            #[cfg(test)]
            run_test_hook(engine, cx, |hooks| hooks.after_pending_apply_stage.take()).await;
            let valid = engine.update(cx, |engine, cx| {
                still_valid(engine, cx)
                    .then(|| engine.state = Some(staged_state.clone()))
                    .is_some()
            })?;
            if !valid {
                let rolled_back = rollback(
                    cx,
                    persisted_state,
                    "sync state changed before writing settings",
                )
                .await;
                return Ok(LocalApplyOutcome::Aborted { rolled_back });
            }
            #[cfg(test)]
            run_test_hook(engine, cx, |hooks| hooks.before_apply_write.take()).await;
            Some((staged_state, commit.next_base))
        } else {
            None
        };

        match storage
            .fs
            .atomic_write_if_unchanged(
                &document_path,
                Some(expected_settings_text.as_bytes()),
                new_settings_text.as_bytes(),
            )
            .await
        {
            Ok(true) => {}
            Ok(false) => {
                let rolled_back = match staged {
                    Some((state, _)) => {
                        rollback(cx, state, "settings changed concurrently before writing").await
                    }
                    None => None,
                };
                return Ok(LocalApplyOutcome::Aborted { rolled_back });
            }
            Err(error) => {
                if let Some((state, _)) = staged
                    && file_matches(storage.fs.as_ref(), &document_path, &expected_settings_text)
                        .await
                {
                    rollback(cx, state, "settings write failed").await;
                }
                return Ok(LocalApplyOutcome::Failed(
                    error.context("writing the settings file"),
                ));
            }
        }

        engine.update(cx, |engine, cx| {
            engine.last_seen_text = Some(new_settings_text);
            if staged.is_none() && still_valid(engine, cx) {
                if engine.pause_reason != Some(PauseReason::PendingPushLimit) {
                    engine.pause_reason = None;
                }
                engine.failure_notified = false;
                cx.notify();
            }
        })?;
        let Some((mut staged_state, next_base)) = staged else {
            return Ok(LocalApplyOutcome::Committed);
        };
        if !is_valid(cx)? {
            return Ok(LocalApplyOutcome::StateChangedAfterWrite);
        }
        staged_state.base = Some(next_base);
        staged_state.pending_apply = None;
        staged_state.force_first_sync = false;
        match storage.write_locked(&staged_state).await {
            Ok(_) => {
                engine
                    .update(cx, |engine, cx| {
                        if still_valid(engine, cx) {
                            engine.state = Some(staged_state);
                        }
                    })
                    .ok();
                Ok(LocalApplyOutcome::Committed)
            }
            Err(error) => Ok(LocalApplyOutcome::CommitFailed(error)),
        }
    }

    fn in_group(&self, account_id: u32, group_id: &str) -> bool {
        self.server.account_id() == Some(account_id)
            && self.state.as_ref().is_some_and(|state| {
                state.user_id == Some(account_id) && state.group_id.as_deref() == Some(group_id)
            })
    }

    async fn run_sync_loop(
        engine: WeakEntity<Self>,
        mut sync_rx: mpsc::UnboundedReceiver<SyncTrigger>,
        cx: &mut AsyncApp,
    ) {
        let mut retry_delay = None;
        loop {
            let Some(mut triggers) =
                Self::next_sync_triggers(&engine, &mut sync_rx, retry_delay, cx).await
            else {
                return;
            };
            if !triggers.contains(&SyncTrigger::Immediate) {
                cx.background_executor().timer(SYNC_DEBOUNCE).await;
                while let Ok(trigger) = sync_rx.try_recv() {
                    triggers.push(trigger);
                }
            }
            let Ok(already_synced) = engine.read_with(cx, |engine, _| {
                triggers
                    .iter()
                    .all(|trigger| engine.already_synced(trigger))
            }) else {
                return;
            };
            if already_synced {
                continue;
            }
            let result = Self::run_sync(&engine, cx).await;
            retry_delay = match &result {
                Err(error) if is_transient_failure(error) => Some(
                    retry_delay.map_or(SYNC_RETRY_INITIAL_DELAY, |previous: Duration| {
                        (previous * 2).min(SYNC_RETRY_MAX_DELAY)
                    }),
                ),
                _ => None,
            };
            if let Err(error) = &result {
                log::error!("settings sync: sync cycle failed: {error:#}");
            }
            if engine
                .update(cx, |engine, cx| engine.record_cycle_result(result, cx))
                .is_err()
            {
                return;
            }
        }
    }

    async fn next_sync_triggers(
        engine: &WeakEntity<Self>,
        sync_rx: &mut mpsc::UnboundedReceiver<SyncTrigger>,
        retry_delay: Option<Duration>,
        cx: &AsyncApp,
    ) -> Option<Vec<SyncTrigger>> {
        let mut retry_timer = retry_delay.map(|delay| cx.background_executor().timer(delay).fuse());
        loop {
            let mut poll_timer = if retry_timer.is_none() {
                engine
                    .read_with(cx, |engine, _| {
                        let can_poll = engine.syncing_account.is_some()
                            && engine.pause_reason.is_none()
                            && engine.pending_decision.is_none()
                            && !engine.cloud_unavailable
                            && !engine.update_required_notified
                            && !engine.migration_required_notified
                            && engine.status.last_error.is_none();
                        can_poll.then_some(if engine.websocket_connected {
                            WS_CONNECTED_RECONCILE_INTERVAL
                        } else {
                            WS_DISCONNECTED_POLL_INTERVAL
                        })
                    })
                    .ok()?
                    .map(|interval| cx.background_executor().timer(interval).fuse())
            } else {
                None
            };
            let trigger = if let Some(mut timer) = retry_timer.as_mut().or(poll_timer.as_mut()) {
                futures::select_biased! {
                    trigger = sync_rx.next() => trigger,
                    _ = timer => Some(SyncTrigger::Immediate),
                }
            } else {
                sync_rx.next().await
            }?;
            let mut triggers = Vec::from([trigger]);
            while let Ok(trigger) = sync_rx.try_recv() {
                triggers.push(trigger);
            }
            if triggers
                .iter()
                .all(|trigger| *trigger == SyncTrigger::PollScheduleChanged)
            {
                continue;
            }
            return Some(triggers);
        }
    }

    async fn run_sync(engine: &WeakEntity<Self>, cx: &mut AsyncApp) -> Result<CycleEnd> {
        let (generation, enabled, paused, flag_enabled, account_id) =
            engine.read_with(cx, |engine, cx| {
                let generation = engine.state_generation;
                (
                    engine.fence_holds(generation).then_some(generation),
                    sync_enabled(cx),
                    engine.paused(),
                    cx.has_flag::<SettingsSyncFeatureFlag>(),
                    syncing_account(engine.server.as_ref(), cx),
                )
            })?;
        let Some(generation) = generation else {
            return Ok(CycleEnd::Abandoned);
        };
        if !flag_enabled {
            if enabled {
                engine.update(cx, |engine, _| {
                    if !engine.flag_gate_notified {
                        engine.flag_gate_notified = true;
                        log::warn!(
                            "settings sync: enabled in settings, but the feature flag is off; \
                             not syncing"
                        );
                    }
                })?;
            }
            return Ok(CycleEnd::Completed);
        }
        if paused {
            return Ok(CycleEnd::Abandoned);
        }
        let Some(account_id) = account_id else {
            return Ok(CycleEnd::Completed);
        };
        match Self::run_cycle(engine, cx, generation, account_id).await {
            Err(error)
                if !engine.read_with(cx, |engine, cx| {
                    engine.cycle_may_proceed(generation, account_id, cx)
                })? =>
            {
                log::info!("settings sync: a cycle that may no longer proceed failed: {error:#}");
                Ok(CycleEnd::Abandoned)
            }
            result => result,
        }
    }

    async fn run_cycle(
        engine: &WeakEntity<Self>,
        cx: &mut AsyncApp,
        generation: u64,
        account_id: u32,
    ) -> Result<CycleEnd> {
        let result: CycleResult<CycleEnd> = async {
            let mut cycle = SyncCycle::start(engine, cx, generation, account_id).await?;
            let local = cycle.load_local_document(cx).await?;
            let outcome = cycle.sync_with_remote(&local, cx).await?;
            cycle
                .apply_and_finish(local, outcome, cx)
                .await
                .map_err(CycleStop::from)
        }
        .await;
        match result {
            Ok(end) => Ok(end),
            Err(CycleStop::Completed) => Ok(CycleEnd::Completed),
            Err(CycleStop::Abandoned) => Ok(CycleEnd::Abandoned),
            Err(CycleStop::Error(error)) => Err(error),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record_cycle_outcome(
        &mut self,
        account_id: u32,
        group_id: String,
        applied: bool,
        cycle_completed: bool,
        merged: &PathMap,
        conflicts: Vec<Conflict>,
        cx: &mut Context<Self>,
    ) {
        if applied {
            self.approved_first_sync = None;
            if cycle_completed {
                self.status
                    .last_synced
                    .insert(account_id, SystemTime::now());
            }
        }
        let mut retained = match self.recent_conflicts.take() {
            Some(recent) if recent.account_id == account_id && recent.group_id == group_id => {
                recent.conflicts
            }
            _ => {
                self.unannounced_conflict_paths.clear();
                Vec::new()
            }
        };
        for conflict in &conflicts {
            self.unannounced_conflict_paths
                .insert(conflict.path.clone());
        }
        retained.retain(|recent| {
            value_under(merged, &recent.path).as_ref() == recent.kept_value()
                && !conflicts
                    .iter()
                    .any(|conflict| conflict.path == recent.path)
        });
        retained.extend(conflicts);
        retained.sort_by(|left, right| left.path.cmp(&right.path));
        self.unannounced_conflict_paths.retain(|path| {
            retained
                .binary_search_by(|conflict| conflict.path.cmp(path))
                .is_ok()
        });
        if applied {
            let announced_paths = std::mem::take(&mut self.unannounced_conflict_paths);
            if !announced_paths.is_empty() {
                for conflict in retained
                    .iter()
                    .filter(|conflict| announced_paths.contains(&conflict.path))
                {
                    let summary = match conflict.resolution {
                        ConflictResolution::KeptRemote => "kept the remote side from",
                        ConflictResolution::KeptLocalForExclusions => {
                            "kept the local side to protect excluded settings against remote change from"
                        }
                    };
                    log::warn!(
                        "settings sync: conflict at {}, {summary} {}",
                        conflict.path,
                        conflict.changed_by.as_deref().unwrap_or("another device")
                    );
                }
                cx.emit(SettingsSyncEvent::ConflictsResolved);
            }
        }
        self.recent_conflicts = (!retained.is_empty()).then(|| ConflictBatch {
            account_id,
            group_id,
            conflicts: retained,
        });
        cx.notify();
    }
}

pub(crate) async fn write_pre_apply_backup(
    fs: &dyn Fs,
    state_file_path: &Path,
    settings_text: &str,
) {
    let Some(parent) = state_file_path.parent() else {
        return;
    };
    if let Err(error) = ensure_parent_dir(fs, state_file_path).await {
        log::warn!("settings sync: failed to create the backup directory: {error:#}");
        return;
    }
    let backup_path = |slot: usize| {
        if slot == 0 {
            parent.join("settings_pre_apply_backup.json")
        } else {
            parent.join(format!("settings_pre_apply_backup.{slot}.json"))
        }
    };
    let newest = backup_path(0);
    if file_matches(fs, &newest, settings_text).await {
        return;
    }
    let options = RenameOptions {
        overwrite: true,
        ..RenameOptions::default()
    };
    for slot in (1..PRE_APPLY_BACKUP_SLOTS).rev() {
        let source = backup_path(slot - 1);
        if fs.is_file(&source).await
            && let Err(error) = fs.rename(&source, &backup_path(slot), options).await
        {
            log::warn!("settings sync: failed to rotate a pre-apply backup: {error:#}");
        }
    }
    if let Err(error) = fs.atomic_write(newest, settings_text.to_string()).await {
        log::warn!("settings sync: failed to write the pre-apply backup: {error:#}");
    }
}

pub(crate) fn sha256_hex(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

#[derive(Debug, thiserror::Error)]
#[error("the settings file cannot be synced until it parses")]
struct InvalidLocalDocument;

#[derive(Debug, thiserror::Error)]
#[error("settings.json uses deprecated settings, update it to the current format to sync")]
struct MigrationRequired;

#[derive(Debug, thiserror::Error)]
#[error("the synced settings were saved by a newer version of Zed, update Zed to sync")]
struct UpdateRequired;

#[derive(Debug, thiserror::Error)]
#[error(
    "other devices changed the synced settings during {MAX_PUSH_ATTEMPTS} attempts in a row, pausing settings sync"
)]
struct RepeatedConflicts;

#[derive(Debug, thiserror::Error)]
#[error("too many prior settings sync uploads are still unresolved, pausing settings sync")]
struct PendingPushLimitReached;

enum LoadedStateFile {
    Present { state: SyncState, text: String },
    Missing,
    Corrupt { text: Option<String> },
    UpdateRequired,
}

struct LocalApplyRequest {
    document_path: PathBuf,
    expected_settings_text: String,
    new_settings_text: String,
    account_id: u32,
    group_id: String,
    commit: Option<LocalApplyCommit>,
}

struct LocalApplyCommit {
    expected_state_text: Option<String>,
    staged_base_state: SyncState,
    next_base: SyncBase,
}

enum LocalApplyOutcome {
    Committed,
    CommitFailed(anyhow::Error),
    StateChangedAfterWrite,
    Failed(anyhow::Error),
    Aborted {
        rolled_back: Option<(SyncState, String)>,
    },
}

#[derive(PartialEq)]
enum SyncTrigger {
    Debounced,
    Immediate,
    PollScheduleChanged,
    RemoteChanged { version: u64 },
}

#[derive(PartialEq)]
enum CycleEnd {
    Completed,
    Abandoned,
}

enum CycleStop {
    Completed,
    Abandoned,
    Error(anyhow::Error),
}

impl From<anyhow::Error> for CycleStop {
    fn from(error: anyhow::Error) -> Self {
        Self::Error(error)
    }
}

type CycleResult<T = ()> = std::result::Result<T, CycleStop>;

struct LocalDocument {
    text: String,
    doc: Value,
    full: Arc<PathMap>,
}

struct MergedSync {
    remote: Option<SyncedSettings>,
    remote_matches: bool,
    views: CycleViews,
    merge: ThreeWayMerge,
    target: PathMap,
    exclusion_protections: Vec<(SyncPath, Option<Value>)>,
    first_sync_choice: Option<FirstSyncChoice>,
}

struct SyncCycle {
    engine: WeakEntity<SettingsSyncEngine>,
    storage: StateStore,
    server: Arc<dyn SettingsSyncServer>,
    strategy: Arc<dyn SyncStrategy>,
    document_kind: &'static str,
    document_path: PathBuf,
    state: SyncState,
    state_before_sync: SyncState,
    text_before_sync: Option<String>,
    generation: u64,
    account_id: u32,
}

impl SyncCycle {
    async fn start(
        engine: &WeakEntity<SettingsSyncEngine>,
        cx: &mut AsyncApp,
        generation: u64,
        account_id: u32,
    ) -> CycleResult<Self> {
        let (storage, server, document_kind, document_path) =
            engine.read_with(cx, |engine, _| {
                (
                    engine.storage.clone(),
                    engine.server.clone(),
                    engine.document.kind,
                    engine.document.file_path.clone(),
                )
            })?;
        let strategy = SettingsSyncEngine::ensure_strategy(engine, cx).await?;
        let schema_epoch = strategy.schema_epoch();
        let (stored_state, text_before_sync, corrupt) = match storage.load().await? {
            LoadedStateFile::Present { state, text } => (state, Some(text), false),
            LoadedStateFile::Missing => (SyncState::default(), Some(String::new()), false),
            LoadedStateFile::Corrupt { text } => (SyncState::default(), text, true),
            LoadedStateFile::UpdateRequired => {
                return Err(CycleStop::Error(anyhow::Error::new(UpdateRequired)));
            }
        };
        let mut cycle = Self {
            engine: engine.clone(),
            storage,
            server,
            strategy,
            document_kind,
            document_path,
            state: stored_state.clone(),
            state_before_sync: stored_state,
            text_before_sync,
            generation,
            account_id,
        };
        if corrupt && cycle.may_proceed(cx)? {
            engine.update(cx, |engine, _| {
                if engine.state_generation == generation {
                    engine.state = None;
                }
            })?;
        }
        if cycle.state.user_id != Some(account_id) {
            if cycle.state.user_id.is_some() {
                log::info!("settings sync: signed into another account, starting over");
            }
            cycle.state = SyncState::for_account(account_id);
        }
        cycle.state.format_version = SYNC_STATE_FORMAT_VERSION;
        if !cycle.state.consented {
            return cycle.ask(cx, PendingDecision::Consent { account_id }).await;
        }
        ensure_supported_base_epoch(&cycle.state, schema_epoch)?;
        if cycle.state.pending_apply.is_some() {
            cycle.reconcile_pending_apply(cx).await?;
        }
        ensure_supported_base_epoch(&cycle.state, schema_epoch)?;
        Ok(cycle)
    }

    async fn reconcile_pending_apply(&mut self, cx: &mut AsyncApp) -> CycleResult {
        let Some(pending) = self.state.pending_apply.clone() else {
            return Ok(());
        };
        let same_group = self.state.group_id.as_deref() == Some(pending.group_id.as_str());
        let _guard = self.storage.lock(cx).await?;
        self.ensure_can_write_state(cx).await?;
        let initial_settings = if same_group {
            Some(load_optional_text(self.storage.fs.as_ref(), &self.document_path).await?)
        } else {
            None
        };
        #[cfg(test)]
        run_test_hook(&self.engine, cx, |hooks| {
            hooks.before_reconcile_pending_apply_persist.take()
        })
        .await;
        self.ensure_can_write_state(cx).await?;
        self.state.pending_apply = None;
        if let Some(settings_text) = initial_settings {
            let current_hash = sha256_hex(&settings_text);
            if current_hash == pending.target_settings_hash {
                log::info!(
                    "settings sync: recovered an applied settings change after interruption"
                );
                self.state.base = Some(pending.next_base);
                self.state.force_first_sync = false;
                self.state.retain_active_pending_pushes();
            } else if current_hash == pending.expected_settings_hash {
                log::info!("settings sync: discarding an unapplied pending settings change");
            } else {
                log::warn!(
                    "settings sync: settings file diverged after an interrupted apply, asking before merging"
                );
                self.state.base = None;
                if !self.state.pending_pushes.is_empty() {
                    self.state.pending_pushes.clear();
                    self.state.require_server_bump = true;
                }
            }
        } else {
            log::warn!("settings sync: discarding pending apply for another sync group");
        }
        let next_state = self.state.clone();
        self.persist_state_locked(cx, next_state).await?;
        Ok(())
    }

    async fn load_local_document(&self, cx: &mut AsyncApp) -> CycleResult<LocalDocument> {
        let text = self.storage.fs.load(&self.document_path).await;
        self.engine.update(cx, |engine, _| match &text {
            Ok(text) => {
                engine.see_text(text);
            }
            Err(_) => engine.last_seen_text = None,
        })?;
        let text = text.context("reading the settings file")?;
        let doc = parse_local_document(&text).context(InvalidLocalDocument)?;
        let enabled_in_file = doc
            .get(SETTINGS_SYNC_KEY)
            .and_then(|sync| sync.get(SETTINGS_SYNC_ENABLED_KEY))
            == Some(&Value::Bool(true));
        if !enabled_in_file {
            return Err(CycleStop::Abandoned);
        }
        let migration_required = cx
            .background_spawn({
                let strategy = self.strategy.clone();
                let text = text.clone();
                async move { strategy.migrate(&text) }
            })
            .await
            .context("checking the settings file for deprecated settings")?
            .is_some();
        if migration_required {
            return Err(CycleStop::Error(anyhow::Error::new(MigrationRequired)));
        }
        if let Some(problem) =
            invalid_exclusion_list(&doc).or_else(|| self.strategy.partial_exclusion(&doc))
        {
            return Err(CycleStop::Error(anyhow::anyhow!(
                "{problem}, not syncing until it is fixed"
            )));
        }
        let full = Arc::new(self.strategy.flatten(&doc));
        Ok(LocalDocument { text, doc, full })
    }

    async fn sync_with_remote(
        &mut self,
        local: &LocalDocument,
        cx: &mut AsyncApp,
    ) -> CycleResult<CycleOutcome> {
        let mut attempts = 0;
        loop {
            self.state.retain_active_pending_pushes();
            let check_version = self
                .state
                .pending_pushes
                .iter()
                .map(|pending| pending.expected_version)
                .min();
            let GetSyncedSettingsResponse {
                group_id,
                device_id,
                synced_settings: remote,
                checked_version,
            } = self
                .server
                .fetch(self.account_id, self.document_kind, check_version)
                .await
                .context("fetching synced settings")?;
            self.ensure_may_proceed(cx)?;
            self.state
                .retain_active_pending_pushes_for(group_id.as_deref());
            if self
                .resolve_checked_pending_pushes(check_version, checked_version, cx)
                .await?
            {
                continue;
            }
            let group_id = self
                .reconcile_membership(group_id, device_id, remote.is_some(), cx)
                .await?;
            let merged = self.prepare_and_merge(&group_id, remote, local, cx).await?;
            if merged.remote_matches
                && let Some(current_remote) = &merged.remote
            {
                if self.state.pending_pushes.len() >= MAX_PENDING_PUSHES {
                    log::warn!(
                        "settings sync: too many unresolved prior pushes, pausing settings sync"
                    );
                    return Err(CycleStop::Error(anyhow::Error::new(
                        PendingPushLimitReached,
                    )));
                }
                let new_base = SyncBase {
                    server_version: current_remote.version,
                    schema_epoch: current_remote.schema_epoch,
                    doc: current_remote.doc.clone(),
                };
                return Ok(CycleOutcome {
                    group_id,
                    merged,
                    new_base,
                    pushed_base: None,
                });
            }
            if let Some(outcome) = self
                .try_push_merged(group_id, local, merged, &mut attempts, cx)
                .await?
            {
                return Ok(outcome);
            }
        }
    }

    async fn resolve_checked_pending_pushes(
        &mut self,
        check_version: Option<u64>,
        checked_version: Option<CheckedVersionStatus>,
        cx: &mut AsyncApp,
    ) -> CycleResult<bool> {
        let Some(checked_expected_version) = check_version else {
            return Ok(false);
        };
        if !self
            .state
            .pending_pushes
            .iter()
            .any(|pending| pending.expected_version == checked_expected_version)
        {
            return Ok(false);
        }
        match checked_version {
            Some(CheckedVersionStatus::NotReached) => return Ok(false),
            Some(CheckedVersionStatus::Found { operation_id }) => {
                if let Some(matched) = operation_id.as_deref().and_then(|operation_id| {
                    self.state.pending_pushes.iter().find(|pending| {
                        pending.expected_version == checked_expected_version
                            && pending.operation_id == operation_id
                    })
                }) {
                    log::info!("settings sync: the cloud holds a push that got no answer");
                    self.state.base = Some(matched.base.clone());
                    self.state.force_first_sync = false;
                    self.state.require_server_bump = false;
                }
                self.state
                    .pending_pushes
                    .retain(|pending| pending.expected_version > checked_expected_version);
            }
            Some(CheckedVersionStatus::Pruned) | None => {
                log::warn!(
                    "settings sync: could not verify whether a prior push committed, asking before merging"
                );
                self.state.base = None;
                let mut dropped_higher_pending = false;
                self.state.pending_pushes.retain(|pending| {
                    let keep = pending.expected_version > checked_expected_version
                        && pending.base.server_version == pending.expected_version;
                    if !keep && pending.expected_version > checked_expected_version {
                        dropped_higher_pending = true;
                    }
                    keep
                });
                if dropped_higher_pending {
                    self.state.require_server_bump = true;
                }
            }
        }
        self.store(cx).await?;
        Ok(!self.state.pending_pushes.is_empty())
    }

    async fn reconcile_membership(
        &mut self,
        group_id: Option<String>,
        device_id: Option<String>,
        has_remote: bool,
        cx: &mut AsyncApp,
    ) -> CycleResult<String> {
        let device_id = device_id.filter(|id| !id.is_empty());
        let group_changed =
            self.state.group_id.is_some() && group_id.is_some() && self.state.group_id != group_id;
        let device_changed = self.state.device_id.is_some()
            && device_id.is_some()
            && self.state.device_id != device_id;
        let cloud_copy_lost = group_changed
            || device_changed
            || (self.state.base.is_some() && (group_id.is_none() || !has_remote));
        self.state.group_id.clone_from(&group_id);
        if group_id.is_none() || group_changed || device_id.is_some() {
            self.state.device_id.clone_from(&device_id);
        }
        if cloud_copy_lost {
            log::warn!(
                "settings sync: this device left its sync group or the cloud copy was erased, asking before syncing again"
            );
            self.state.clear_sync_progress();
            self.state.consented = false;
            self.store(cx).await?;
            self.ensure_may_proceed(cx)?;
            let account_id = self.account_id;
            self.engine.update(cx, |engine, cx| {
                engine.clear_group_runtime_state(Some(account_id));
                engine.set_pending_decision(Some(PendingDecision::Consent { account_id }), cx);
            })?;
            return Err(CycleStop::Completed);
        }
        let Some(group_id) = group_id else {
            let hosts = self
                .server
                .list_hosts(self.account_id)
                .await
                .context("listing settings sync devices")?;
            return self
                .ask(
                    cx,
                    PendingDecision::JoinGroup {
                        account_id: self.account_id,
                        hosts,
                    },
                )
                .await;
        };
        Ok(group_id)
    }

    async fn prepare_and_merge(
        &mut self,
        group_id: &str,
        remote: Option<SyncedSettings>,
        local: &LocalDocument,
        cx: &mut AsyncApp,
    ) -> CycleResult<MergedSync> {
        let schema_epoch = self.strategy.schema_epoch();
        if let Some(remote) = &remote {
            if remote.schema_epoch > schema_epoch {
                self.store_result(cx).await?;
                return Err(CycleStop::Error(anyhow::Error::new(UpdateRequired)));
            }
            validate_remote_doc(&remote.doc, None)?;
        }
        let remote_migrated = remote
            .as_ref()
            .is_some_and(|remote| remote.schema_epoch < schema_epoch);
        let (remote, pre_migration_excluded_removals) = match remote {
            Some(remote) if remote_migrated => {
                let mut exclusions = self.strategy.built_in_exclusions();
                if let Some(list) = merged_exclusion_list_from_docs(
                    self.state.base.as_ref().map(|base| &base.doc),
                    &local.doc,
                    Some(&remote.doc),
                ) {
                    exclusions.extend_from_list(&list);
                }
                let (remote, removals) =
                    migrate_remote(&self.strategy, remote, &exclusions, cx).await?;
                (Some(remote), removals)
            }
            remote => (remote, Vec::new()),
        };
        let remote_had_excluded = !pre_migration_excluded_removals.is_empty();
        if let Some(remote) = &remote {
            validate_remote_doc(&remote.doc, Some(self.strategy.as_ref()))?;
        }
        let remote_full = remote
            .as_ref()
            .map(|remote| self.strategy.flatten(&remote.doc))
            .unwrap_or_default();
        let base_full = match &self.state.base {
            Some(base) if base.schema_epoch < schema_epoch => {
                let migrated = cx
                    .background_spawn({
                        let strategy = self.strategy.clone();
                        let doc = base.doc.clone();
                        async move { strategy.migrate_doc(&doc) }
                    })
                    .await
                    .context("migrating a synced settings document")?;
                Some(self.strategy.flatten(&migrated))
            }
            Some(base) => Some(self.strategy.flatten(&base.doc)),
            None => None,
        };
        let base_server_version = self.state.base.as_ref().map(|base| base.server_version);
        let (remote, remote_full, views) = cx
            .background_spawn({
                let strategy = self.strategy.clone();
                let local_full = local.full.clone();
                async move {
                    let views = cycle_views(
                        strategy.as_ref(),
                        base_full.as_ref(),
                        base_server_version,
                        &local_full,
                        &remote_full,
                        remote.as_ref(),
                        remote_migrated,
                    );
                    (remote, remote_full, views)
                }
            })
            .await;
        let remote_excluded_removals = deduplicate_ancestor_paths(
            pre_migration_excluded_removals
                .into_iter()
                .chain(views.exclusions.excluded_paths(&remote_full))
                .collect::<BTreeSet<_>>(),
        );
        let needs_first_sync_choice = self.state.force_first_sync
            || !remote_excluded_removals.is_empty()
            || match &remote {
                Some(_) => views.local != views.remote,
                None => !views.local.is_empty(),
            };
        let (mut merge, first_sync_choice) = match (&views.base, &remote) {
            (Some(base_paths), _) => (
                self.strategy
                    .merge(base_paths, &views.local, &local.full, &views.remote),
                None,
            ),
            (None, remote) if needs_first_sync_choice => {
                let preview = FirstSyncPreview {
                    account_id: self.account_id,
                    group_id: group_id.to_owned(),
                    remote_version: remote.as_ref().map(|remote| remote.version),
                    local: views.local.clone(),
                    remote: views.remote.clone(),
                    remote_excluded_removals,
                };
                let choice = self.engine.update(cx, |engine, _| {
                    let approved = engine.approved_first_sync.as_ref()?;
                    (approved.preview == preview).then_some(approved.choice)
                })?;
                let Some(choice) = choice else {
                    self.engine
                        .update(cx, |engine, _| engine.approved_first_sync = None)?;
                    return self.ask(cx, PendingDecision::FirstSync(preview)).await;
                };
                (
                    preview.apply_choice(choice, Some(self.strategy.as_ref())),
                    Some(choice),
                )
            }
            (None, _) => (
                self.strategy
                    .merge(&PathMap::new(), &views.local, &local.full, &views.remote),
                None,
            ),
        };
        self.engine
            .update(cx, |engine, cx| engine.set_pending_decision(None, cx))?;
        let (target, exclusion_protections) = views
            .exclusions
            .restore_protecting_exclusions(&local.full, &mut merge.merged);
        let remote_matches = remote.is_some()
            && !remote_had_excluded
            && !self.state.require_server_bump
            && remote_full == merge.merged;
        Ok(MergedSync {
            remote,
            remote_matches,
            views,
            merge,
            target,
            exclusion_protections,
            first_sync_choice,
        })
    }

    async fn try_push_merged(
        &mut self,
        group_id: String,
        local: &LocalDocument,
        merged: MergedSync,
        attempts: &mut usize,
        cx: &mut AsyncApp,
    ) -> CycleResult<Option<CycleOutcome>> {
        let pointers = merged.views.exclusions.pointers();
        if pointers.len() > MAX_EXCLUSIONS {
            return Err(CycleStop::Error(anyhow::anyhow!(
                "the settings exclude {} paths from the sync, the built-in ones included, and the cloud accepts {MAX_EXCLUSIONS}; not uploading until some are removed",
                pointers.len()
            )));
        }
        let exclusion_bytes = pointers.iter().map(String::len).sum::<usize>();
        if exclusion_bytes > MAX_EXCLUSION_BYTES {
            return Err(CycleStop::Error(anyhow::anyhow!(
                "the settings exclusions total {exclusion_bytes} bytes, the built-in ones included, and the cloud accepts {MAX_EXCLUSION_BYTES}; not uploading until some are shortened or removed"
            )));
        }
        if !self.inputs_unchanged(cx, &local.text).await? {
            log::info!("settings sync: inputs changed mid-cycle, skipping the push");
            self.reschedule(cx)?;
            return Err(CycleStop::Abandoned);
        }
        let expected_device_id = self
            .state
            .device_id
            .clone()
            .filter(|id| !id.is_empty())
            .context("the cloud did not return a device id for this device")?;
        let schema_epoch = self.strategy.schema_epoch();
        let doc = self.strategy.unflatten(&merged.merge.merged);
        let expected_version = merged
            .remote
            .as_ref()
            .map_or(1, |remote| remote.version + 1);
        let empty_base = PathMap::new();
        let rebase_base = match merged.views.base.as_ref() {
            Some(base_paths) => base_paths,
            None if merged.first_sync_choice == Some(FirstSyncChoice::ReplaceLocal) => {
                &merged.views.local
            }
            None => &empty_base,
        };
        let rebased = base_after_push(rebase_base, &merged.views.local, &merged.merge.merged);
        let rebased_version = if rebased == merged.merge.merged {
            expected_version
        } else {
            self.state
                .base
                .as_ref()
                .map_or(0, |base| base.server_version)
        };
        let pushed_base = SyncBase {
            server_version: rebased_version,
            schema_epoch,
            doc: self.strategy.unflatten(&rebased),
        };
        let (operation_id, reused_pending_push) = self
            .store_pending_push(cx, &local.text, &group_id, expected_version, &pushed_base)
            .await?;
        #[cfg(test)]
        run_test_hook(&self.engine, cx, |hooks| {
            hooks.after_pending_push_persist.take()
        })
        .await;
        if !self.inputs_unchanged(cx, &local.text).await? {
            log::info!("settings sync: inputs changed before push, skipping the push");
            self.best_effort_remove_pending_push(cx, &operation_id, reused_pending_push, "unsent")
                .await;
            if self.may_proceed(cx)? {
                self.reschedule(cx)?;
            }
            return Err(CycleStop::Abandoned);
        }
        let push_result = match self
            .server
            .push(
                self.account_id,
                UpdateSyncedSettingsBody {
                    kind: self.document_kind.to_string(),
                    base_version: merged.remote.as_ref().map(|remote| remote.version),
                    schema_epoch,
                    doc: doc.clone(),
                    expected_group_id: group_id.clone(),
                    expected_device_id,
                    exclusions: pointers,
                    operation_id: operation_id.clone(),
                },
            )
            .await
        {
            Ok(result) => result,
            Err(error) => {
                if is_definitive_non_commit_error(&error) {
                    self.best_effort_remove_pending_push(
                        cx,
                        &operation_id,
                        reused_pending_push,
                        "rejected",
                    )
                    .await;
                }
                return Err(CycleStop::Error(error.context("pushing synced settings")));
            }
        };

        if let UpdateSyncedSettingsResult::Written(UpdateSyncedSettingsResponse { version }) =
            push_result
        {
            self.state
                .pending_pushes
                .retain(|pending| pending.expected_version > version);
            let pushed_base = SyncBase {
                server_version: if rebased == merged.merge.merged {
                    version
                } else {
                    rebased_version
                },
                ..pushed_base
            };
            return Ok(Some(CycleOutcome {
                group_id,
                merged,
                new_base: SyncBase {
                    server_version: version,
                    schema_epoch,
                    doc,
                },
                pushed_base: Some(pushed_base),
            }));
        }
        if !reused_pending_push {
            self.remove_pending_push(cx, &operation_id).await?;
        }
        match push_result {
            UpdateSyncedSettingsResult::Conflict => {
                wait_before_next_attempt(attempts, cx).await?;
                Ok(None)
            }
            UpdateSyncedSettingsResult::HostNotRegistered
            | UpdateSyncedSettingsResult::GroupChanged => {
                let message = if push_result == UpdateSyncedSettingsResult::GroupChanged {
                    "settings sync: this device moved to another sync group, restarting"
                } else {
                    "settings sync: this device left its sync group, restarting"
                };
                log::info!("{message}");
                self.reschedule(cx)?;
                Err(CycleStop::Abandoned)
            }
            UpdateSyncedSettingsResult::Busy => {
                log::info!(
                    "settings sync: another change of the account is in progress, rescheduling"
                );
                cx.background_executor().timer(push_retry_jitter()).await;
                self.reschedule(cx)?;
                Err(CycleStop::Abandoned)
            }
            UpdateSyncedSettingsResult::Written(_) => unreachable!(),
        }
    }

    async fn build_conflicts(&self, merged: &MergedSync, local_full: &PathMap) -> Vec<Conflict> {
        let kept_remote_paths = merged
            .merge
            .conflicts
            .iter()
            .filter(|path| {
                merged.views.local.get(*path) != merged.merge.merged.get(*path)
                    && !merged
                        .exclusion_protections
                        .iter()
                        .any(|(protected_path, _)| path.starts_with(protected_path))
            })
            .cloned()
            .collect::<Vec<_>>();
        let mut host_labels = BTreeMap::new();
        if !kept_remote_paths.is_empty() || !merged.exclusion_protections.is_empty() {
            match self.server.list_hosts(self.account_id).await {
                Ok(hosts) => {
                    host_labels.extend(hosts.into_iter().map(|host| (host.system_id, host.label)))
                }
                Err(error) => {
                    log::warn!("settings sync: could not name the devices of a conflict: {error:#}")
                }
            }
            if let Some(this_system_id) = self.server.system_id() {
                host_labels.remove(&this_system_id);
            }
        }
        let changed_by = |path: &SyncPath| {
            merged
                .remote
                .as_ref()
                .and_then(|remote| host_labels.get(conflict_author(remote, path)).cloned())
        };
        let mut conflicts = kept_remote_paths
            .into_iter()
            .map(|path| Conflict {
                local: merged.views.local.get(&path).cloned(),
                local_unredacted: local_full.get(&path).cloned(),
                remote: value_under(&merged.merge.merged, &path),
                changed_by: changed_by(&path),
                resolution: ConflictResolution::KeptRemote,
                path,
            })
            .collect::<Vec<_>>();
        conflicts.extend(
            merged
                .exclusion_protections
                .iter()
                .map(|(path, remote_value)| Conflict {
                    local: value_under(&merged.merge.merged, path),
                    local_unredacted: value_under(local_full, path),
                    remote: remote_value.clone(),
                    changed_by: changed_by(path),
                    resolution: ConflictResolution::KeptLocalForExclusions,
                    path: path.clone(),
                }),
        );
        conflicts.sort_by(|left, right| left.path.cmp(&right.path));
        conflicts
    }

    async fn apply_and_finish(
        &mut self,
        local: LocalDocument,
        outcome: CycleOutcome,
        cx: &mut AsyncApp,
    ) -> Result<CycleEnd> {
        let conflicts = self.build_conflicts(&outcome.merged, &local.full).await;
        let CycleOutcome {
            group_id,
            merged:
                MergedSync {
                    views,
                    merge,
                    target,
                    ..
                },
            new_base,
            pushed_base,
        } = outcome;
        let pushed = pushed_base.is_some();
        let merged = merge.merged;
        let (synced_view, new_text) = cx
            .background_spawn({
                let strategy = self.strategy.clone();
                let local_text = local.text.clone();
                let local_full = local.full.clone();
                let merged = merged.clone();
                async move {
                    let new_text = if target == *local_full {
                        Ok(local_text)
                    } else {
                        strategy.apply(&local_text, &local_full, &target)
                    };
                    (
                        views.exclusions.local_view(&target, merged.keys()),
                        new_text,
                    )
                }
            })
            .await;
        let applied_base = if synced_view == merged {
            new_base
        } else {
            SyncBase {
                schema_epoch: self.strategy.schema_epoch(),
                doc: self.strategy.unflatten(&synced_view),
                ..new_base
            }
        };
        let inputs_unchanged = self.inputs_unchanged(cx, &local.text).await?;
        let mut applied = false;
        let mut paused = false;
        let mut state_persisted = None;
        let mut check_pushed_on_disk = None;
        match new_text {
            Ok(new_text) if inputs_unchanged && new_text == local.text => applied = true,
            Ok(new_text) if inputs_unchanged => {
                let mut staged_base_state = self.state.clone();
                if let Some(pushed_base) = &pushed_base {
                    staged_base_state.base = Some(pushed_base.clone());
                    staged_base_state.force_first_sync = false;
                    staged_base_state.require_server_bump = false;
                }
                let (generation, account_id) = (self.generation, self.account_id);
                let request = LocalApplyRequest {
                    document_path: self.document_path.clone(),
                    expected_settings_text: local.text,
                    new_settings_text: new_text.clone(),
                    account_id,
                    group_id: group_id.clone(),
                    commit: Some(LocalApplyCommit {
                        expected_state_text: self.text_before_sync.clone(),
                        staged_base_state,
                        next_base: applied_base.clone(),
                    }),
                };
                match SettingsSyncEngine::apply_local_document(
                    &self.engine,
                    cx,
                    request,
                    move |engine, cx| engine.cycle_may_proceed(generation, account_id, cx),
                )
                .await?
                {
                    LocalApplyOutcome::Committed => {
                        applied = true;
                        state_persisted = Some(Ok(CycleEnd::Completed));
                    }
                    LocalApplyOutcome::CommitFailed(error) => {
                        applied = true;
                        state_persisted = Some(Err(error));
                    }
                    LocalApplyOutcome::StateChangedAfterWrite => {
                        applied = true;
                        state_persisted = Some(self.abandon_for_external_state_change(cx));
                    }
                    LocalApplyOutcome::Failed(error) => state_persisted = Some(Err(error)),
                    LocalApplyOutcome::Aborted { rolled_back } => {
                        if let Some((rolled_back_state, rolled_back_text)) = rolled_back {
                            self.state_before_sync = rolled_back_state;
                            self.text_before_sync = Some(rolled_back_text);
                        }
                        check_pushed_on_disk = Some(new_text);
                    }
                }
            }
            Ok(new_text) => check_pushed_on_disk = Some(new_text),
            Err(error) if inputs_unchanged => {
                log::error!("settings sync: pausing, could not apply synced settings: {error:#}");
                self.engine.update(cx, |engine, cx| {
                    engine.pause(PauseReason::UnverifiableApply, cx)
                })?;
                paused = true;
            }
            Err(_) => {
                log::info!("settings sync: inputs changed mid-cycle, skipping the apply");
                self.reschedule(cx)?;
            }
        }
        if let Some(new_text) = check_pushed_on_disk {
            if pushed
                && file_matches(self.storage.fs.as_ref(), &self.document_path, &new_text).await
            {
                applied = true;
            } else {
                log::info!(
                    "settings sync: settings file or sync state changed mid-cycle, rescheduling"
                );
                self.reschedule(cx)?;
            }
        }

        let stored = match state_persisted {
            Some(stored) => stored,
            None => {
                if let Some(next_base) = applied.then_some(applied_base).or(pushed_base) {
                    self.state.base = Some(next_base);
                    self.state.force_first_sync = false;
                    if pushed {
                        self.state.require_server_bump = false;
                    }
                }
                self.state.pending_apply = None;
                self.store_result(cx).await
            }
        };
        if !applied && !pushed {
            return if paused {
                stored
            } else {
                stored.map(|_| CycleEnd::Abandoned)
            };
        }
        let cycle_completed = stored.as_ref().ok() == Some(&CycleEnd::Completed);
        let (generation, account_id) = (self.generation, self.account_id);
        self.engine.update(cx, |engine, cx| {
            if engine.state_generation == generation {
                engine.record_cycle_outcome(
                    account_id,
                    group_id,
                    applied,
                    cycle_completed,
                    &merged,
                    conflicts,
                    cx,
                );
            }
        })?;
        stored
    }

    fn may_proceed(&self, cx: &AsyncApp) -> Result<bool> {
        self.engine.read_with(cx, |engine, cx| {
            engine.cycle_may_proceed(self.generation, self.account_id, cx)
        })
    }

    fn ensure_may_proceed(&self, cx: &AsyncApp) -> CycleResult {
        if !self.may_proceed(cx)? {
            return Err(CycleStop::Abandoned);
        }
        Ok(())
    }

    async fn inputs_unchanged(&self, cx: &AsyncApp, local_text: &str) -> Result<bool> {
        let settings_unchanged =
            file_matches(self.storage.fs.as_ref(), &self.document_path, local_text).await;
        let state_unchanged = self
            .storage
            .read_text()
            .await
            .is_ok_and(|text_on_disk| text_on_disk == self.text_before_sync);
        Ok(settings_unchanged && state_unchanged && self.may_proceed(cx)?)
    }

    fn reschedule(&self, cx: &mut AsyncApp) -> Result<()> {
        self.engine.update(cx, |engine, _| engine.schedule_sync())
    }

    fn abandon_for_external_state_change(&self, cx: &mut AsyncApp) -> Result<CycleEnd> {
        log::info!(
            "settings sync: another Zed process changed the sync state mid-cycle, rescheduling"
        );
        self.reschedule(cx)?;
        Ok(CycleEnd::Abandoned)
    }

    async fn state_unchanged_or_reschedule(&self, cx: &mut AsyncApp) -> Result<bool> {
        if self.storage.read_text().await? != self.text_before_sync {
            self.abandon_for_external_state_change(cx)?;
            return Ok(false);
        }
        Ok(true)
    }

    async fn ensure_can_write_state(&self, cx: &mut AsyncApp) -> CycleResult {
        self.ensure_may_proceed(cx)?;
        if !self.state_unchanged_or_reschedule(cx).await? {
            return Err(CycleStop::Abandoned);
        }
        Ok(())
    }

    async fn persist_state_locked(
        &mut self,
        cx: &mut AsyncApp,
        next_state: SyncState,
    ) -> Result<()> {
        let written_text = if next_state == self.state_before_sync {
            None
        } else {
            Some(self.storage.write_locked(&next_state).await?)
        };
        let generation = self.generation;
        self.engine.update(cx, |engine, _| {
            if engine.state_generation == generation {
                engine.state = Some(next_state.clone());
            }
        })?;
        self.state = next_state.clone();
        self.state_before_sync = next_state;
        if let Some(written_text) = written_text {
            self.text_before_sync = Some(written_text);
        }
        Ok(())
    }

    async fn ask<T>(&mut self, cx: &mut AsyncApp, decision: PendingDecision) -> CycleResult<T> {
        self.store(cx).await?;
        self.ensure_may_proceed(cx)?;
        self.engine.update(cx, |engine, cx| {
            engine.set_pending_decision(Some(decision), cx)
        })?;
        Err(CycleStop::Completed)
    }

    async fn store(&mut self, cx: &mut AsyncApp) -> CycleResult {
        match self.store_result(cx).await? {
            CycleEnd::Completed => Ok(()),
            CycleEnd::Abandoned => Err(CycleStop::Abandoned),
        }
    }

    async fn store_result(&mut self, cx: &mut AsyncApp) -> Result<CycleEnd> {
        let _guard = self.storage.lock(cx).await?;
        let generation_matches = self
            .engine
            .read_with(cx, |engine, _| engine.state_generation == self.generation)?;
        if !generation_matches || !self.state_unchanged_or_reschedule(cx).await? {
            return Ok(CycleEnd::Abandoned);
        }
        let next_state = self.state.clone();
        self.persist_state_locked(cx, next_state).await?;
        Ok(CycleEnd::Completed)
    }

    async fn store_pending_push(
        &mut self,
        cx: &mut AsyncApp,
        local_text: &str,
        group_id: &str,
        expected_version: u64,
        base: &SyncBase,
    ) -> CycleResult<(String, bool)> {
        let _guard = self.storage.lock(cx).await?;
        self.ensure_may_proceed(cx)?;
        if !file_matches(self.storage.fs.as_ref(), &self.document_path, local_text).await {
            log::info!("settings sync: inputs changed mid-cycle, skipping the push");
            self.reschedule(cx)?;
            return Err(CycleStop::Abandoned);
        }
        if !self.state_unchanged_or_reschedule(cx).await? {
            return Err(CycleStop::Abandoned);
        }
        let mut candidate = self.state.clone();
        candidate.format_version = SYNC_STATE_FORMAT_VERSION;
        candidate.retain_active_pending_pushes();
        let (operation_id, reused) = if let Some(existing) =
            candidate.pending_pushes.iter_mut().find(|existing| {
                existing.group_id == group_id
                    && existing.expected_version == expected_version
                    && existing.base == *base
            }) {
            existing.reused = true;
            (existing.operation_id.clone(), true)
        } else {
            if candidate.pending_pushes.len() >= MAX_PENDING_PUSHES {
                log::warn!(
                    "settings sync: too many unresolved prior pushes, pausing settings sync"
                );
                return Err(CycleStop::Error(anyhow::Error::new(
                    PendingPushLimitReached,
                )));
            }
            let operation_id = Uuid::new_v4().to_string();
            candidate.pending_pushes.push(PendingPush {
                operation_id: operation_id.clone(),
                group_id: group_id.to_owned(),
                expected_version,
                base: base.clone(),
                reused: false,
            });
            (operation_id, false)
        };
        self.persist_state_locked(cx, candidate).await?;
        Ok((operation_id, reused))
    }

    async fn best_effort_remove_pending_push(
        &mut self,
        cx: &mut AsyncApp,
        operation_id: &str,
        reused: bool,
        kind: &str,
    ) {
        if !reused
            && let Err(CycleStop::Error(error)) = self.remove_pending_push(cx, operation_id).await
        {
            log::warn!("settings sync: failed to remove {kind} pending push: {error:#}");
        }
    }

    async fn remove_pending_push(&mut self, cx: &mut AsyncApp, operation_id: &str) -> CycleResult {
        let _guard = self.storage.lock(cx).await?;
        let (mut disk_state, disk_text) = match self.storage.load().await? {
            LoadedStateFile::Present { state, text } => (state, text),
            LoadedStateFile::Missing | LoadedStateFile::Corrupt { .. } => {
                self.ensure_may_proceed(cx)?;
                self.abandon_for_external_state_change(cx)?;
                return Err(CycleStop::Abandoned);
            }
            LoadedStateFile::UpdateRequired => {
                self.ensure_may_proceed(cx)?;
                return Err(CycleStop::Error(anyhow::Error::new(UpdateRequired)));
            }
        };
        let len_before = disk_state.pending_pushes.len();
        disk_state
            .pending_pushes
            .retain(|pending| pending.operation_id != operation_id || pending.reused);
        let persisted_text = if disk_state.pending_pushes.len() == len_before {
            disk_text
        } else {
            disk_state.format_version = SYNC_STATE_FORMAT_VERSION;
            self.storage.write_locked(&disk_state).await?
        };
        let same_context = disk_state.same_context(&self.state);
        let (generation, account_id) = (self.generation, self.account_id);
        let may_proceed = self.engine.update(cx, |engine, cx| {
            if engine.state_generation == generation && same_context {
                engine.state = Some(disk_state.clone());
            } else if let Some(in_memory) = &mut engine.state {
                in_memory
                    .pending_pushes
                    .retain(|pending| pending.operation_id != operation_id || pending.reused);
            }
            engine.cycle_may_proceed(generation, account_id, cx)
        })?;
        if !may_proceed {
            return Err(CycleStop::Abandoned);
        }
        if !same_context {
            self.abandon_for_external_state_change(cx)?;
            return Err(CycleStop::Abandoned);
        }
        self.state_before_sync = disk_state.clone();
        self.text_before_sync = Some(persisted_text);
        self.state = disk_state;
        Ok(())
    }
}

struct ApprovedFirstSync {
    preview: FirstSyncPreview,
    choice: FirstSyncChoice,
}

impl SyncState {
    fn for_account(account_id: u32) -> Self {
        Self {
            format_version: SYNC_STATE_FORMAT_VERSION,
            user_id: Some(account_id),
            ..Self::default()
        }
    }

    fn clear_sync_progress(&mut self) {
        self.base = None;
        self.pending_pushes.clear();
        self.pending_apply = None;
        self.force_first_sync = false;
        self.require_server_bump = false;
    }

    fn same_context(&self, other: &Self) -> bool {
        self.user_id == other.user_id
            && self.consented == other.consented
            && self.group_id == other.group_id
            && self.device_id == other.device_id
            && self.base == other.base
            && self.pending_apply == other.pending_apply
            && self.force_first_sync == other.force_first_sync
            && self.require_server_bump == other.require_server_bump
    }

    fn retain_active_pending_pushes(&mut self) {
        let group_id = self.group_id.clone();
        self.retain_active_pending_pushes_for(group_id.as_deref());
    }

    fn retain_active_pending_pushes_for(&mut self, group_id: Option<&str>) {
        let base_version = self.base.as_ref().map(|base| base.server_version);
        self.pending_pushes.retain(|pending| {
            pending.expected_version > 0
                && group_id == Some(pending.group_id.as_str())
                && base_version.is_none_or(|version| version < pending.expected_version)
        });
    }
}

#[derive(Deserialize)]
struct SyncStateVersionEnvelope {
    format_version: Option<u64>,
}

struct CycleOutcome {
    group_id: String,
    merged: MergedSync,
    new_base: SyncBase,
    pushed_base: Option<SyncBase>,
}

struct CycleViews {
    exclusions: ExclusionSet,
    local: PathMap,
    remote: PathMap,
    base: Option<PathMap>,
}

fn is_not_found(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|error| error.kind() == io::ErrorKind::NotFound)
}

async fn file_matches(fs: &dyn Fs, path: &Path, expected: &str) -> bool {
    fs.load(path).await.is_ok_and(|text| text == expected)
}

#[cfg(test)]
type TestHook = Box<dyn FnOnce() -> LocalBoxFuture<'static, ()>>;

#[cfg(test)]
#[derive(Default)]
struct TestHooks {
    after_pending_apply_stage: Option<TestHook>,
    before_apply_write: Option<TestHook>,
    after_pending_push_persist: Option<TestHook>,
    before_reconcile_pending_apply_persist: Option<TestHook>,
}

#[cfg(test)]
async fn run_test_hook(
    engine: &WeakEntity<SettingsSyncEngine>,
    cx: &mut AsyncApp,
    take: impl FnOnce(&mut TestHooks) -> Option<TestHook>,
) {
    if let Some(hook) = engine
        .update(cx, |engine, _| take(&mut engine.test_hooks))
        .ok()
        .flatten()
    {
        hook().await;
    }
}

#[derive(Clone)]
struct StateStore {
    fs: Arc<dyn Fs>,
    path: PathBuf,
    write_lock: Arc<Mutex<()>>,
}

impl StateStore {
    fn new(fs: Arc<dyn Fs>, path: PathBuf) -> Self {
        Self {
            fs,
            path,
            write_lock: Arc::default(),
        }
    }

    async fn read_text(&self) -> Result<Option<String>> {
        match self.fs.load_bytes(&self.path).await {
            Ok(bytes) => Ok(String::from_utf8(bytes).ok()),
            Err(error) if is_not_found(&error) => Ok(Some(String::new())),
            Err(error) => Err(error).context("reading the settings sync state file"),
        }
    }

    async fn load(&self) -> Result<LoadedStateFile> {
        let Some(text) = self.read_text().await? else {
            log::warn!("settings sync: the state file is not valid UTF-8, starting fresh");
            return Ok(LoadedStateFile::Corrupt { text: None });
        };
        if text.is_empty() {
            return Ok(LoadedStateFile::Missing);
        }
        if let Ok(SyncStateVersionEnvelope {
            format_version: Some(version),
        }) = serde_json::from_str::<SyncStateVersionEnvelope>(&text)
        {
            if version > SYNC_STATE_FORMAT_VERSION {
                log::warn!("settings sync: state file has a newer format ({version}), not syncing");
                return Ok(LoadedStateFile::UpdateRequired);
            }
            if version == 0 {
                log::warn!(
                    "settings sync: state file has invalid format version 0, starting fresh"
                );
                return Ok(LoadedStateFile::Corrupt { text: Some(text) });
            }
        }
        match serde_json::from_str::<SyncState>(&text) {
            Ok(state) => Ok(LoadedStateFile::Present { state, text }),
            Err(error) => {
                log::warn!("settings sync: failed to parse state file, starting fresh: {error:#}");
                Ok(LoadedStateFile::Corrupt { text: Some(text) })
            }
        }
    }

    async fn lock(&self, cx: &AsyncApp) -> Result<StateWriteGuard> {
        let process_guard = self.write_lock.clone().lock_owned().await;
        let lock_path = self.path.with_file_name("write.lock");
        ensure_parent_dir(self.fs.as_ref(), &lock_path).await?;
        let mut lock_future = self
            .fs
            .lock_file(&lock_path, FileLockKind::Exclusive)
            .fuse();
        let mut timeout = cx
            .background_executor()
            .timer(STATE_WRITE_LOCK_TIMEOUT)
            .fuse();
        let file_lock = futures::select_biased! {
            lock = lock_future => lock.with_context(|| format!("locking {}", lock_path.display()))?,
            _ = timeout => anyhow::bail!("timed out waiting for the settings sync lock"),
        };
        Ok(StateWriteGuard {
            _file_lock: file_lock,
            _process_guard: process_guard,
        })
    }

    async fn write_locked(&self, state: &SyncState) -> Result<String> {
        async {
            ensure_parent_dir(self.fs.as_ref(), &self.path).await?;
            let text = serde_json::to_string_pretty(state)?;
            self.fs
                .atomic_write(self.path.clone(), text.clone())
                .await?;
            anyhow::Ok(text)
        }
        .await
        .context("persisting sync state")
    }

    async fn update_locked(
        &self,
        cx: &AsyncApp,
        mut update: impl FnMut(&mut SyncState) -> Result<bool>,
    ) -> Result<Option<SyncState>> {
        let _state_write_guard = self.lock(cx).await?;
        let mut state = match self.load().await? {
            LoadedStateFile::Present { state, .. } => state,
            LoadedStateFile::Missing | LoadedStateFile::Corrupt { .. } => SyncState::default(),
            LoadedStateFile::UpdateRequired => return Err(anyhow::Error::new(UpdateRequired)),
        };
        if !update(&mut state)? {
            return Ok(None);
        }
        state.format_version = SYNC_STATE_FORMAT_VERSION;
        self.write_locked(&state).await?;
        Ok(Some(state))
    }
}

struct StateWriteGuard {
    _file_lock: FileLock,
    _process_guard: OwnedMutexGuard<()>,
}

async fn ensure_parent_dir(fs: &dyn Fs, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs.create_dir(parent).await?;
    }
    Ok(())
}

async fn load_optional_text(fs: &dyn Fs, path: &Path) -> Result<String> {
    match fs.load(path).await {
        Ok(text) => Ok(text),
        Err(error) if is_not_found(&error) => Ok(String::new()),
        Err(error) => Err(error).context("reading the settings file"),
    }
}

fn base_after_push(base: &PathMap, local_view: &PathMap, uploaded: &PathMap) -> PathMap {
    let mut rebased = base.clone();
    rebased.retain(|path, _| local_view.contains_key(path) || uploaded.contains_key(path));
    rebased.extend(
        uploaded
            .iter()
            .filter(|(path, value)| local_view.get(*path) == Some(*value))
            .map(|(path, value)| (path.clone(), value.clone())),
    );
    rebased
}

async fn migrate_remote(
    strategy: &Arc<dyn SyncStrategy>,
    mut remote: SyncedSettings,
    exclusions: &ExclusionSet,
    cx: &AsyncApp,
) -> Result<(SyncedSettings, Vec<SyncPath>)> {
    let (excluded_removals, migrated_changed, migrated_doc) = cx
        .background_spawn({
            let strategy = strategy.clone();
            let doc = remote.doc.clone();
            let exclusions = exclusions.clone();
            async move {
                let raw_paths = strategy.flatten(&doc);
                let excluded_removals = exclusions.excluded_paths(&raw_paths);
                let stripped = strategy.strip_doc_for_migration(&doc, &exclusions);
                let migrated = strategy.migrate_doc(&stripped)?;
                let migrated_changed = migrated != stripped;
                anyhow::Ok((excluded_removals, migrated_changed, migrated))
            }
        })
        .await
        .context("migrating a synced settings document")?;
    if migrated_changed {
        remote.doc = migrated_doc;
        remote.schema_epoch = strategy.schema_epoch();
    }
    Ok((remote, excluded_removals))
}

async fn wait_before_next_attempt(attempts: &mut usize, cx: &AsyncApp) -> Result<()> {
    *attempts += 1;
    if *attempts >= MAX_PUSH_ATTEMPTS {
        return Err(anyhow::Error::new(RepeatedConflicts));
    }
    cx.background_executor()
        .timer(PUSH_RETRY_BACKOFF * *attempts as u32 + push_retry_jitter())
        .await;
    Ok(())
}

fn push_retry_jitter() -> Duration {
    Duration::from_millis(rand::rng().random_range(0..=PUSH_RETRY_MAX_JITTER_MILLIS))
}

fn is_transient_failure(error: &anyhow::Error) -> bool {
    match error.downcast_ref::<ClientApiError>() {
        Some(ClientApiError::ConnectionFailed { .. } | ClientApiError::InvalidResponse(_)) => true,
        Some(ClientApiError::ServerError { status, .. }) => {
            status.is_server_error()
                || *status == StatusCode::TOO_MANY_REQUESTS
                || *status == StatusCode::REQUEST_TIMEOUT
        }
        _ => false,
    }
}

fn is_definitive_non_commit_error(error: &anyhow::Error) -> bool {
    if error.is::<SyncNotImplementedError>() {
        return true;
    }
    match error.downcast_ref::<ClientApiError>() {
        Some(
            ClientApiError::Unauthorized
            | ClientApiError::NotSignedIn
            | ClientApiError::RequestBuildFailed(_),
        ) => true,
        Some(ClientApiError::ServerError { status, .. }) => {
            status.is_client_error() && *status != StatusCode::REQUEST_TIMEOUT
        }
        _ => false,
    }
}

fn conflict_author<'a>(remote: &'a SyncedSettings, path: &SyncPath) -> &'a str {
    let pointer = path.to_string();
    let prefix = format!("{pointer}/");
    let descendants = remote
        .provenance
        .range::<str, _>((Bound::Included(prefix.as_str()), Bound::Unbounded))
        .take_while(|(key, _)| key.starts_with(&prefix))
        .map(|(_, provenance)| provenance);
    let newest_at_or_below = remote
        .provenance
        .get(&pointer)
        .into_iter()
        .chain(descendants)
        .max_by_key(|provenance| provenance.version);
    newest_at_or_below
        .or_else(|| {
            let mut ancestor = pointer.as_str();
            while let Some((parent, _)) = ancestor.rsplit_once('/') {
                if let Some(provenance) = remote.provenance.get(parent) {
                    return Some(provenance);
                }
                ancestor = parent;
            }
            None
        })
        .map_or(&remote.updated_by_system_id, |provenance| {
            &provenance.system_id
        })
}

fn parse_local_document(text: &str) -> Result<Value> {
    let doc = parse_json_with_comments::<Value>(text).context("settings file failed to parse")?;
    anyhow::ensure!(doc.is_object(), "settings file root is not an object");
    Ok(doc)
}

fn syncing_account(server: &dyn SettingsSyncServer, cx: &App) -> Option<u32> {
    let device_syncs =
        sync_enabled(cx) && cx.has_flag::<SettingsSyncFeatureFlag>() && server.is_ready();
    server.account_id().filter(|_| device_syncs)
}

fn cycle_views(
    strategy: &dyn SyncStrategy,
    base: Option<&PathMap>,
    base_server_version: Option<u64>,
    local: &PathMap,
    remote: &PathMap,
    remote_meta: Option<&SyncedSettings>,
    remote_migrated: bool,
) -> CycleViews {
    let mut exclusions = strategy.built_in_exclusions();
    if let Some(exclusion_list) = merged_exclusion_list(base, local, remote) {
        exclusions.extend_from_list(&exclusion_list);
    }
    let stripped = |paths: &PathMap| {
        let mut paths = paths.clone();
        exclusions.strip_remote(&mut paths);
        paths
    };
    let remote = stripped(remote);
    let mut base = base.map(stripped);
    if let (Some(base_stripped), Some(base_server_version), Some(remote_meta)) =
        (base.as_mut(), base_server_version, remote_meta)
        && remote_meta.last_redaction_version > base_server_version
        && has_missing_base_leaf(base_stripped, &remote)
    {
        let empty_provenance = BTreeMap::new();
        let provenance = if remote_migrated {
            &empty_provenance
        } else {
            &remote_meta.provenance
        };
        let ambiguous =
            (remote_migrated || remote_meta.tombstone_floor_version > base_server_version) && {
                let mut local_stripped = local.clone();
                exclusions.strip(&mut local_stripped);
                has_ambiguous_missing_base_leaf(
                    base_stripped,
                    &remote,
                    &local_stripped,
                    provenance,
                    base_server_version,
                )
            };
        if ambiguous {
            base = None;
        } else {
            *base_stripped =
                strip_redacted_from_base(base_stripped, &remote, provenance, base_server_version);
        }
    }
    let synced_paths = remote
        .keys()
        .filter(|path| base.as_ref().is_none_or(|base| base.contains_key(*path)));
    CycleViews {
        local: exclusions.local_view(local, synced_paths),
        remote,
        base,
        exclusions,
    }
}

fn build_restored_target(
    revision: SyncedSettingsRevision,
    strategy: &dyn SyncStrategy,
    local_full: &PathMap,
    exclusions: &ExclusionSet,
) -> Result<PathMap> {
    anyhow::ensure!(
        revision.schema_epoch <= strategy.schema_epoch(),
        "version {} was saved by a newer version of Zed, update Zed to restore it",
        revision.version
    );
    let not_object = format!(
        "version {} is not a settings document, not restoring it",
        revision.version
    );
    let invalid = format!(
        "version {} is not valid, not restoring it",
        revision.version
    );
    validate_synced_doc(&revision.doc, None, &not_object, &invalid)?;
    let doc = if revision.schema_epoch < strategy.schema_epoch() {
        let mut pre_migration_exclusions = exclusions.clone();
        pre_migration_exclusions.extend_from_doc(&revision.doc);
        let stripped = strategy.strip_doc_for_migration(&revision.doc, &pre_migration_exclusions);
        strategy.migrate_doc(&stripped)?
    } else {
        revision.doc
    };
    validate_synced_doc(&doc, Some(strategy), &not_object, &invalid)?;
    let mut exclusions = exclusions.clone();
    exclusions.extend_from_doc(&doc);
    let mut revision_paths = strategy.flatten(&doc);
    exclusions.strip_remote(&mut revision_paths);
    let (mut target, dropped) = exclusions.restore_reporting_drops(local_full, &revision_paths);
    if let Some(path) = dropped.first() {
        anyhow::bail!(
            "version {} replaces or removes {path}, which holds settings excluded on this device, not restoring it",
            revision.version
        );
    }
    union_exclusion_list(&mut target, local_full, &revision_paths);
    Ok(target)
}

fn ensure_supported_base_epoch(state: &SyncState, schema_epoch: u64) -> Result<()> {
    if state
        .base
        .as_ref()
        .is_some_and(|base| base.schema_epoch > schema_epoch)
    {
        return Err(anyhow::Error::new(UpdateRequired));
    }
    Ok(())
}

fn validate_remote_doc(doc: &Value, strategy_for_partial: Option<&dyn SyncStrategy>) -> Result<()> {
    validate_synced_doc(
        doc,
        strategy_for_partial,
        "the cloud copy of the settings is not a settings document, not syncing",
        "the cloud copy of the settings is not valid, erase it to sync again",
    )
}

fn validate_synced_doc(
    doc: &Value,
    strategy_for_partial: Option<&dyn SyncStrategy>,
    not_object_error: &str,
    invalid_prefix: &str,
) -> Result<()> {
    anyhow::ensure!(doc.is_object(), "{not_object_error}");
    if let Some(problem) = invalid_exclusion_list(doc)
        .or_else(|| strategy_for_partial.and_then(|strategy| strategy.partial_exclusion(doc)))
    {
        anyhow::bail!("{invalid_prefix}: {problem}");
    }
    Ok(())
}

fn build_reverted_target(
    conflicts: Vec<Conflict>,
    local_full: &PathMap,
    exclusions: &ExclusionSet,
) -> Result<PathMap> {
    let kept_values = conflicts
        .iter()
        .filter_map(|conflict| Some((conflict.path.clone(), conflict.kept_value()?.clone())))
        .collect::<PathMap>();
    let synced_local = exclusions.local_view(local_full, kept_values.keys());
    for conflict in &conflicts {
        let current = value_under(&synced_local, &conflict.path);
        match conflict.resolution {
            ConflictResolution::KeptRemote => {
                anyhow::ensure!(
                    current != conflict.local,
                    "the cloud value of {} is not applied on this device yet, not reverting it",
                    conflict.path
                );
                anyhow::ensure!(
                    current == conflict.remote,
                    "{} changed since the conflict, not reverting it",
                    conflict.path
                );
            }
            ConflictResolution::KeptLocalForExclusions => {
                anyhow::ensure!(
                    current == conflict.local
                        && value_under(local_full, &conflict.path) == conflict.local_unredacted,
                    "{} changed since the conflict, not reverting it",
                    conflict.path
                );
            }
        }
    }
    let has_excluded = |path: &SyncPath, value: &Value| {
        exclusions.is_excluded(path) || exclusions.excluded_parts(path, value).is_some()
    };
    let mut target = local_full.clone();
    let mut excluded_source = local_full.clone();
    for conflict in conflicts {
        let overlaps =
            |path: &SyncPath| path.starts_with(&conflict.path) || conflict.path.starts_with(path);
        target.retain(|path, _| !overlaps(path));
        match conflict.resolution {
            ConflictResolution::KeptRemote => {
                let local_was_deleted = conflict.local.is_none();
                if let Some(value) = conflict.local {
                    target.insert(conflict.path.clone(), value);
                }
                let local_has_excluded_overlap = local_full
                    .iter()
                    .any(|(path, value)| overlaps(path) && has_excluded(path, value));
                let excluded = if !local_has_excluded_overlap {
                    conflict
                        .local_unredacted
                        .filter(|unredacted| has_excluded(&conflict.path, unredacted))
                } else if local_was_deleted
                    && conflict
                        .local_unredacted
                        .as_ref()
                        .is_some_and(|unredacted| {
                            exclusions.redact_entry(&conflict.path, &mut unredacted.clone())
                        })
                {
                    local_full
                        .get(&conflict.path)
                        .and_then(|current| exclusions.excluded_parts(&conflict.path, current))
                } else {
                    None
                };
                if let Some(value) = excluded {
                    excluded_source.retain(|path, _| !overlaps(path));
                    excluded_source.insert(conflict.path.clone(), value);
                }
            }
            ConflictResolution::KeptLocalForExclusions => {
                excluded_source.retain(|path, _| !overlaps(path));
                if let Some(value) = conflict.remote {
                    target.insert(conflict.path.clone(), value);
                }
            }
        }
    }
    exclusions.strip(&mut target);
    let (restored, dropped) = exclusions.restore_reporting_drops(&excluded_source, &target);
    if let Some(path) = dropped.first() {
        anyhow::bail!(
            "reverting replaces or removes {path}, which holds settings excluded on this device, not reverting"
        );
    }
    Ok(restored)
}
