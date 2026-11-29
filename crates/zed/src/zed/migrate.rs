use anyhow::{Context as _, Result};
use editor::Editor;
use fs::Fs;
use futures::FutureExt as _;
use futures::channel::oneshot;
use gpui::WeakEntity;
use migrator::{migrate_keymap, migrate_settings};
use settings::{KeymapFile, Settings, SettingsStore};
use util::ResultExt;
use workspace::notifications::NotifyTaskExt;

use std::sync::Arc;

use gpui::{Entity, EventEmitter, Global, Task, TextStyle, TextStyleRefinement};
use markdown::{Markdown, MarkdownElement, MarkdownStyle};
use theme_settings::ThemeSettings;
use ui::prelude::*;
use workspace::item::ItemHandle;
use workspace::{ToolbarItemEvent, ToolbarItemLocation, ToolbarItemView, Workspace};

#[derive(Debug, Copy, Clone, PartialEq)]
pub enum MigrationType {
    Keymap,
    Settings,
}

pub struct MigrationBanner {
    workspace: WeakEntity<Workspace>,
    migration_type: Option<MigrationType>,
    should_migrate_task: Option<Task<()>>,
    markdown: Option<Entity<Markdown>>,
}

pub enum MigrationEvent {
    ContentChanged {
        migration_type: MigrationType,
        migrating_in_memory: bool,
    },
}

pub struct MigrationNotification;

impl EventEmitter<MigrationEvent> for MigrationNotification {}

impl MigrationNotification {
    pub fn try_global(cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<GlobalMigrationNotification>()
            .map(|notifier| notifier.0.clone())
    }

    pub fn set_global(notifier: Entity<Self>, cx: &mut App) {
        cx.set_global(GlobalMigrationNotification(notifier));
    }
}

struct GlobalMigrationNotification(Entity<MigrationNotification>);

impl Global for GlobalMigrationNotification {}

impl MigrationBanner {
    pub fn new(workspace: WeakEntity<Workspace>, cx: &mut Context<Self>) -> Self {
        if let Some(notifier) = MigrationNotification::try_global(cx) {
            cx.subscribe(
                &notifier,
                move |migrator_banner, _, event: &MigrationEvent, cx| {
                    migrator_banner.handle_notification(event, cx);
                },
            )
            .detach();
        }
        Self {
            workspace,
            migration_type: None,
            should_migrate_task: None,
            markdown: None,
        }
    }

    fn handle_notification(&mut self, event: &MigrationEvent, cx: &mut Context<Self>) {
        match event {
            MigrationEvent::ContentChanged {
                migration_type,
                migrating_in_memory,
            } => {
                if *migrating_in_memory {
                    self.migration_type = Some(*migration_type);
                    self.show(cx);
                } else {
                    cx.emit(ToolbarItemEvent::ChangeLocation(
                        ToolbarItemLocation::Hidden,
                    ));
                    self.reset(cx);
                };
            }
        }
    }

    fn show(&mut self, cx: &mut Context<Self>) {
        let (file_type, backup_file_name) = match self.migration_type {
            Some(MigrationType::Keymap) => (
                "keymap",
                paths::keymap_backup_file()
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
            ),
            Some(MigrationType::Settings) => (
                "settings",
                paths::settings_backup_file()
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned(),
            ),
            None => return,
        };

        let migration_text = format!(
            "Your {} file uses deprecated settings which can be \
            automatically updated. A backup will be saved to `{}`",
            file_type, backup_file_name
        );

        self.markdown = Some(cx.new(|cx| Markdown::new(migration_text.into(), None, None, cx)));

        cx.emit(ToolbarItemEvent::ChangeLocation(
            ToolbarItemLocation::Secondary,
        ));
        cx.notify();
    }

    fn reset(&mut self, cx: &mut Context<Self>) {
        self.should_migrate_task.take();
        self.migration_type.take();
        self.markdown.take();
        cx.notify();
    }
}

impl EventEmitter<ToolbarItemEvent> for MigrationBanner {}

impl ToolbarItemView for MigrationBanner {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> ToolbarItemLocation {
        self.reset(cx);

