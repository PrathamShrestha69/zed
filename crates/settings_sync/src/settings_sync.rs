mod classifier;
mod engine;
mod merge;
mod server;
mod strategy;
mod sync_path;

#[cfg(test)]
mod settings_sync_tests;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use client::Client;
use cloud_api_client::websocket_protocol::MessageToClient;
use fs::Fs;
use futures::StreamExt as _;
use gpui::{App, AppContext as _, Entity, Global, Task};
use settings::SettingsStore;

pub use cloud_api_client::SyncedSettingsRevisionSummary;
pub use engine::{
    Conflict, ConflictResolution, FirstSyncChoice, FirstSyncPreview, PauseReason, PendingDecision,
    PreviewChange, SettingsSyncEngine, SettingsSyncEvent, SyncActivity, SyncedSettingsHistory,
    SyncedSettingsHosts,
};
use merge::ExclusionSet;
pub use merge::{PathMap, SyncOp};
use server::SettingsSyncServer;
#[cfg(any(test, feature = "test-support"))]
pub use server::{FakeSettingsSyncBackend, FakeSettingsSyncServer};
pub use strategy::ensure_migration_keeps_exclusions;

const MIGRATION_SCHEMA_EPOCH_BUMPS: u64 = 39;
const NON_MIGRATION_SCHEMA_EPOCH_BUMPS: u64 = 9;
const MAX_HOST_LABEL_CHARS: usize = 128;

pub fn init(client: &Arc<Client>, fs: Arc<dyn Fs>, cx: &mut App) {
    let server = Arc::new(server::CloudSettingsSyncServer::new(client.clone()));
    let engine = new_engine(
        server,
        fs,
        paths::settings_sync_state_dir().join("state.json"),
        cx,
    );

    client.add_message_to_client_handler({
        let engine = engine.downgrade();
        move |message, cx| match message {
            MessageToClient::SyncedSettingsChanged {
                group_id,
                kind,
                version,
            } => {
                engine
                    .update(cx, |engine, _| {
                        engine.handle_remote_changed(group_id, kind, *version)
                    })
                    .ok();
            }
            MessageToClient::SyncedSettingsInvalidated => {
                engine
                    .update(cx, |engine, cx| engine.handle_remote_invalidated(cx))
                    .ok();
            }
            MessageToClient::UserUpdated
            | MessageToClient::NotificationsUpdated
            | MessageToClient::SettingsUpdated => {}
        }
    });

    let mut cloud_connection_id = client.cloud_connection_id();
    let connection_task = cx.spawn({
        let engine = engine.downgrade();
        async move |cx| {
            while let Some(connection_id) = cloud_connection_id.next().await {
                if connection_id > 0
                    && engine
                        .update(cx, |engine, _| engine.schedule_sync())
                        .is_err()
                {
                    break;
                }
            }
        }
    });

    let mut status = client.status();
    let status_task = cx.spawn({
        let engine = engine.downgrade();
        async move |cx| {
            while status.next().await.is_some() {
                if engine
                    .update(cx, |engine, cx| engine.handle_inputs_changed(cx))
                    .is_err()
                {
                    break;
                }
            }
        }
    });

    cx.set_global(GlobalSettingsSyncEngine {
        engine,
        _client_tasks: Vec::from([connection_task, status_task]),
    });
}

#[cfg(any(test, feature = "test-support"))]
pub fn init_test(
    server: Arc<FakeSettingsSyncServer>,
    fs: Arc<dyn Fs>,
    state_file_path: PathBuf,
    cx: &mut App,
) -> Entity<SettingsSyncEngine> {
    let engine = new_engine(server, fs, state_file_path, cx);
    cx.set_global(GlobalSettingsSyncEngine {
        engine: engine.clone(),
        _client_tasks: Vec::new(),
    });
    engine
}

pub fn engine(cx: &App) -> Option<Entity<SettingsSyncEngine>> {
    cx.try_global::<GlobalSettingsSyncEngine>()
        .map(|global| global.engine.clone())
}

pub fn default_host_label() -> String {
    host_label(sysinfo::System::host_name())
}

