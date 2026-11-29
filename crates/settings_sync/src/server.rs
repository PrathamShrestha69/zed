use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use client::Client;
use cloud_api_client::{
    ClientApiError, CloudApiClient, GetSyncedSettingsResponse, GetSyncedSettingsRevisionResponse,
    JoinSyncedSettingsGroupBody, ListSyncedSettingsHistoryResponse, SyncedSettingsErasureScope,
    SyncedSettingsHost, UpdateSyncedSettingsBody, UpdateSyncedSettingsHostBody,
    UpdateSyncedSettingsResult,
};
use futures::stream::BoxStream;
use http_client::StatusCode;
use serde::Deserialize;

#[cfg(test)]
pub use fake::{FAKE_ACCOUNT_ID, FakeRequest};
#[cfg(any(test, feature = "test-support"))]
pub use fake::{FakeSettingsSyncBackend, FakeSettingsSyncServer};

#[derive(Debug, thiserror::Error)]
#[error("Zed Cloud does not serve settings sync for this account")]
pub struct SyncNotImplementedError;

#[async_trait]
pub trait SettingsSyncServer: Send + Sync {
    fn account_id(&self) -> Option<u32>;
    fn system_id(&self) -> Option<String>;
    fn is_websocket_connected(&self) -> bool {
        true
    }
    fn websocket_status_updates(&self) -> Option<BoxStream<'static, bool>> {
        None
    }
    fn is_ready(&self) -> bool {
        self.account_id().is_some() && self.system_id().is_some()
    }
    async fn fetch(
        &self,
        account: u32,
        kind: &str,
        check_version: Option<u64>,
    ) -> Result<GetSyncedSettingsResponse>;
    async fn push(
        &self,
        account: u32,
        body: UpdateSyncedSettingsBody,
    ) -> Result<UpdateSyncedSettingsResult>;
    async fn list_hosts(&self, account: u32) -> Result<Vec<SyncedSettingsHost>>;
    async fn join_group(
        &self,
        account: u32,
        body: JoinSyncedSettingsGroupBody,
    ) -> Result<SyncedSettingsHost>;
    async fn update_host(
        &self,
        account: u32,
        system_id: &str,
        body: UpdateSyncedSettingsHostBody,
    ) -> Result<SyncedSettingsHost>;
    async fn delete_host(
        &self,
        account: u32,
        system_id: &str,
        device_id: &str,
        group_id: &str,
    ) -> Result<()>;
    async fn list_history(
        &self,
        account: u32,
        kind: &str,
        limit: u32,
    ) -> Result<ListSyncedSettingsHistoryResponse>;
    async fn get_revision(
        &self,
        account: u32,
        kind: &str,
        version: u64,
    ) -> Result<GetSyncedSettingsRevisionResponse>;
    async fn erase(
        &self,
        account: u32,
        scope: SyncedSettingsErasureScope,
        group_id: Option<&str>,
        device_id: Option<&str>,
    ) -> Result<()>;
}

pub struct CloudSettingsSyncServer {
    client: Arc<Client>,
}

impl CloudSettingsSyncServer {
    pub fn new(client: Arc<Client>) -> Self {
        Self { client }
    }

    fn cloud(&self) -> Arc<CloudApiClient> {
        self.client.cloud_client()
    }
}

#[async_trait]
impl SettingsSyncServer for CloudSettingsSyncServer {
    fn account_id(&self) -> Option<u32> {
        self.cloud().user_id()
    }

    fn system_id(&self) -> Option<String> {
        self.client
            .telemetry()
            .system_id()
            .as_deref()
            .map(String::from)
    }

    fn is_websocket_connected(&self) -> bool {
        self.client.is_cloud_websocket_connected()
    }