        let Some(target) = active_pane_item
            .and_then(|item| item.act_as::<Editor>(cx))
            .and_then(|editor| editor.update(cx, |editor, cx| editor.target_file_abs_path(cx)))
        else {
            return ToolbarItemLocation::Hidden;
        };

        if &target == paths::keymap_file() {
            self.migration_type = Some(MigrationType::Keymap);
            let fs = <dyn Fs>::global(cx);
            let should_migrate = cx.background_spawn(should_migrate_keymap(fs));
            self.should_migrate_task = Some(cx.spawn_in(window, async move |this, cx| {
                if let Ok(true) = should_migrate.await {
                    this.update(cx, |this, cx| {
                        this.show(cx);
                    })
                    .log_err();
                }
            }));
        } else if &target == paths::settings_file() {
            self.migration_type = Some(MigrationType::Settings);
            let fs = <dyn Fs>::global(cx);
            let should_migrate = cx.background_spawn(should_migrate_settings(fs));
            self.should_migrate_task = Some(cx.spawn_in(window, async move |this, cx| {
                if let Ok(true) = should_migrate.await {
                    this.update(cx, |this, cx| {
                        this.show(cx);
                    })
                    .log_err();
                }
            }));
        }

        ToolbarItemLocation::Hidden
    }
}

impl Render for MigrationBanner {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let migration_type = self.migration_type;
        let settings = ThemeSettings::get_global(cx);
        let ui_font_family = settings.ui_font.family.clone();
        let line_height = settings.ui_font_size(cx) * 1.3;
        h_flex()
            .py_1()
            .pl_2()
            .pr_1()
            .justify_between()
            .bg(cx.theme().status().info_background.opacity(0.6))
            .border_1()
            .border_color(cx.theme().colors().border_variant)
            .rounded_sm()
            .child(
                h_flex()
                    .gap_2()
                    .overflow_hidden()
                    .child(
                        Icon::new(IconName::Warning)
                            .size(IconSize::XSmall)
                            .color(Color::Warning),
                    )
                    .child(
                        div()
                            .overflow_hidden()
                            .text_size(TextSize::Default.rems(cx))
                            .max_h(2 * line_height)
                            .when_some(self.markdown.as_ref(), |this, markdown| {
                                this.child(
                                    MarkdownElement::new(
                                        markdown.clone(),
                                        MarkdownStyle {
                                            base_text_style: TextStyle {
                                                color: cx.theme().colors().text,
                                                font_family: ui_font_family,
                                                ..Default::default()
                                            },
                                            inline_code: TextStyleRefinement {
                                                background_color: Some(
                                                    cx.theme().colors().background,
                                                ),
                                                ..Default::default()
                                            },
                                            ..Default::default()
                                        },
                                    )
                                    .into_any_element(),
                                )
                            }),
                    ),
            )
            .child(
                Button::new("backup-and-migrate", "Backup and Update").on_click({
                    let workspace = self.workspace.clone();
                    move |_, window, cx| {
                        let fs = <dyn Fs>::global(cx);
                        let task = match migration_type {
                            Some(MigrationType::Keymap) => {
                                cx.background_spawn(write_keymap_migration(fs.clone()))
                            }
                            Some(MigrationType::Settings) => {
                                enqueue_settings_migration(fs.clone(), cx)
                            }
                            None => unreachable!(),
                        };
                        task.detach_and_notify_err(workspace.clone(), window, cx);
                    }
                }),
            )
            .into_any_element()
    }
}

async fn should_migrate_keymap(fs: Arc<dyn Fs>) -> Result<bool> {
    let old_text = KeymapFile::load_keymap_file(&fs).await?;
    if let Ok(Some(_)) = migrate_keymap(&old_text) {
        return Ok(true);
    };
    Ok(false)
}

async fn should_migrate_settings(fs: Arc<dyn Fs>) -> Result<bool> {
    let old_text = SettingsStore::load_settings(&fs).await?;
    if let Ok(Some(_)) = migrate_settings(&old_text) {
        return Ok(true);
    };
    Ok(false)
}