pub fn set_sync_enabled(enabled: bool, fs: Arc<dyn Fs>, cx: &mut App) -> Task<Result<()>> {
    let written = set_sync_enabled_if(enabled, fs, |_| true, cx);
    cx.background_spawn(async move { written.await.map(|_| ()) })
}

pub fn effective_exclusions(cx: &App) -> Vec<String> {
    let mut exclusions = ExclusionSet::built_in_root();
    let user_exclusions = cx
        .global::<SettingsStore>()
        .raw_user_settings()
        .and_then(|settings| settings.content.settings_sync.as_ref()?.exclude.as_ref());
    exclusions.extend_from_pointers(user_exclusions.into_iter().flatten().map(String::as_str));
    exclusions.pointers()
}

pub(crate) fn set_sync_enabled_if(
    enabled: bool,
    fs: Arc<dyn Fs>,
    should_apply: impl 'static + FnOnce(&App) -> bool,
    cx: &mut App,
) -> Task<Result<bool>> {
    let written = cx
        .global::<SettingsStore>()
        .update_settings_file_with_completion_if(fs, should_apply, move |content, _| {
            content.settings_sync.get_or_insert_default().enabled = Some(enabled);
        });
    cx.spawn(async move |cx| {
        let written = written
            .await
            .context("the settings file write was dropped")?;
        match written {
            Ok(false) => Ok(false),
            Ok(true) => {
                if cx.update(|cx| sync_switch(cx)) == Some(enabled) {
                    Ok(true)
                } else {
                    anyhow::bail!(
                        "settings.json still holds another value of settings_sync.enabled"
                    )
                }
            }
            Err(error) => {
                if cx.update(|cx| sync_switch(cx)) == Some(enabled) {
                    return Ok(true);
                }
                Err(error).context("writing settings_sync.enabled to the settings file")
            }
        }
    })
}

pub(crate) fn settings_schema_epoch() -> u64 {
    MIGRATION_SCHEMA_EPOCH_BUMPS + NON_MIGRATION_SCHEMA_EPOCH_BUMPS
}

pub(crate) fn sync_enabled(cx: &App) -> bool {
    sync_switch(cx).unwrap_or(false)
}

struct GlobalSettingsSyncEngine {
    engine: Entity<SettingsSyncEngine>,
    _client_tasks: Vec<Task<()>>,
}

impl Global for GlobalSettingsSyncEngine {}

fn new_engine(
    server: Arc<dyn SettingsSyncServer>,
    fs: Arc<dyn Fs>,
    state_file_path: PathBuf,
    cx: &mut App,
) -> Entity<SettingsSyncEngine> {
    cx.new(|cx| {
        SettingsSyncEngine::new(
            server,
            fs,
            engine::SyncedDocument::user_settings(),
            state_file_path,
            cx,
        )
    })
}

fn sync_switch(cx: &App) -> Option<bool> {
    let settings = cx.global::<SettingsStore>().raw_user_settings()?;
    let settings_sync = settings.content.settings_sync.as_ref();
    let enabled = settings_sync.and_then(|settings_sync| settings_sync.enabled);
    Some(enabled.unwrap_or(false))
}

fn host_label(host_name: Option<String>) -> String {
    host_name
        .map(|name| {
            name.replace(is_stripped_host_label_char, "")
                .trim()
                .chars()
                .take(MAX_HOST_LABEL_CHARS)
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| String::from("Unnamed device"))
}

fn is_stripped_host_label_char(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{FEFF}'
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_label_strips_invisible_unicode_format_chars() {
        let labels = [
            Some(String::from(
                "\u{FEFF} work\u{200B}\u{200F}\u{202A}\u{202E}\u{2060}\u{206F}laptop \u{200D}",
            )),
            Some(String::from(" \u{200B}\u{FEFF} ")),
        ]
        .map(host_label);
        assert_eq!(
            labels,
            [String::from("worklaptop"), String::from("Unnamed device")]
        );
        let prefix = "a".repeat(MAX_HOST_LABEL_CHARS - 1);
        assert_eq!(host_label(Some(format!("{prefix} b"))), prefix);
    }
}