    fn websocket_status_updates(&self) -> Option<BoxStream<'static, bool>> {
        Some(Box::pin(self.client.cloud_websocket_connected()))
    }

    async fn fetch(
        &self,
        account: u32,
        kind: &str,
        check_version: Option<u64>,
    ) -> Result<GetSyncedSettingsResponse> {
        self.cloud()
            .get_synced_settings(account, self.system_id(), kind, check_version)
            .await
            .map_err(map_server_error)
    }

    async fn push(
        &self,
        account: u32,
        body: UpdateSyncedSettingsBody,
    ) -> Result<UpdateSyncedSettingsResult> {
        self.cloud()
            .update_synced_settings(account, self.system_id(), body)
            .await
            .map_err(map_push_error)
    }

    async fn list_hosts(&self, account: u32) -> Result<Vec<SyncedSettingsHost>> {
        self.cloud()
            .list_synced_settings_hosts(account, self.system_id())
            .await
            .map(|response| response.hosts)
            .map_err(map_server_error)
    }

    async fn join_group(
        &self,
        account: u32,
        body: JoinSyncedSettingsGroupBody,
    ) -> Result<SyncedSettingsHost> {
        self.cloud()
            .join_synced_settings_group(account, self.system_id(), body)
            .await
            .map_err(map_server_error)
    }

    async fn update_host(
        &self,
        account: u32,
        system_id: &str,
        body: UpdateSyncedSettingsHostBody,
    ) -> Result<SyncedSettingsHost> {
        self.cloud()
            .update_synced_settings_host(account, self.system_id(), system_id, body)
            .await
            .map_err(map_server_error)
    }

    async fn delete_host(
        &self,
        account: u32,
        system_id: &str,
        device_id: &str,
        group_id: &str,
    ) -> Result<()> {
        self.cloud()
            .delete_synced_settings_host(account, self.system_id(), system_id, device_id, group_id)
            .await
            .map_err(map_server_error)
    }

    async fn list_history(
        &self,
        account: u32,
        kind: &str,
        limit: u32,
    ) -> Result<ListSyncedSettingsHistoryResponse> {
        self.cloud()
            .list_synced_settings_history(account, self.system_id(), kind, limit)
            .await
            .map_err(map_server_error)
    }

    async fn get_revision(
        &self,
        account: u32,
        kind: &str,
        version: u64,
    ) -> Result<GetSyncedSettingsRevisionResponse> {
        self.cloud()
            .get_synced_settings_revision(account, self.system_id(), kind, version)
            .await
            .map_err(map_server_error)
    }

    async fn erase(
        &self,
        account: u32,
        scope: SyncedSettingsErasureScope,
        group_id: Option<&str>,
        device_id: Option<&str>,
    ) -> Result<()> {
        self.cloud()
            .erase_synced_settings(account, self.system_id(), scope, group_id, device_id)
            .await
            .map_err(|error| match &error {
                ClientApiError::ServerError { status, .. } if *status == StatusCode::CONFLICT => {
                    anyhow::anyhow!(
                        "this device moved to another sync group, review the sync status and try again"
                    )
                }
                _ => map_server_error(error),
            })
    }
}

pub(crate) fn map_server_error(error: ClientApiError) -> anyhow::Error {
    let ClientApiError::ServerError { status, body, .. } = &error else {
        return anyhow::Error::from(error);
    };
    if *status == StatusCode::NOT_IMPLEMENTED {
        return anyhow::Error::new(SyncNotImplementedError);
    }
    match serde_json::from_str::<ServerErrorResponse>(body) {
        Ok(response) => {
            anyhow::Error::from(error).context(response.message.trim_end_matches('.').to_string())
        }
        Err(_) if *status == StatusCode::NOT_FOUND => anyhow::Error::new(SyncNotImplementedError),
        Err(_) => anyhow::Error::from(error),
    }
}

pub(crate) fn map_push_error(error: ClientApiError) -> anyhow::Error {
    match &error {
        ClientApiError::ServerError { status, body, .. }
            if *status == StatusCode::PAYLOAD_TOO_LARGE
                && serde_json::from_str::<ServerErrorResponse>(body).is_err() =>
        {
            anyhow::Error::from(error).context("the synced settings are too large for the cloud")
        }
        _ => map_server_error(error),
    }
}