async fn write_keymap_migration(fs: Arc<dyn Fs>) -> Result<()> {
    let old_text = KeymapFile::load_keymap_file(&fs).await?;
    let Ok(Some(new_text)) = migrate_keymap(&old_text) else {
        return Ok(());
    };
    let keymap_path = paths::keymap_file().as_path();
    if fs.is_file(keymap_path).await {
        fs.atomic_write(paths::keymap_backup_file().to_path_buf(), old_text)
            .await
            .with_context(|| "Failed to create settings backup in home directory".to_string())?;
        let resolved_path = fs
            .canonicalize(keymap_path)
            .await
            .with_context(|| format!("Failed to canonicalize keymap path {:?}", keymap_path))?;
        fs.atomic_write(resolved_path.clone(), new_text)
            .await
            .with_context(|| format!("Failed to write keymap to file {:?}", resolved_path))?;
    } else {
        fs.atomic_write(keymap_path.to_path_buf(), new_text)
            .await
            .with_context(|| format!("Failed to write keymap to file {:?}", keymap_path))?;
    }
    Ok(())
}

const MAX_SETTINGS_MIGRATION_ATTEMPTS: usize = 3;

pub(super) fn enqueue_settings_migration(fs: Arc<dyn Fs>, cx: &mut App) -> Task<Result<()>> {
    let (result_tx, result_rx) = oneshot::channel::<Result<()>>();
    cx.global::<SettingsStore>()
        .enqueue_settings_file_job(move |cx| {
            async move {
                let result = cx.background_spawn(write_settings_migration(fs)).await;
                result_tx.send(result).ok();
                Ok(())
            }
            .boxed_local()
        });
    cx.background_spawn(async move {
        result_rx
            .await
            .context("the settings migration job was dropped")?
    })
}

pub(super) async fn write_settings_migration(fs: Arc<dyn Fs>) -> Result<()> {
    let settings_path = paths::settings_file().as_path();
    for _ in 0..MAX_SETTINGS_MIGRATION_ATTEMPTS {
        let (expected_bytes, old_text, existed) = match fs.load(settings_path).await {
            Ok(text) => (Some(text.as_bytes().to_vec()), text, true),
            Err(error)
                if error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
            {
                (
                    None,
                    settings::initial_user_settings_content().to_string(),
                    false,
                )
            }
            Err(error) => return Err(error),
        };
        let Some(new_text) = migrate_settings(&old_text)? else {
            return Ok(());
        };
        settings_sync::ensure_migration_keeps_exclusions(&old_text, &new_text)?;
        let _write_lock = settings::lock_settings_write(fs.as_ref()).await?;
        if existed {
            let current_bytes = match fs.load_bytes(settings_path).await {
                Ok(bytes) => Some(bytes),
                Err(error)
                    if error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) =>
                {
                    None
                }
                Err(error) => return Err(error),
            };
            if current_bytes != expected_bytes {
                continue;
            }
            fs.atomic_write(paths::settings_backup_file().to_path_buf(), old_text)
                .await
                .with_context(|| {
                    String::from("Failed to create settings backup in home directory")
                })?;
        }
        let written = fs
            .atomic_write_if_unchanged(
                settings_path,
                expected_bytes.as_deref(),
                new_text.as_bytes(),
            )
            .await
            .with_context(|| format!("Failed to write settings to file {settings_path:?}"))?;
        if written {
            return Ok(());
        }
    }
    anyhow::bail!("The settings file changed while it was updated, try again")
}

#[cfg(test)]
mod tests {
    use fs::FakeFs;
    use gpui::TestAppContext;
    use serde_json::json;

    use super::*;