#[derive(Deserialize)]
struct ServerErrorResponse {
    message: String,
}

#[cfg(any(test, feature = "test-support"))]
mod fake {
    use std::collections::{BTreeMap, HashMap};

    use anyhow::anyhow;
    use cloud_api_client::{
        CheckedVersionStatus, SyncedSettings, SyncedSettingsGroupTarget, SyncedSettingsRevision,
        SyncedSettingsRevisionSummary, Timestamp, UpdateSyncedSettingsResponse,
    };
    use futures::channel::{mpsc, oneshot};
    use parking_lot::{Mutex, MutexGuard};
    use serde_json::Value;
    use uuid::Uuid;

    use super::*;

    pub const FAKE_ACCOUNT_ID: u32 = 1;
    const MAX_FAKE_REVISIONS: usize = 50;

    #[derive(Clone, Copy, PartialEq, Eq, Hash)]
    pub enum FakeRequest {
        Fetch,
        Push,
        EraseOrJoin,
    }

    #[derive(Default)]
    pub struct FakeSettingsSyncBackend {
        state: Mutex<BackendState>,
    }

    impl FakeSettingsSyncBackend {
        pub fn list_history_calls(&self) -> usize {
            self.state.lock().list_history_calls
        }
    }

    pub struct FakeSettingsSyncServer {
        backend: Arc<FakeSettingsSyncBackend>,
        system_id: String,
        account_id: Mutex<Option<u32>>,
        websocket: Mutex<(bool, Vec<mpsc::UnboundedSender<bool>>)>,
    }

    impl FakeSettingsSyncServer {
        pub fn new() -> Arc<Self> {
            Self::in_group(Arc::new(FakeSettingsSyncBackend::default()), "fake-group")
        }

        pub fn in_group(backend: Arc<FakeSettingsSyncBackend>, group_id: &str) -> Arc<Self> {
            Self::with_group(backend, Some(group_id))
        }

        pub fn unregistered(backend: Arc<FakeSettingsSyncBackend>) -> Arc<Self> {
            Self::with_group(backend, None)
        }

        pub fn group_id(&self) -> Option<String> {
            self.host().map(|host| host.group_id)
        }

        pub fn device_id(&self) -> Option<String> {
            self.host().map(|host| host.id)
        }

        pub fn doc(&self) -> Option<SyncedSettings> {
            let group_id = self.group_id()?;
            Some(self.state().groups.get(&group_id)?.head.clone())
        }

        pub fn set_doc(&self, doc: SyncedSettings) {
            let group_id = self.group_id().expect("the fake device is in no group");
            self.state().store_head(&group_id, doc, None);
        }

        pub fn push_remote_doc(&self, doc: Value) {
            let group_id = self.group_id().expect("the fake device is in no group");
            let mut state = self.state();
            let previous = state
                .groups
                .get(&group_id)
                .expect("no document yet")
                .head
                .clone();
            let next = SyncedSettings {
                version: previous.version + 1,
                doc,
                provenance: BTreeMap::new(),
                ..previous
            };
            state.store_head(&group_id, next, Some(Uuid::new_v4().to_string()));
        }

        pub fn set_websocket_connected(&self, connected: bool) {
            let mut websocket = self.websocket.lock();
            websocket.0 = connected;
            websocket
                .1
                .retain(|sender| sender.unbounded_send(connected).is_ok());
        }

        pub fn set_account(&self, account_id: Option<u32>, group_id: Option<&str>) {
            *self.account_id.lock() = account_id;
            let Some(account) = account_id else { return };
            let mut state = self.state();
            let Some(group_id) = group_id else {
                if let Some(hosts) = state.hosts.get_mut(&account) {
                    hosts.retain(|host| host.system_id != self.system_id);
                }
                return;
            };
            if let Some(host) = state.host_mut(account, &self.system_id) {
                if host.group_id != group_id {
                    host.group_id = String::from(group_id);
                    host.id = Uuid::new_v4().to_string();
                }
            } else {
                state.add_host(account, &self.system_id, &self.system_id, group_id);
            }
        }

        pub fn fetch_count(&self) -> usize {
            self.state().fetch_count
        }

        pub fn push_count(&self) -> usize {
            self.state().push_count
        }

        pub fn other_devices_win_the_next_pushes(&self, count: usize) {
            self.state().racing_pushes = count;
        }

        pub fn set_fetch_failure(&self, status: Option<StatusCode>) {
            self.state().fetch_failure = status;
        }

        pub fn set_push_failure(&self, status: Option<StatusCode>) {
            self.state().push_failure = status;
        }

        pub fn lose_next_push_response(&self) {
            self.state().lose_next_push_response = true;
        }

        pub fn gate_next(&self, request: FakeRequest) -> oneshot::Sender<()> {
            let (sender, receiver) = oneshot::channel();
            self.state().gates.insert(request, receiver);
            sender
        }

        fn state(&self) -> MutexGuard<'_, BackendState> {
            self.backend.state.lock()
        }

        fn host(&self) -> Option<SyncedSettingsHost> {
            let account = (*self.account_id.lock())?;
            self.state().host(account, &self.system_id).cloned()
        }

        fn with_group(backend: Arc<FakeSettingsSyncBackend>, group_id: Option<&str>) -> Arc<Self> {
            let mut state = backend.state.lock();
            let system_id = format!("system-{}", state.next_device);
            state.next_device += 1;
            if let Some(group_id) = group_id {
                state.add_host(FAKE_ACCOUNT_ID, &system_id, &system_id, group_id);
            }
            drop(state);
            Arc::new(Self {
                backend,
                system_id,
                account_id: Mutex::new(Some(FAKE_ACCOUNT_ID)),
                websocket: Mutex::new((true, Vec::new())),
            })
        }