    const LEGACY_SETTINGS: &str = r#"{
  "context_servers": {
    "a": {
      "command": {
        "path": "server",
        "args": []
      }
    }
  }
}"#;

    #[gpui::test]
    async fn test_settings_migration_refuses_exclusion_leak_and_parse_error(
        cx: &mut TestAppContext,
    ) {
        let fs = FakeFs::new(cx.executor());
        let legacy_text = serde_json::to_string_pretty(&json!({
            "settings_sync": { "exclude": ["/context_servers/private/command/args"] },
            "context_servers": {
                "private": { "command": { "path": "server", "args": ["--token=SECRET"] } }
            }
        }))
        .unwrap();
        fs.insert_tree(
            paths::config_dir(),
            json!({ "settings.json": legacy_text.clone() }),
        )
        .await;

        let migrated_text = migrate_settings(&legacy_text).unwrap().unwrap();
        let refusal =
            settings_sync::ensure_migration_keeps_exclusions(&legacy_text, &migrated_text);
        assert_eq!(
            (
                write_settings_migration(fs.clone())
                    .await
                    .map_err(|error| error.to_string()),
                fs.load(paths::settings_file()).await.unwrap(),
                fs.is_file(paths::settings_backup_file()).await,
            ),
            (
                refusal.map_err(|error| error.to_string()),
                legacy_text,
                false,
            )
        );

        let invalid_settings = r#"{ "theme": "#;
        fs.insert_file(paths::settings_file(), invalid_settings.as_bytes().to_vec())
            .await;
        assert!(write_settings_migration(fs.clone()).await.is_err());
        assert_eq!(
            (
                fs.load(paths::settings_file()).await.unwrap(),
                fs.is_file(paths::settings_backup_file()).await,
            ),
            (invalid_settings.to_string(), false)
        );
    }

    #[gpui::test(iterations = 20)]
    async fn test_settings_migration_preserves_concurrent_save_and_handles_overlap(
        cx: &mut TestAppContext,
    ) {
        let fs = FakeFs::new(cx.executor());
        let existing_backup = r#"{ "theme": "Saved Backup" }"#;
        let saved_text = r#"{ "theme": "One Dark" }"#;
        fs.insert_tree(
            paths::config_dir(),
            json!({
                "settings.json": LEGACY_SETTINGS,
                "settings_backup.json": existing_backup,
            }),
        )
        .await;

        let migration = cx.background_spawn(write_settings_migration(fs.clone()));
        let save = cx.background_spawn({
            let fs = fs.clone();
            async move {
                fs.atomic_write(paths::settings_file().clone(), saved_text.to_string())
                    .await
            }
        });
        let (migrated, saved) = futures::join!(migration, save);
        migrated.unwrap();
        saved.unwrap();
        assert_eq!(fs.load(paths::settings_file()).await.unwrap(), saved_text);
        let final_backup = fs.load(paths::settings_backup_file()).await.unwrap();
        assert!(final_backup == existing_backup || final_backup == LEGACY_SETTINGS);

        fs.insert_file(paths::settings_file(), LEGACY_SETTINGS.as_bytes().to_vec())
            .await;
        let (first, second) = futures::join!(
            cx.background_spawn(write_settings_migration(fs.clone())),
            cx.background_spawn(write_settings_migration(fs.clone())),
        );
        assert_eq!(
            (
                first.map_err(|error| error.to_string()),
                second.map_err(|error| error.to_string()),
                fs.load(paths::settings_file()).await.unwrap(),
                fs.load(paths::settings_backup_file()).await.unwrap(),
            ),
            (
                Ok(()),
                Ok(()),
                migrate_settings(LEGACY_SETTINGS).unwrap().unwrap(),
                LEGACY_SETTINGS.to_string(),
            )
        );
    }

    #[gpui::test]
    async fn test_enqueue_settings_migration_serializes_with_settings_store_updates(
        cx: &mut TestAppContext,
    ) {
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            paths::config_dir(),
            json!({ "settings.json": LEGACY_SETTINGS }),
        )
        .await;
        cx.update(|cx| {
            let mut store = SettingsStore::test(cx);
            store.set_user_settings(LEGACY_SETTINGS, cx).unwrap();
            cx.set_global(store);
        });

        let (migration, update) = cx.update(|cx| {
            let migration = enqueue_settings_migration(fs.clone(), cx);
            let update = cx
                .global::<SettingsStore>()
                .update_settings_file_with_completion(fs.clone(), |settings, _| {
                    settings.vim_mode = Some(true);
                });
            (migration, update)
        });
        migration.await.unwrap();
        update.await.unwrap().unwrap();

        let final_text = fs.load(paths::settings_file()).await.unwrap();
        let parsed = serde_json::from_str::<serde_json::Value>(&final_text).unwrap();
        assert_eq!(
            (
                parsed.get("vim_mode"),
                parsed
                    .pointer("/context_servers/a/command")
                    .and_then(|value| value.as_str()),
                fs.load(paths::settings_backup_file()).await.unwrap(),
            ),
            (
                Some(&json!(true)),
                Some("server"),
                LEGACY_SETTINGS.to_string(),
            )
        );
    }
}