        async fn begin(
            &self,
            account: u32,
            gate: Option<FakeRequest>,
        ) -> Result<MutexGuard<'_, BackendState>> {
            let check = || {
                (*self.account_id.lock() == Some(account))
                    .then_some(())
                    .ok_or_else(|| anyhow::Error::from(ClientApiError::NotSignedIn))
            };
            check()?;
            if let Some(request) = gate {
                let receiver = self.state().gates.remove(&request);
                if let Some(receiver) = receiver {
                    receiver.await.ok();
                }
                check()?;
            }
            Ok(self.state())
        }
    }

    #[async_trait]
    impl SettingsSyncServer for FakeSettingsSyncServer {
        fn account_id(&self) -> Option<u32> {
            *self.account_id.lock()
        }

        fn system_id(&self) -> Option<String> {
            Some(self.system_id.clone())
        }

        fn is_websocket_connected(&self) -> bool {
            self.websocket.lock().0
        }

        fn websocket_status_updates(&self) -> Option<BoxStream<'static, bool>> {
            let (sender, receiver) = mpsc::unbounded();
            self.websocket.lock().1.push(sender);
            Some(Box::pin(receiver))
        }

        async fn fetch(
            &self,
            account: u32,
            _kind: &str,
            check_version: Option<u64>,
        ) -> Result<GetSyncedSettingsResponse> {
            let mut state = self.begin(account, Some(FakeRequest::Fetch)).await?;
            fail_if(state.fetch_failure)?;
            state.fetch_count += 1;
            let host = state.host(account, &self.system_id).cloned();
            let group_id = host.as_ref().map(|host| host.group_id.clone());
            let group = group_id.as_deref().and_then(|id| state.groups.get(id));
            let checked_version = group_id
                .as_ref()
                .and(check_version)
                .map(|version| match group {
                    Some(group) if group.head.version >= version => {
                        match group.find_revision(version) {
                            Some((_, operation_id)) => CheckedVersionStatus::Found {
                                operation_id: operation_id.clone(),
                            },
                            None => CheckedVersionStatus::Pruned,
                        }
                    }
                    _ => CheckedVersionStatus::NotReached,
                });
            Ok(GetSyncedSettingsResponse {
                group_id,
                device_id: host.map(|host| host.id),
                synced_settings: group.map(|group| group.head.clone()),
                checked_version,
            })
        }

        async fn push(
            &self,
            account: u32,
            body: UpdateSyncedSettingsBody,
        ) -> Result<UpdateSyncedSettingsResult> {
            let mut state = self.begin(account, Some(FakeRequest::Push)).await?;
            state.push_count += 1;
            fail_if(state.push_failure)?;
            let Some(host) = state.host(account, &self.system_id).cloned() else {
                return Ok(UpdateSyncedSettingsResult::HostNotRegistered);
            };
            if body.expected_group_id != host.group_id || body.expected_device_id != host.id {
                return Ok(UpdateSyncedSettingsResult::GroupChanged);
            }
            if state.racing_pushes > 0 {
                state.racing_pushes -= 1;
                if let Some(group) = state.groups.get(&host.group_id) {
                    let mut head = group.head.clone();
                    head.version += 1;
                    state.store_head(&host.group_id, head, Some(Uuid::new_v4().to_string()));
                }
            }
            let previous = state.groups.get(&host.group_id).map(|group| &group.head);
            let current = previous.map(|head| head.version);
            if body.base_version != current
                || previous.is_some_and(|head| head.schema_epoch > body.schema_epoch)
            {
                return Ok(UpdateSyncedSettingsResult::Conflict);
            }
            let version = current.map_or(1, |version| version + 1);
            let next_head = SyncedSettings {
                version,
                schema_epoch: body.schema_epoch,
                doc: body.doc,
                updated_by_system_id: self.system_id.clone(),
                provenance: BTreeMap::new(),
                last_redaction_version: previous.map_or(0, |head| head.last_redaction_version),
                tombstone_floor_version: previous.map_or(0, |head| head.tombstone_floor_version),
            };
            state.store_head(&host.group_id, next_head, Some(body.operation_id));
            if let Some(host_mut) = state.host_mut(account, &self.system_id) {
                host_mut.last_synced_version = Some(version);
                host_mut.last_synced_at = Some(Timestamp(std::time::UNIX_EPOCH.into()));
            }
            if std::mem::take(&mut state.lose_next_push_response) {
                return Err(server_error(StatusCode::GATEWAY_TIMEOUT));
            }
            Ok(UpdateSyncedSettingsResult::Written(
                UpdateSyncedSettingsResponse { version },
            ))
        }

        async fn list_hosts(&self, account: u32) -> Result<Vec<SyncedSettingsHost>> {
            let state = self.begin(account, None).await?;
            Ok(state.hosts.get(&account).cloned().unwrap_or_default())
        }

        async fn join_group(
            &self,
            account: u32,
            body: JoinSyncedSettingsGroupBody,
        ) -> Result<SyncedSettingsHost> {
            let mut state = self.begin(account, Some(FakeRequest::EraseOrJoin)).await?;
            if state.host(account, &self.system_id).is_some() {
                return Err(server_error(StatusCode::CONFLICT));
            }
            let group_id = match body.group {
                SyncedSettingsGroupTarget::Existing { group_id } => group_id,
                SyncedSettingsGroupTarget::New => state.next_group_id(),
            };
            Ok(state.add_host(account, &self.system_id, &body.label, &group_id))
        }

        async fn update_host(
            &self,
            account: u32,
            system_id: &str,
            body: UpdateSyncedSettingsHostBody,
        ) -> Result<SyncedSettingsHost> {
            let gate = body.group.as_ref().map(|_| FakeRequest::EraseOrJoin);
            let mut state = self.begin(account, gate).await?;
            if (body.label.is_none() && body.group.is_none())
                || (body.group.is_some() != body.expected_current_group_id.is_some())
            {
                return Err(server_error(StatusCode::BAD_REQUEST));
            }
            let index = state.find_checked_host(
                account,
                system_id,
                &body.expected_device_id,
                body.expected_current_group_id.as_deref(),
            )?;
            let new_group_id = match body.group {
                Some(SyncedSettingsGroupTarget::Existing { group_id }) => {
                    let exists = state
                        .hosts
                        .get(&account)
                        .is_some_and(|hosts| hosts.iter().any(|host| host.group_id == group_id));
                    if !exists {
                        return Err(server_error(StatusCode::NOT_FOUND));
                    }
                    Some(group_id)
                }
                Some(SyncedSettingsGroupTarget::New) => Some(state.next_group_id()),
                None => None,
            };
            let host = state
                .hosts
                .get_mut(&account)
                .and_then(|hosts| hosts.get_mut(index))
                .ok_or_else(|| server_error(StatusCode::NOT_FOUND))?;
            if let Some(label) = body.label {
                host.label = label;
            }
            let moved_from = new_group_id
                .filter(|next| *next != host.group_id)
                .map(|next| {
                    host.id = Uuid::new_v4().to_string();
                    std::mem::replace(&mut host.group_id, next)
                });
            let updated_host = host.clone();
            if let Some(previous_group_id) = moved_from {
                state.remove_group_if_empty(&previous_group_id);
            }
            Ok(updated_host)
        }

        async fn delete_host(
            &self,
            account: u32,
            system_id: &str,
            device_id: &str,
            group_id: &str,
        ) -> Result<()> {
            let mut state = self.begin(account, None).await?;
            let index = state.find_checked_host(account, system_id, device_id, Some(group_id))?;
            let removed_group_id = state
                .hosts
                .get_mut(&account)
                .ok_or_else(|| server_error(StatusCode::NOT_FOUND))?
                .remove(index)
                .group_id;
            state.remove_group_if_empty(&removed_group_id);
            Ok(())
        }

        async fn list_history(
            &self,
            account: u32,
            _kind: &str,
            limit: u32,
        ) -> Result<ListSyncedSettingsHistoryResponse> {
            let mut state = self.begin(account, None).await?;
            fail_if(state.fetch_failure)?;
            state.list_history_calls += 1;
            let group_id = state
                .host(account, &self.system_id)
                .map(|host| host.group_id.clone());
            let revisions = group_id
                .as_deref()
                .and_then(|id| state.groups.get(id))
                .into_iter()
                .flat_map(|group| group.revisions.iter().rev().take(limit as usize))
                .map(|(revision, _)| SyncedSettingsRevisionSummary {
                    version: revision.version,
                    created_at: revision.created_at,
                    system_id: revision.system_id.clone(),
                    schema_epoch: revision.schema_epoch,
                })
                .collect();
            Ok(ListSyncedSettingsHistoryResponse {
                group_id,
                revisions,
            })
        }

        async fn get_revision(
            &self,
            account: u32,
            _kind: &str,
            version: u64,
        ) -> Result<GetSyncedSettingsRevisionResponse> {
            let state = self.begin(account, None).await?;
            fail_if(state.fetch_failure)?;
            let group_id = state
                .host(account, &self.system_id)
                .map(|host| host.group_id.clone())
                .ok_or_else(|| server_error(StatusCode::PRECONDITION_FAILED))?;
            let revision = state
                .groups
                .get(&group_id)
                .and_then(|group| group.find_revision(version))
                .map(|(revision, _)| revision.clone())
                .ok_or_else(|| server_error(StatusCode::NOT_FOUND))?;
            Ok(GetSyncedSettingsRevisionResponse { group_id, revision })
        }

        async fn erase(
            &self,
            account: u32,
            scope: SyncedSettingsErasureScope,
            group_id: Option<&str>,
            device_id: Option<&str>,
        ) -> Result<()> {
            let mut state = self.begin(account, Some(FakeRequest::EraseOrJoin)).await?;
            match scope {
                SyncedSettingsErasureScope::Group => {
                    let Some(erased) = state
                        .host(account, &self.system_id)
                        .filter(|host| {
                            group_id == Some(host.group_id.as_str())
                                && device_id == Some(host.id.as_str())
                        })
                        .map(|host| host.group_id.clone())
                    else {
                        return Err(anyhow!(
                            "this device moved to another sync group, review the sync status and try again"
                        ));
                    };
                    state.groups.remove(&erased);
                    let rotated = state.next_group_id();
                    for host in state.hosts.get_mut(&account).into_iter().flatten() {
                        if host.group_id == erased {
                            host.group_id = rotated.clone();
                        }
                    }
                }
                SyncedSettingsErasureScope::Account => {
                    for host in state.hosts.remove(&account).unwrap_or_default() {
                        state.remove_group_if_empty(&host.group_id);
                    }
                }
            }
            Ok(())
        }
    }

    struct GroupData {
        head: SyncedSettings,
        revisions: Vec<(SyncedSettingsRevision, Option<String>)>,
    }

    impl GroupData {
        fn find_revision(&self, version: u64) -> Option<&(SyncedSettingsRevision, Option<String>)> {
            self.revisions
                .iter()
                .rev()
                .find(|(revision, _)| revision.version == version)
        }
    }

    #[derive(Default)]
    struct BackendState {
        groups: HashMap<String, GroupData>,
        hosts: HashMap<u32, Vec<SyncedSettingsHost>>,
        next_group: usize,
        next_device: usize,
        fetch_count: usize,
        push_count: usize,
        list_history_calls: usize,
        racing_pushes: usize,
        fetch_failure: Option<StatusCode>,
        push_failure: Option<StatusCode>,
        lose_next_push_response: bool,
        gates: HashMap<FakeRequest, oneshot::Receiver<()>>,
    }

    impl BackendState {
        fn add_host(
            &mut self,
            account: u32,
            system_id: &str,
            label: &str,
            group_id: &str,
        ) -> SyncedSettingsHost {
            let host = SyncedSettingsHost {
                id: Uuid::new_v4().to_string(),
                system_id: String::from(system_id),
                label: String::from(label),
                group_id: String::from(group_id),
                last_synced_at: None,
                last_synced_version: None,
            };
            self.hosts.entry(account).or_default().push(host.clone());
            host
        }

        fn host(&self, account: u32, system_id: &str) -> Option<&SyncedSettingsHost> {
            self.hosts
                .get(&account)?
                .iter()
                .find(|host| host.system_id == system_id)
        }

        fn host_mut(&mut self, account: u32, system_id: &str) -> Option<&mut SyncedSettingsHost> {
            self.hosts
                .get_mut(&account)?
                .iter_mut()
                .find(|host| host.system_id == system_id)
        }

        fn find_checked_host(
            &self,
            account: u32,
            system_id: &str,
            expected_device_id: &str,
            expected_group_id: Option<&str>,
        ) -> Result<usize> {
            let hosts = self
                .hosts
                .get(&account)
                .ok_or_else(|| server_error(StatusCode::NOT_FOUND))?;
            let (index, host) = hosts
                .iter()
                .enumerate()
                .find(|(_, host)| host.system_id == system_id)
                .ok_or_else(|| server_error(StatusCode::NOT_FOUND))?;
            if host.id != expected_device_id
                || expected_group_id.is_some_and(|expected| host.group_id != expected)
            {
                return Err(server_error(StatusCode::CONFLICT));
            }
            Ok(index)
        }

        fn next_group_id(&mut self) -> String {
            self.next_group += 1;
            format!("group-{}", self.next_group)
        }

        fn store_head(
            &mut self,
            group_id: &str,
            head: SyncedSettings,
            operation_id: Option<String>,
        ) {
            let revision = SyncedSettingsRevision {
                version: head.version,
                created_at: Timestamp(std::time::UNIX_EPOCH.into()),
                system_id: head.updated_by_system_id.clone(),
                schema_epoch: head.schema_epoch,
                doc: head.doc.clone(),
            };
            let min_version = (head.version + 1).saturating_sub(MAX_FAKE_REVISIONS as u64);
            let group = self
                .groups
                .entry(String::from(group_id))
                .or_insert_with(|| GroupData {
                    head: head.clone(),
                    revisions: Vec::new(),
                });
            group
                .revisions
                .retain(|(entry, _)| entry.version != head.version && entry.version >= min_version);
            group.revisions.push((revision, operation_id));
            group.head = head;
        }

        fn remove_group_if_empty(&mut self, group_id: &str) {
            if !self
                .hosts
                .values()
                .flatten()
                .any(|host| host.group_id == group_id)
            {
                self.groups.remove(group_id);
            }
        }
    }

    fn fail_if(status: Option<StatusCode>) -> Result<()> {
        status.map_or(Ok(()), |status| Err(server_error(status)))
    }

    fn server_error(status: StatusCode) -> anyhow::Error {
        anyhow::Error::from(ClientApiError::ServerError {
            host: String::from("fake"),
            status,
            body: String::new(),
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn moving_group_rotates_device_id_while_rename_keeps_it() {
            futures::executor::block_on(async {
                let backend = Arc::new(FakeSettingsSyncBackend::default());
                let server = FakeSettingsSyncServer::in_group(backend.clone(), "group-a");
                let _other = FakeSettingsSyncServer::in_group(backend, "group-b");
                let system_id = server.system_id().unwrap();
                let original_id = server.device_id().unwrap();
                assert!(Uuid::parse_str(&original_id).is_ok());

                let body = |label, group, expected_current_group_id| UpdateSyncedSettingsHostBody {
                    label,
                    group,
                    expected_device_id: original_id.clone(),
                    expected_current_group_id,
                };
                let renamed = server
                    .update_host(
                        FAKE_ACCOUNT_ID,
                        &system_id,
                        body(Some(String::from("Laptop")), None, None),
                    )
                    .await
                    .unwrap();
                assert_eq!(renamed.id, original_id);

                let assert_bad_request = |error: anyhow::Error| {
                    assert!(matches!(
                        error.downcast_ref::<ClientApiError>(),
                        Some(ClientApiError::ServerError {
                            status: StatusCode::BAD_REQUEST,
                            ..
                        })
                    ));
                };
                assert_bad_request(
                    server
                        .update_host(
                            FAKE_ACCOUNT_ID,
                            &system_id,
                            body(Some(String::from("Laptop")), None, Some(String::from("group-a"))),
                        )
                        .await
                        .unwrap_err(),
                );
                assert_bad_request(
                    server
                        .update_host(
                            FAKE_ACCOUNT_ID,
                            &system_id,
                            body(
                                None,
                                Some(SyncedSettingsGroupTarget::Existing {
                                    group_id: String::from("group-b"),
                                }),
                                None,
                            ),
                        )
                        .await
                        .unwrap_err(),
                );

                let moved = server
                    .update_host(
                        FAKE_ACCOUNT_ID,
                        &system_id,
                        body(
                            None,
                            Some(SyncedSettingsGroupTarget::Existing {
                                group_id: String::from("group-b"),
                            }),
                            Some(String::from("group-a")),
                        ),
                    )
                    .await
                    .unwrap();
                assert_ne!(moved.id, original_id);
                assert!(Uuid::parse_str(&moved.id).is_ok());
            });
        }
    }
}
