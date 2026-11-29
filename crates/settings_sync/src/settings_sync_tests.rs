use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use cloud_api_client::{
    JoinSyncedSettingsGroupBody, SYNCED_SETTINGS_KIND_SETTINGS, SyncedSettings,
    SyncedSettingsErasureScope, SyncedSettingsGroupTarget, SyncedSettingsPathProvenance,
    UpdateSyncedSettingsBody, UpdateSyncedSettingsHostBody, UpdateSyncedSettingsResult,
};
use feature_flags::{
    FeatureFlag as _, FeatureFlagAppExt as _, FeatureFlagsSettings, SettingsSyncFeatureFlag,
};
use fs::{FakeFs, Fs as _};
use futures::FutureExt as _;
use futures::channel::oneshot;
use gpui::{AppContext as _, Entity, Task, TestAppContext};
use http_client::StatusCode;
use parking_lot::Mutex;
use serde_json::json;
use settings::SettingsStore;

use crate::classifier::DocumentClassifier;
use crate::engine::{
    Conflict, ConflictResolution, FirstSyncChoice, FirstSyncPreview, MAX_PENDING_PUSHES,
    MAX_PUSH_ATTEMPTS, PauseReason, PendingApply, PendingDecision, PendingPush, PreviewChange,
    SYNC_DEBOUNCE, SettingsSyncEngine, SettingsSyncEvent, SyncActivity, SyncBase, SyncState,
    SyncedDocument, sha256_hex, write_pre_apply_backup,
};
use crate::merge::{
    BUILT_IN_EXCLUSIONS, ExclusionPattern, ExclusionSet, MAX_EXCLUSION_BYTES, MAX_EXCLUSIONS,
    PathMap, apply_target_to_text, flatten_doc, invalid_exclusion_list, is_valid_exclusion_pointer,
    merge_three_way, merge_three_way_with_classifier, partial_exclusion, unflatten,
};
use crate::server::{
    FAKE_ACCOUNT_ID, FakeRequest, FakeSettingsSyncBackend, FakeSettingsSyncServer,
    SettingsSyncServer as _,
};
use crate::strategy::ensure_migration_keeps_exclusions;
use crate::sync_path::SyncPath;

const STRIP_PARITY_TABLE: &str = r#"[
  {
    "document": {"theme": "One Dark", "tab_size": 4},
    "pointers": ["/tab_size"],
    "stored_document": {"theme": "One Dark"}
  },
  {
    "document": {"terminal": {"env": {"TOKEN": "secret"}, "font_size": 12}, "theme": "One Dark"},
    "pointers": ["/terminal/env"],
    "stored_document": {"terminal": {"font_size": 12}, "theme": "One Dark"}
  },
  {
    "document": {"terminal": {"env": {"TOKEN": "secret"}}, "theme": "One Dark"},
    "pointers": ["/terminal/env"],
    "stored_document": {"terminal": {}, "theme": "One Dark"}
  },
  {
    "document": {"a/b": {"~c": 1, "d": 2}},
    "pointers": ["/a~1b/~0c"],
    "stored_document": {"a/b": {"d": 2}}
  },
  {
    "document": {"lsp": {"env": {"KEEP": "1"}, "gopls": {"env": {"A": "2"}, "nested": {"env": {"KEEP": "3"}}}}},
    "pointers": ["/lsp/*/env"],
    "stored_document": {"lsp": {"env": {"KEEP": "1"}, "gopls": {"nested": {"env": {"KEEP": "3"}}}}}
  },
  {
    "document": {"file_types": {"JSON": ["*.json", "*.jsonc"], "Rust": ["*.rs"]}},
    "pointers": ["/file_types/JSON/0"],
    "stored_document": {"file_types": {"Rust": ["*.rs"]}}
  },
  {
    "document": {"terminal": {"font_size": 12}},
    "pointers": ["/terminal/font_size/unit", "/does_not_exist/child"],
    "stored_document": {"terminal": {"font_size": 12}}
  },
  {
    "document": {"terminal": {"env": {"TOKEN": "secret"}, "shell": "zsh"}, "theme": "One Dark"},
    "pointers": ["/terminal", "/terminal/env"],
    "stored_document": {"theme": "One Dark"}
  },
  {
    "document": {"café": {"line\nbreak": 1, "keep": 2}},
    "pointers": ["/café/line\nbreak"],
    "stored_document": {"café": {"keep": 2}}
  },
  {
    "document": {"settings_sync": {"enabled": true, "exclude": ["/"]}, "theme": "One Dark"},
    "pointers": ["/"],
    "stored_document": {"settings_sync": {"exclude": ["/"]}}
  },
  {
    "document": {"settings_sync": {"enabled": true, "exclude": ["/settings_sync"]}, "theme": "One Dark"},
    "pointers": ["/settings_sync"],
    "stored_document": {"settings_sync": {"exclude": ["/settings_sync"]}, "theme": "One Dark"}
  }
]"#;

#[test]
fn test_flatten_and_whole_float_normalization() {
    let classifier = DocumentClassifier::for_user_settings();
    let doc = json!({
        "buffer_font_size": 15,
        "macos": { "buffer_font_size": 16 },
        "windows": { "buffer_font_size": 14 },
        "languages": {
            "Rust": {
                "tab_size": 4,
                "formatter": { "external": { "command": "rustfmt", "arguments": [] } }
            }
        },
        "profiles": { "Presenting": { "settings": { "buffer_font_size": 22 } } },
        "agent": {
            "default_model": { "provider": "anthropic", "model": "m1" },
            "profiles": { "review": { "name": "Review", "tools": { "terminal": true } } }
        },
        "some_future_setting": { "nested": { "a": 1 } },
        "ui_font_fallbacks": ["Menlo", "Monaco"],
    });
    let paths = flatten_doc(&classifier, &doc);
    assert_eq!(unflatten(&paths), doc);
    assert_eq!(
        paths
            .iter()
            .map(|(path, value)| (path.to_string(), value.clone()))
            .collect::<Vec<_>>(),
        Vec::from([
            (
                String::from("/agent/default_model"),
                json!({ "provider": "anthropic", "model": "m1" })
            ),
            (
                String::from("/agent/profiles/review"),
                json!({ "name": "Review", "tools": { "terminal": true } })
            ),
            (String::from("/buffer_font_size"), json!(15)),
            (
                String::from("/languages/Rust/formatter"),
                json!({ "external": { "command": "rustfmt", "arguments": [] } })
            ),
            (String::from("/languages/Rust/tab_size"), json!(4)),
            (String::from("/macos/buffer_font_size"), json!(16)),
            (
                String::from("/profiles/Presenting/settings/buffer_font_size"),
                json!(22)
            ),
            (
                String::from("/some_future_setting"),
                json!({ "nested": { "a": 1 } })
            ),
            (
                String::from("/ui_font_fallbacks"),
                json!(["Menlo", "Monaco"])
            ),
            (String::from("/windows/buffer_font_size"), json!(14)),
        ])
    );

    let float_doc = json!({
        "some_future_setting": {
            "numbers": [1e16, -1e16, 5.0, 9999999999999998.0, 1e20, -1e19, 1.5]
        }
    });
    assert_eq!(
        flatten_doc(&classifier, &float_doc).get(&SyncPath::from_segments(["some_future_setting"])),
        Some(&json!({
            "numbers": [
                10000000000000000u64,
                -10000000000000000i64,
                5u64,
                9999999999999998u64,
                1e20,
                -1e19,
                1.5
            ]
        }))
    );
}

#[test]
fn test_merge_three_way_truth_table_and_structural_conflicts() {
    let base = path_map(&[
        ("/unchanged", json!(1)),
        ("/local_edit", json!(1)),
        ("/remote_edit", json!(1)),
        ("/same_edit", json!(1)),
        ("/true_conflict", json!(1)),
        ("/local_delete", json!(1)),
        ("/remote_delete", json!(1)),
        ("/delete_vs_remote_edit", json!(1)),
        ("/local_edit_vs_remote_delete", json!(1)),
        ("/both_deleted", json!(1)),
    ]);
    let local = path_map(&[
        ("/unchanged", json!(1)),
        ("/local_edit", json!(2)),
        ("/remote_edit", json!(1)),
        ("/same_edit", json!(9)),
        ("/true_conflict", json!(2)),
        ("/remote_delete", json!(1)),
        ("/local_edit_vs_remote_delete", json!(2)),
        ("/local_add", json!(10)),
        ("/same_add", json!(11)),
        ("/add_conflict", json!(12)),
    ]);
    let remote = path_map(&[
        ("/unchanged", json!(1)),
        ("/local_edit", json!(1)),
        ("/remote_edit", json!(3)),
        ("/same_edit", json!(9)),
        ("/true_conflict", json!(3)),
        ("/local_delete", json!(1)),
        ("/delete_vs_remote_edit", json!(3)),
        ("/remote_add", json!(20)),
        ("/same_add", json!(11)),
        ("/add_conflict", json!(22)),
    ]);

    let result = merge_three_way(&base, &local, &remote);
    assert_eq!(
        result.merged,
        path_map(&[
            ("/unchanged", json!(1)),
            ("/local_edit", json!(2)),
            ("/remote_edit", json!(3)),
            ("/same_edit", json!(9)),
            ("/true_conflict", json!(3)),
            ("/delete_vs_remote_edit", json!(3)),
            ("/local_add", json!(10)),
            ("/remote_add", json!(20)),
            ("/same_add", json!(11)),
            ("/add_conflict", json!(22)),
        ])
    );
    assert_eq!(
        result.conflicts,
        sync_paths(&[
            "/add_conflict",
            "/delete_vs_remote_edit",
            "/local_edit_vs_remote_delete",
            "/true_conflict",
        ])
    );

    let local_nested = path_map(&[("/telemetry/metrics", json!(false)), ("/keep", json!(1))]);
    let remote_scalar = path_map(&[("/telemetry", json!(null))]);
    let forward = merge_three_way(&PathMap::default(), &local_nested, &remote_scalar);
    assert_eq!(
        (forward.merged, forward.conflicts),
        (
            path_map(&[("/telemetry", json!(null)), ("/keep", json!(1))]),
            sync_paths(&["/telemetry/metrics"]),
        )
    );
    let reverse = merge_three_way(&PathMap::default(), &remote_scalar, &local_nested);
    assert_eq!(
        (reverse.merged, reverse.conflicts),
        (
            path_map(&[("/telemetry/metrics", json!(false)), ("/keep", json!(1))]),
            sync_paths(&["/telemetry"]),
        )
    );
}

#[test]
fn test_merge_map_key_rename_and_platform_blocks() {
    let classifier = DocumentClassifier::for_user_settings();
    let base = flatten_doc(
        &classifier,
        &json!({
            "profiles": {
                "Presenting": { "settings": { "buffer_font_size": 22 } }
            },
            "macos": { "buffer_font_size": 15 },
            "windows": { "buffer_font_size": 14 },
            "linux": { "buffer_font_size": 13 }
        }),
    );
    let renamed = flatten_doc(
        &classifier,
        &json!({
            "profiles": {
                "Demo": { "settings": { "buffer_font_size": 22 } }
            },
            "macos": { "buffer_font_size": 17 },
            "windows": { "buffer_font_size": 14 },
            "linux": { "buffer_font_size": 13 }
        }),
    );
    let edited = flatten_doc(
        &classifier,
        &json!({
            "profiles": {
                "Presenting": { "settings": { "buffer_font_size": 22, "vim_mode": true } }
            },
            "macos": { "buffer_font_size": 15 },
            "windows": { "buffer_font_size": 16 },
            "linux": { "buffer_font_size": 13 }
        }),
    );

    let local_renamed =
        merge_three_way_with_classifier(&classifier, &base, &renamed, &renamed, &edited);
    assert_eq!(
        local_renamed.conflicts,
        sync_paths(&[
            "/profiles/Presenting/settings/buffer_font_size",
            "/profiles/Presenting/settings/vim_mode",
        ])
    );
    assert_eq!(
        unflatten(&local_renamed.merged),
        json!({
            "profiles": {
                "Demo": { "settings": { "buffer_font_size": 22 } },
                "Presenting": { "settings": { "buffer_font_size": 22, "vim_mode": true } }
            },
            "macos": { "buffer_font_size": 17 },
            "windows": { "buffer_font_size": 16 },
            "linux": { "buffer_font_size": 13 }
        })
    );

    let remote_renamed =
        merge_three_way_with_classifier(&classifier, &base, &edited, &edited, &renamed);
    assert_eq!(remote_renamed.conflicts, local_renamed.conflicts);
    assert_eq!(
        unflatten(&remote_renamed.merged),
        json!({
            "profiles": {
                "Demo": { "settings": { "buffer_font_size": 22 } }
            },
            "macos": { "buffer_font_size": 17 },
            "windows": { "buffer_font_size": 16 },
            "linux": { "buffer_font_size": 13 }
        })
    );
}

#[test]
fn test_apply_target_preserves_comments_key_order_and_formatting() {
    let classifier = DocumentClassifier::for_user_settings();
    let original = indoc::indoc! {r#"
        {
          // Keep header comment
          "theme": "One Dark",
          "buffer_font_size": 15,
          "terminal": {
            // Keep nested comment
            "font_size": 12
          },
          "tab_size": 2
        }
    "#};
    let current = flatten_doc(
        &classifier,
        &settings_json::parse_json_with_comments(original).unwrap(),
    );
    let mut target = current.clone();
    target.insert(SyncPath::from_segments(["buffer_font_size"]), json!(17));
    target.remove(&SyncPath::from_segments(["tab_size"]));
    target.insert(SyncPath::from_segments(["vim_mode"]), json!(true));
    target.remove(&SyncPath::from_segments(["terminal", "font_size"]));
    target.insert(SyncPath::from_segments(["terminal"]), json!({}));

    let updated = apply_target_to_text(&classifier, original, &current, &target).unwrap();
    let expected = indoc::indoc! {r#"
        {
          "vim_mode": true,
          // Keep header comment
          "theme": "One Dark",
          "buffer_font_size": 17,
          "terminal": {
            // Keep nested comment
            
          }
        }
    "#};
    assert_eq!(updated, expected);
}

#[test]
fn test_exclusions_strip_and_restore_without_touching_local_values() {
    let classifier = DocumentClassifier::for_user_settings();
    let local_doc = json!({
        "settings_sync": {
            "enabled": true,
            "exclude": ["/theme", "/lsp/*/settings"]
        },
        "proxy": "http://corp.local:8080",
        "terminal": {
            "env": { "SECRET": "local-token" },
            "font_size": 13
        },
        "theme": "Local Theme",
        "lsp": {
            "rust-analyzer": {
                "binary": { "env": { "RUST_LOG": "debug" } },
                "settings": { "check": { "command": "clippy" } },
                "initialization_options": { "cargo": { "allFeatures": true } }
            }
        },
        "tab_size": 2
    });
    let remote_doc = json!({
        "settings_sync": {
            "exclude": ["/theme", "/lsp/*/settings"]
        },
        "proxy": "http://remote.invalid:9000",
        "terminal": {
            "env": { "SECRET": "remote-token" },
            "font_size": 15
        },
        "theme": "Remote Theme",
        "lsp": {
            "rust-analyzer": {
                "settings": { "check": { "command": "check" } },
                "initialization_options": { "cargo": { "allFeatures": false } }
            }
        },
        "tab_size": 4
    });

    let mut exclusions = ExclusionSet::built_in();
    exclusions.extend_from_doc(&local_doc);

    let local_full = flatten_doc(&classifier, &local_doc);
    let mut local_stripped = local_full.clone();
    exclusions.strip(&mut local_stripped);
    let mut remote_stripped = flatten_doc(&classifier, &remote_doc);
    exclusions.strip_remote(&mut remote_stripped);

    assert_eq!(
        unflatten(&local_stripped),
        json!({
            "settings_sync": { "exclude": ["/theme", "/lsp/*/settings"] },
            "terminal": { "font_size": 13 },
            "lsp": {
                "rust-analyzer": {
                    "initialization_options": { "cargo": { "allFeatures": true } }
                }
            },
            "tab_size": 2
        })
    );
    assert_eq!(
        unflatten(&remote_stripped),
        json!({
            "settings_sync": { "exclude": ["/theme", "/lsp/*/settings"] },
            "terminal": { "font_size": 15 },
            "lsp": {
                "rust-analyzer": {
                    "initialization_options": { "cargo": { "allFeatures": false } }
                }
            },
            "tab_size": 4
        })
    );

    let base = local_stripped.clone();
    let merged = merge_three_way(&base, &local_stripped, &remote_stripped);
    let (restored, dropped) = exclusions.restore_reporting_drops(&local_full, &merged.merged);
    assert_eq!(dropped, Vec::new());
    assert_eq!(
        unflatten(&restored),
        json!({
            "settings_sync": {
                "enabled": true,
                "exclude": ["/theme", "/lsp/*/settings"]
            },
            "proxy": "http://corp.local:8080",
            "terminal": {
                "env": { "SECRET": "local-token" },
                "font_size": 15
            },
            "theme": "Local Theme",
            "lsp": {
                "rust-analyzer": {
                    "binary": { "env": { "RUST_LOG": "debug" } },
                    "settings": { "check": { "command": "clippy" } },
                    "initialization_options": { "cargo": { "allFeatures": false } }
                }
            },
            "tab_size": 4
        })
    );

    let split_checks = [
        "/tab_size/unit",
        "/command_aliases/W/0",
        "/profiles/Work/settings/terminal/shell/program",
        "/language_models/openai_compatible/corp/api_url",
        "/lsp/ra/settings/python/venv",
        "/some_future_setting/nested/token",
    ]
    .map(|pointer| {
        classifier
            .setting_split_by(&SyncPath::parse(pointer).unwrap())
            .map(|covering| covering.to_string())
    });
    assert_eq!(
        split_checks.each_ref().map(|item| item.as_deref()),
        [
            Some("/tab_size"),
            Some("/command_aliases/W"),
            Some("/profiles/Work/settings/terminal/shell"),
            Some("/language_models/openai_compatible/corp"),
            None,
            None,
        ]
    );

    assert_eq!(
        partial_exclusion(
            &classifier,
            &json!({ "settings_sync": { "exclude": ["/tab_size/unit"] } })
        ),
        Some(String::from(
            "/settings_sync/exclude holds \"/tab_size/unit\", which excludes only a part of a setting; exclude the whole setting with \"/tab_size\" instead"
        ))
    );
    assert_eq!(
        partial_exclusion(
            &classifier,
            &json!({ "settings_sync": { "exclude": ["/tab_size"] } })
        ),
        None
    );

    assert_eq!(
        [
            is_valid_exclusion_pointer("/"),
            is_valid_exclusion_pointer("/terminal/env"),
            is_valid_exclusion_pointer("/a~1b/~0c"),
            is_valid_exclusion_pointer("/bad~2escape"),
            is_valid_exclusion_pointer("/leading/ space"),
            is_valid_exclusion_pointer(""),
        ],
        [true, true, true, false, false, false]
    );
    assert_eq!(
        invalid_exclusion_list(&json!({ "settings_sync": "bad" })),
        Some(String::from("/settings_sync must be an object"))
    );
    assert_eq!(
        invalid_exclusion_list(&json!({ "settings_sync": { "exclude": "bad" } })),
        Some(String::from(
            "/settings_sync/exclude must be a list of exclusions"
        ))
    );
    assert_eq!(
        invalid_exclusion_list(&json!({ "settings_sync": { "exclude": ["/bad~2escape"] } })),
        Some(String::from(
            r#"/settings_sync/exclude holds "/bad~2escape", which is not a valid exclusion"#
        ))
    );
    assert_eq!(
        invalid_exclusion_list(&json!({
            "macos": { "settings_sync": { "exclude": ["/theme"] } }
        })),
        Some(String::from(
            "/macos holds a list of sync exclusions, move its entries to /settings_sync/exclude"
        ))
    );
    assert!(MAX_EXCLUSIONS > BUILT_IN_EXCLUSIONS.len());
    assert!(MAX_EXCLUSION_BYTES >= 64 * 1024);
}

#[test]
fn test_exclusions_strip_parity_matrix() {
    let rows = serde_json::from_str::<Vec<serde_json::Value>>(STRIP_PARITY_TABLE).unwrap();
    let stored_documents = rows
        .iter()
        .map(|row| {
            let mut exclusions = ExclusionSet::default();
            for pointer in row["pointers"].as_array().unwrap() {
                exclusions.insert(ExclusionPattern::parse(pointer.as_str().unwrap()).unwrap());
            }
            let mut document = row["document"].clone();
            exclusions.remove_from_doc(&mut document);
            document
        })
        .collect::<Vec<_>>();
    assert_eq!(
        stored_documents,
        rows.iter()
            .map(|row| row["stored_document"].clone())
            .collect::<Vec<_>>()
    );
}

#[test]
fn test_changing_built_in_exclusions_or_migrations_requires_schema_epoch_bump() {
    let rendered = BUILT_IN_EXCLUSIONS
        .iter()
        .map(|segments| format!("/{}", segments.join("/")))
        .collect::<Vec<_>>();
    assert_eq!(
        (
            rendered.iter().map(String::as_str).collect::<Vec<_>>(),
            crate::NON_MIGRATION_SCHEMA_EPOCH_BUMPS,
            migrator::settings_migrations_count(),
            crate::MIGRATION_SCHEMA_EPOCH_BUMPS,
        ),
        (
            Vec::from([
                "/settings_sync/enabled",
                "/proxy",
                "/edit_predictions/copilot/proxy",
                "/edit_predictions/copilot/proxy_no_verify",
                "/server_url",
                "/credentials_url",
                "/ssh_connections",
                "/wsl_connections",
                "/dev_container_connections",
                "/audio/experimental.input_audio_device",
                "/audio/experimental.output_audio_device",
                "/terminal/env",
                "/lsp/*/binary/env",
                "/dap/*/env",
                "/context_servers/*/env",
                "/context_servers/*/command/env",
                "/context_servers/*/headers",
                "/context_servers/*/oauth",
                "/context_servers/*/settings",
                "/agent_servers/*/env",
                "/language_models/anthropic/custom_headers",
                "/language_models/bedrock/custom_headers",
                "/language_models/deepseek/custom_headers",
                "/language_models/google/custom_headers",
                "/language_models/llama.cpp/custom_headers",
                "/language_models/lmstudio/api_key",
                "/language_models/lmstudio/custom_headers",
                "/language_models/mistral/custom_headers",
                "/language_models/ollama/custom_headers",
                "/language_models/opencode/custom_headers",
                "/language_models/open_router/custom_headers",
                "/language_models/openai/custom_headers",
                "/language_models/vercel_ai_gateway/custom_headers",
                "/language_models/x_ai/custom_headers",
                "/language_models/openai_compatible/*/custom_headers",
                "/language_models/anthropic_compatible/*/custom_headers",
            ]),
            9,
            39,
            39,
        ),
        "the built-in exclusions or the settings migrations changed: raise \
         NON_MIGRATION_SCHEMA_EPOCH_BUMPS for an exclusion change and \
         MIGRATION_SCHEMA_EPOCH_BUMPS for a migration change, never lower either one, \
         then update this test"
    );
}

#[test]
fn test_migration_exclusion_guard() {
    let check = |legacy_text: &str| {
        let migrated_text = migrator::migrate_settings(legacy_text).unwrap().unwrap();
        ensure_migration_keeps_exclusions(legacy_text, &migrated_text)
            .map_err(|error| error.to_string())
    };
    let refusal = |paths: &str| {
        Err(format!(
            "the result of this update at {paths} depends on settings excluded from the sync, and settings_sync.exclude does not cover these paths; add them to the list (a parent path covers them too) or remove the deprecated settings that the list excludes, save the file and update again"
        ))
    };

    let duplicated_key_text = indoc::indoc! {r#"
        {
          "relative_line_numbers": true,
          "relative_line_numbers": false
        }
    "#};
    assert_eq!(check(duplicated_key_text), Ok(()));

    let leaking_text = indoc::indoc! {r#"
        {
          "settings_sync": {
            "exclude": [
              // Tokens.
              "/context_servers/private/command/args"
            ]
          },
          "context_servers": {
            "private": {
              "command": {
                "path": "server",
                "args": ["--token=SECRET"]
              }
            }
          }
        }
    "#};
    assert_eq!(
        check(leaking_text),
        refusal(r#""/context_servers/private""#)
    );

    let escaped_key_text = indoc::indoc! {r#"
        {
          "settings_sync": { "exclude": ["/buffer_font_size"] },
          "workspace ": { "\u0072estore_on_startup": "welcome" },
          "features": { "inline_completion_provider": "copilot" }
        }
    "#};
    assert_eq!(check(escaped_key_text), Ok(()));

    let covered_text = serde_json::to_string_pretty(&json!({
        "settings_sync": {
            "exclude": [
                "/context_servers/a/command/args",
                "/context_servers/a/command/env",
                "/context_servers/a/args"
            ]
        },
        "context_servers": {
            "a": {
                "command": {
                    "path": "server",
                    "args": ["--token=SECRET"],
                    "env": { "TOKEN": "SECRET" }
                }
            }
        }
    }))
    .unwrap();
    assert_eq!(check(&covered_text), Ok(()));
}

#[gpui::test]
async fn test_consent_flow_and_disable_keeps_cloud_copy(cx: &mut TestAppContext) {
    init_test(cx);
    set_switch_in_store(false, cx);
    let server = FakeSettingsSyncServer::new();
    let (fs, settings_path, state_path) = insert_device_files(
        "consent-flow",
        r#"{"tab_size":4,"settings_sync":{"enabled":false}}"#,
        cx,
    )
    .await;
    let device = make_device_at(server.clone(), fs, settings_path, state_path, cx);
    settle(cx);
    assert_eq!(device.activity(cx), SyncActivity::Off);
    assert_eq!(device.pending_decision(cx), None);
    assert_eq!(server.fetch_count(), 0);
    assert_eq!(server.doc(), None);

    set_switch_in_store(true, cx);
    device.write_settings(tab_size_settings(4)).await;
    device.handle_inputs_changed(cx);
    settle(cx);
    assert_eq!(device.activity(cx), SyncActivity::WaitingForDecision);
    assert_eq!(
        device.pending_decision(cx),
        Some(PendingDecision::Consent {
            account_id: FAKE_ACCOUNT_ID,
        })
    );
    assert_eq!(server.fetch_count(), 0);

    device.accept_consent(FAKE_ACCOUNT_ID, cx).await;
    settle(cx);
    let preview = device.first_sync_preview(cx);
    assert_eq!(
        preview.choices(),
        Vec::from([FirstSyncChoice::ReplaceRemote])
    );
    device.choose_first_sync(preview, FirstSyncChoice::ReplaceRemote, cx);
    settle(cx);
    assert_eq!(device.activity(cx), SyncActivity::On);
    assert_eq!(server.doc().unwrap().doc, json!({ "tab_size": 4 }));

    set_switch_in_store(false, cx);
    device
        .write_settings(r#"{"tab_size":8,"settings_sync":{"enabled":false}}"#)
        .await;
    device.handle_inputs_changed(cx);
    settle(cx);
    assert_eq!(device.activity(cx), SyncActivity::Off);
    assert_eq!(server.doc().unwrap().doc, json!({ "tab_size": 4 }));

    set_switch_in_store(true, cx);
    device.write_settings(tab_size_settings(8)).await;
    device.handle_inputs_changed(cx);
    settle(cx);
    assert_eq!(device.activity(cx), SyncActivity::On);
    assert_eq!(server.doc().unwrap().doc, json!({ "tab_size": 8 }));
}

#[gpui::test]
async fn test_join_group_picker_and_start_independent(cx: &mut TestAppContext) {
    init_test(cx);
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let primary_server = FakeSettingsSyncServer::in_group(backend.clone(), "work");
    primary_server.set_doc(seeded_doc(
        1,
        crate::settings_schema_epoch(),
        json!({ "buffer_font_size": 18 }),
    ));

    let joining_server = FakeSettingsSyncServer::unregistered(backend.clone());
    let joining_device =
        make_consented_device(&joining_server, "join-existing", &tab_size_settings(4), cx).await;
    settle(cx);
    let PendingDecision::JoinGroup { account_id, hosts } =
        joining_device.pending_decision(cx).unwrap()
    else {
        panic!("expected join group decision");
    };
    assert_eq!(account_id, FAKE_ACCOUNT_ID);
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0].group_id, "work");

    joining_device.join_group("work", cx).await;
    settle(cx);
    let preview = joining_device.first_sync_preview(cx);
    assert_eq!(preview.group_id, "work");
    joining_device.choose_first_sync(preview, FirstSyncChoice::Merge, cx);
    settle(cx);
    assert_eq!(
        joining_device.settings_json().await,
        json!({
            "buffer_font_size": 18,
            "tab_size": 4,
            "settings_sync": { "enabled": true }
        })
    );

    let independent_server = FakeSettingsSyncServer::unregistered(backend);
    let independent_device = make_consented_device(
        &independent_server,
        "start-independent",
        DEFAULT_SETTINGS,
        cx,
    )
    .await;
    settle(cx);
    assert_eq!(
        independent_device.activity(cx),
        SyncActivity::WaitingForDecision
    );
    let joined_host = independent_device
        .engine
        .update(cx, |engine, cx| {
            engine.join_group(
                FAKE_ACCOUNT_ID,
                SyncedSettingsGroupTarget::New,
                String::from("personal"),
                cx,
            )
        })
        .await
        .unwrap();
    assert_ne!(joined_host.group_id, "work");
    settle(cx);
    let independent_preview = independent_device.first_sync_preview(cx);
    assert_eq!(independent_preview.group_id, joined_host.group_id);
    independent_device.choose_first_sync(independent_preview, FirstSyncChoice::ReplaceRemote, cx);
    settle(cx);
    assert_eq!(
        independent_server.doc().unwrap().doc,
        json!({ "tab_size": 2 })
    );
    assert_eq!(
        primary_server.doc().unwrap().doc,
        json!({ "buffer_font_size": 18, "tab_size": 4 })
    );
}

#[gpui::test]
async fn test_first_sync_choices_merge_replace_local_and_replace_remote(cx: &mut TestAppContext) {
    init_test(cx);
    let schema_epoch = crate::settings_schema_epoch();
    let local_text = r#"{"tab_size":2,"theme":"Local","settings_sync":{"enabled":true}}"#;
    let remote_doc = json!({ "buffer_font_size": 16, "theme": "Remote" });

    let server_merge = FakeSettingsSyncServer::new();
    server_merge.set_doc(seeded_doc(1, schema_epoch, remote_doc.clone()));
    let device_merge = make_consented_device(&server_merge, "first-merge", local_text, cx).await;
    settle(cx);
    let preview = device_merge.first_sync_preview(cx);
    assert_eq!(
        preview.choices(),
        Vec::from([
            FirstSyncChoice::Merge,
            FirstSyncChoice::ReplaceLocal,
            FirstSyncChoice::ReplaceRemote,
        ])
    );
    assert_eq!(
        preview.changes(FirstSyncChoice::Merge),
        (
            Vec::from([
                set_op("/buffer_font_size", json!(16)),
                set_op("/theme", json!("Remote")),
            ]),
            Vec::from([set_op("/tab_size", json!(2))]),
        )
    );
    assert_eq!(
        preview.changes(FirstSyncChoice::ReplaceLocal),
        (
            Vec::from([
                delete_op("/tab_size"),
                set_op("/buffer_font_size", json!(16)),
                set_op("/theme", json!("Remote")),
            ]),
            Vec::new(),
        )
    );
    assert_eq!(
        preview.changes(FirstSyncChoice::ReplaceRemote),
        (
            Vec::new(),
            Vec::from([
                delete_op("/buffer_font_size"),
                set_op("/tab_size", json!(2)),
                set_op("/theme", json!("Local")),
            ]),
        )
    );
    device_merge.choose_first_sync(preview, FirstSyncChoice::Merge, cx);
    settle(cx);
    assert_eq!(
        (
            device_merge.settings_json().await,
            server_merge.doc().unwrap().doc,
        ),
        (
            json!({
                "tab_size": 2,
                "theme": "Remote",
                "buffer_font_size": 16,
                "settings_sync": { "enabled": true }
            }),
            json!({
                "tab_size": 2,
                "theme": "Remote",
                "buffer_font_size": 16
            }),
        )
    );

    for (name, choice, expected_local, expected_remote) in [
        (
            "first-replace-local",
            FirstSyncChoice::ReplaceLocal,
            json!({
                "buffer_font_size": 16,
                "theme": "Remote",
                "settings_sync": { "enabled": true }
            }),
            remote_doc.clone(),
        ),
        (
            "first-replace-remote",
            FirstSyncChoice::ReplaceRemote,
            json!({
                "tab_size": 2,
                "theme": "Local",
                "settings_sync": { "enabled": true }
            }),
            json!({ "tab_size": 2, "theme": "Local" }),
        ),
    ] {
        let server = FakeSettingsSyncServer::new();
        server.set_doc(seeded_doc(1, schema_epoch, remote_doc.clone()));
        let device = make_consented_device(&server, name, local_text, cx).await;
        settle(cx);
        let preview = device.first_sync_preview(cx);
        device.choose_first_sync(preview, choice, cx);
        settle(cx);
        assert_eq!(
            (device.settings_json().await, server.doc().unwrap().doc),
            (expected_local, expected_remote)
        );
    }
}

#[gpui::test]
async fn test_group_isolation_and_move_current_host_retriggers_first_sync(cx: &mut TestAppContext) {
    init_test(cx);
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let home_server = FakeSettingsSyncServer::in_group(backend.clone(), "home");
    let work_server = FakeSettingsSyncServer::in_group(backend, "work");
    let home_device = make_consented_device(&home_server, "home-dev", DEFAULT_SETTINGS, cx).await;
    let work_device = make_device(&work_server, "work-dev", &tab_size_settings(8), cx).await;
    settle(cx);
    let home_preview = home_device.first_sync_preview(cx);
    home_device.choose_first_sync(home_preview, FirstSyncChoice::ReplaceRemote, cx);
    settle(cx);
    assert_eq!(home_server.doc().unwrap().doc, json!({ "tab_size": 2 }));
    assert_eq!(work_server.doc().unwrap().doc, json!({ "tab_size": 8 }));

    work_device.write_settings(tab_size_settings(6)).await;
    sync(&work_device, cx);
    sync(&home_device, cx);
    assert_eq!(
        home_device.settings_json().await,
        json!({ "tab_size": 2, "settings_sync": { "enabled": true } })
    );
    assert_eq!(work_server.doc().unwrap().doc, json!({ "tab_size": 6 }));

    home_device.move_to_group("work", cx).await;
    settle(cx);
    let moved_preview = home_device.first_sync_preview(cx);
    assert_eq!(moved_preview.group_id, "work");
    assert_eq!(moved_preview.local, path_map(&[("/tab_size", json!(2))]));
    assert_eq!(moved_preview.remote, path_map(&[("/tab_size", json!(6))]));
    home_device.choose_first_sync(moved_preview, FirstSyncChoice::ReplaceLocal, cx);
    settle(cx);
    assert_eq!(
        home_device.settings_json().await,
        json!({ "tab_size": 6, "settings_sync": { "enabled": true } })
    );
}

#[gpui::test]
async fn test_rename_and_evict_host_and_erase_group_vs_account(cx: &mut TestAppContext) {
    init_test(cx);
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let server_a = FakeSettingsSyncServer::in_group(backend.clone(), "group-a");
    let server_b = FakeSettingsSyncServer::in_group(backend.clone(), "group-a");
    let server_other = FakeSettingsSyncServer::in_group(backend, "group-b");

    let device_a = make_default_paths_device(&server_a, DEFAULT_SETTINGS, cx).await;
    let device_b = make_device(&server_b, "host-b", DEFAULT_SETTINGS, cx).await;
    let device_other = make_device(&server_other, "host-other", &tab_size_settings(8), cx).await;
    settle(cx);
    assert_eq!(server_a.doc().unwrap().doc, json!({ "tab_size": 2 }));
    assert_eq!(server_other.doc().unwrap().doc, json!({ "tab_size": 8 }));

    let hosts_before = device_a
        .engine
        .update(cx, |engine, cx| engine.list_hosts(FAKE_ACCOUNT_ID, cx))
        .await
        .unwrap();
    let system_id_b = server_b.system_id().unwrap();
    let host_b = hosts_before
        .hosts
        .iter()
        .find(|host| host.system_id == system_id_b)
        .unwrap()
        .clone();

    let renamed = device_a
        .engine
        .update(cx, |engine, cx| {
            engine.update_host(
                FAKE_ACCOUNT_ID,
                system_id_b.clone(),
                UpdateSyncedSettingsHostBody {
                    label: Some(String::from("Workstation")),
                    group: None,
                    expected_device_id: host_b.id.clone(),
                    expected_current_group_id: None,
                },
                cx,
            )
        })
        .await
        .unwrap();
    assert_eq!(renamed.label, "Workstation");

    device_a
        .engine
        .update(cx, |engine, cx| {
            engine.remove_host(
                FAKE_ACCOUNT_ID,
                system_id_b.clone(),
                host_b.id.clone(),
                host_b.group_id.clone(),
                cx,
            )
        })
        .await
        .unwrap();
    let hosts_after_evict = device_a
        .engine
        .update(cx, |engine, cx| engine.list_hosts(FAKE_ACCOUNT_ID, cx))
        .await
        .unwrap();
    assert_eq!(hosts_after_evict.hosts.len(), 2);
    assert!(
        hosts_after_evict
            .hosts
            .iter()
            .all(|host| host.system_id != system_id_b)
    );
    drop(device_b);

    let events_a = subscribe_to_events(&device_a.engine, cx);
    device_a.erase_group(&server_a, cx).await.unwrap();
    settle(cx);
    assert_eq!(server_a.doc(), None);
    assert_eq!(server_other.doc().unwrap().doc, json!({ "tab_size": 8 }));
    assert_eq!(erased_count(&events_a), 1);
    assert!(!device_a.state().await.consented);

    set_switch_in_store(true, cx);
    drop(device_other);
    let device_other = make_default_paths_device(&server_other, &tab_size_settings(8), cx).await;
    settle(cx);
    device_other
        .engine
        .update(cx, |engine, cx| {
            engine.erase_cloud_data(
                SyncedSettingsErasureScope::Account,
                FAKE_ACCOUNT_ID,
                None,
                None,
                cx,
            )
        })
        .await
        .unwrap();
    settle(cx);
    assert_eq!(server_other.doc(), None);
    assert_eq!(
        server_other.list_hosts(FAKE_ACCOUNT_ID).await.unwrap(),
        Vec::new()
    );
}

#[gpui::test]
async fn test_history_listing_and_revision_restore(cx: &mut TestAppContext) {
    init_test(cx);
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let server = FakeSettingsSyncServer::in_group(backend.clone(), "main");
    let other_group_server = FakeSettingsSyncServer::in_group(backend, "other");
    let device = make_device(
        &server,
        "history-dev",
        r#"{"tab_size":2,"proxy":"http://local:8080","settings_sync":{"enabled":true}}"#,
        cx,
    )
    .await;
    settle(cx);

    device
        .write_settings(
            r#"{"tab_size":4,"proxy":"http://local:8080","settings_sync":{"enabled":true}}"#,
        )
        .await;
    sync(&device, cx);
    device
        .write_settings(
            r#"{"tab_size":8,"proxy":"http://local:8080","settings_sync":{"enabled":true}}"#,
        )
        .await;
    sync(&device, cx);

    let history = device
        .engine
        .update(cx, |engine, cx| engine.list_history(FAKE_ACCOUNT_ID, cx))
        .await
        .unwrap();
    assert_eq!(history.group_id.as_deref(), Some("main"));
    assert_eq!(
        history
            .revisions
            .iter()
            .map(|revision| revision.version)
            .collect::<Vec<_>>(),
        Vec::from([3, 2, 1])
    );

    let cross_group_error = device
        .engine
        .update(cx, |engine, cx| {
            engine.restore_revision(
                1,
                FAKE_ACCOUNT_ID,
                other_group_server.group_id().unwrap(),
                cx,
            )
        })
        .await
        .unwrap_err();
    assert_eq!(
        cross_group_error.to_string(),
        "this history belongs to another account or sync group, not restoring it"
    );

    device
        .engine
        .update(cx, |engine, cx| {
            engine.restore_revision(1, FAKE_ACCOUNT_ID, String::from("main"), cx)
        })
        .await
        .unwrap();
    settle(cx);
    assert_eq!(
        device.settings_json().await,
        json!({
            "tab_size": 2,
            "proxy": "http://local:8080",
            "settings_sync": { "enabled": true }
        })
    );
    assert_eq!(server.doc().unwrap().version, 4);
    assert_eq!(server.doc().unwrap().doc, json!({ "tab_size": 2 }));
}

#[gpui::test]
async fn test_two_devices_concurrent_cas_race_converges_losslessly(cx: &mut TestAppContext) {
    init_test(cx);
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let server_a = FakeSettingsSyncServer::in_group(backend.clone(), "shared");
    let server_b = FakeSettingsSyncServer::in_group(backend, "shared");
    let initial_a = indoc::indoc! {r#"
        {
          // Keep device A comment
          "tab_size": 2,
          "buffer_font_size": 14,
          "settings_sync": { "enabled": true }
        }
    "#};
    let initial_b = r#"{"tab_size":2,"buffer_font_size":14,"settings_sync":{"enabled":true}}"#;
    let device_a = make_device(&server_a, "cas-a", initial_a, cx).await;
    settle(cx);
    let device_b = make_device(&server_b, "cas-b", initial_b, cx).await;
    settle(cx);

    let release_a_push = server_a.gate_next(FakeRequest::Push);
    device_a
        .write_settings(indoc::indoc! {r#"
            {
              // Keep device A comment
              "tab_size": 4,
              "buffer_font_size": 14,
              "settings_sync": { "enabled": true }
            }
        "#})
        .await;
    sync(&device_a, cx);

    device_b
        .write_settings(r#"{"tab_size":2,"buffer_font_size":18,"settings_sync":{"enabled":true}}"#)
        .await;
    sync(&device_b, cx);
    assert_eq!(
        server_b.doc().unwrap().doc,
        json!({ "tab_size": 2, "buffer_font_size": 18 })
    );

    release_a_push.send(()).unwrap();
    settle(cx);
    sync(&device_b, cx);

    let expected_cloud = json!({ "tab_size": 4, "buffer_font_size": 18 });
    assert_eq!(server_a.doc().unwrap().doc, expected_cloud);
    assert_eq!(
        device_a.settings_json().await,
        json!({ "tab_size": 4, "buffer_font_size": 18, "settings_sync": { "enabled": true } })
    );
    assert_eq!(
        device_b.settings_json().await,
        json!({ "tab_size": 4, "buffer_font_size": 18, "settings_sync": { "enabled": true } })
    );
    assert_eq!(
        device_a.settings_text().await,
        indoc::indoc! {r#"
            {
              // Keep device A comment
              "tab_size": 4,
              "buffer_font_size": 18,
              "settings_sync": { "enabled": true }
            }
        "#}
    );
}

#[gpui::test]
async fn test_conflict_attribution_and_one_click_revert(cx: &mut TestAppContext) {
    init_test(cx);
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let server_a = FakeSettingsSyncServer::in_group(backend.clone(), "team");
    let server_b = FakeSettingsSyncServer::in_group(backend, "team");
    let device_a = make_device(&server_a, "conflict-a", DEFAULT_SETTINGS, cx).await;
    settle(cx);
    let device_b = make_device(&server_b, "conflict-b", DEFAULT_SETTINGS, cx).await;
    settle(cx);

    let system_id_b = server_b.system_id().unwrap();
    update_host_via_server(&server_a, &system_id_b, Some("Studio Mac"), None).await;

    let events_a = subscribe_to_events(&device_a.engine, cx);
    device_a.write_settings(tab_size_settings(4)).await;
    let mut remote_doc = seeded_doc(2, crate::settings_schema_epoch(), json!({ "tab_size": 8 }));
    remote_doc.updated_by_system_id = system_id_b.clone();
    remote_doc.provenance.insert(
        String::from("/tab_size"),
        SyncedSettingsPathProvenance {
            version: 2,
            system_id: system_id_b,
            deleted: false,
        },
    );
    server_b.set_doc(remote_doc);

    sync(&device_a, cx);
    assert_eq!(
        count_events(&events_a, |event| matches!(
            event,
            SettingsSyncEvent::ConflictsResolved
        )),
        1
    );
    assert_eq!(
        device_a.settings_json().await,
        json!({ "tab_size": 8, "settings_sync": { "enabled": true } })
    );
    let conflicts = recent_conflicts(&device_a.engine, cx);
    assert_eq!(
        conflicts,
        Vec::from([Conflict {
            path: SyncPath::from_segments(["tab_size"]),
            local: Some(json!(4)),
            local_unredacted: Some(json!(4)),
            remote: Some(json!(8)),
            changed_by: Some(String::from("Studio Mac")),
            resolution: ConflictResolution::KeptRemote,
        }])
    );

    device_a
        .engine
        .update(cx, |engine, cx| {
            engine.revert_conflicts(&sync_paths(&["/tab_size"]), cx)
        })
        .await
        .unwrap();
    settle(cx);
    assert_eq!(
        device_a.settings_json().await,
        json!({ "tab_size": 4, "settings_sync": { "enabled": true } })
    );
    assert_eq!(server_a.doc().unwrap().doc, json!({ "tab_size": 4 }));
    assert_eq!(recent_conflicts(&device_a.engine, cx), Vec::new());

    sync(&device_b, cx);
    assert_eq!(
        device_b.settings_json().await,
        json!({ "tab_size": 4, "settings_sync": { "enabled": true } })
    );
}

#[gpui::test]
async fn test_bounded_cas_retries_pause_and_recover_on_retry(cx: &mut TestAppContext) {
    init_test(cx);
    let server = FakeSettingsSyncServer::new();
    let device = make_device(&server, "cas-bounded", DEFAULT_SETTINGS, cx).await;
    settle(cx);

    let events = subscribe_to_events(&device.engine, cx);
    let pushes_before = server.push_count();
    server.other_devices_win_the_next_pushes(MAX_PUSH_ATTEMPTS);
    device.write_settings(tab_size_settings(6)).await;
    device.engine.update(cx, |engine, _| engine.schedule_sync());
    for _ in 0..(MAX_PUSH_ATTEMPTS + 2) {
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
    }

    assert_eq!(server.push_count(), pushes_before + MAX_PUSH_ATTEMPTS);
    assert!(device.paused(cx));
    assert_eq!(
        device.activity(cx),
        SyncActivity::Paused(PauseReason::RepeatedConflicts)
    );
    assert_eq!(
        count_events(&events, |event| matches!(
            event,
            SettingsSyncEvent::Paused(PauseReason::RepeatedConflicts)
        )),
        1
    );

    let pushes_while_paused = server.push_count();
    sync(&device, cx);
    assert_eq!(server.push_count(), pushes_while_paused);

    device.engine.update(cx, |engine, cx| engine.retry(cx));
    settle(cx);
    assert!(!device.paused(cx));
    assert_eq!(device.activity(cx), SyncActivity::On);
    assert_eq!(server.doc().unwrap().doc, json!({ "tab_size": 6 }));
}

#[gpui::test]
async fn test_malformed_local_json_skips_cycle_without_overwriting_or_uploading(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let server = FakeSettingsSyncServer::new();
    let device = make_device(&server, "malformed-json", DEFAULT_SETTINGS, cx).await;
    settle(cx);

    let events = subscribe_to_events(&device.engine, cx);
    let broken_text = "{ \"tab_size\": ";
    device.write_settings(broken_text).await;
    change_remote(&server, json!({ "tab_size": 8 }));
    let pushes_before = server.push_count();
    sync(&device, cx);

    assert_eq!(device.settings_text().await, broken_text);
    assert_eq!(server.push_count(), pushes_before);
    assert_eq!(server.doc().unwrap().doc, json!({ "tab_size": 8 }));
    assert_eq!(
        count_events(&events, |event| matches!(
            event,
            SettingsSyncEvent::SyncFailed
        )),
        0
    );
    assert_eq!(device.activity(cx), SyncActivity::Failing);
    assert_eq!(
        device.last_error(cx).as_deref(),
        Some(
            "the settings file cannot be synced until it parses: settings file failed to parse: tab_size: EOF while parsing a value at line 1 column 14"
        )
    );

    device
        .write_settings(r#"{"tab_size":2,"buffer_font_size":16,"settings_sync":{"enabled":true}}"#)
        .await;
    sync(&device, cx);
    assert_eq!(device.last_error(cx), None);
    assert_eq!(
        device.settings_json().await,
        json!({
            "tab_size": 8,
            "buffer_font_size": 16,
            "settings_sync": { "enabled": true }
        })
    );
    assert_eq!(
        server.doc().unwrap().doc,
        json!({ "tab_size": 8, "buffer_font_size": 16 })
    );
}

#[gpui::test]
async fn test_newer_remote_schema_epoch_halts_with_update_required(cx: &mut TestAppContext) {
    init_test(cx);
    let server = FakeSettingsSyncServer::new();
    let device = make_device(&server, "update-required", DEFAULT_SETTINGS, cx).await;
    settle(cx);

    let events = subscribe_to_events(&device.engine, cx);
    let future_epoch = crate::settings_schema_epoch() + 1;
    server.set_doc(seeded_doc(2, future_epoch, json!({ "tab_size": 12 })));
    device.write_settings(tab_size_settings(4)).await;
    let pushes_before = server.push_count();
    sync(&device, cx);

    assert_eq!(
        count_events(&events, |event| matches!(
            event,
            SettingsSyncEvent::UpdateRequired
        )),
        1
    );
    assert!(
        device
            .engine
            .read_with(cx, |engine, _| engine.update_required_notified())
    );
    assert_eq!(server.push_count(), pushes_before);
    assert_eq!(
        device.settings_json().await,
        json!({ "tab_size": 4, "settings_sync": { "enabled": true } })
    );
    assert_eq!(server.doc().unwrap().doc, json!({ "tab_size": 12 }));
}

#[gpui::test]
async fn test_corrupt_state_json_fails_closed(cx: &mut TestAppContext) {
    init_test(cx);
    let server = FakeSettingsSyncServer::new();
    server.set_doc(seeded_doc(
        1,
        crate::settings_schema_epoch(),
        json!({ "tab_size": 8 }),
    ));
    let (fs, settings_path, state_path) =
        insert_device_files("corrupt-state", DEFAULT_SETTINGS, cx).await;
    fs.insert_file(&state_path, b"{corrupt json".to_vec()).await;

    let device = make_device_at(
        server.clone(),
        fs.clone(),
        settings_path,
        state_path.clone(),
        cx,
    );
    settle(cx);

    assert_eq!(device.activity(cx), SyncActivity::WaitingForDecision);
    assert_eq!(
        device.pending_decision(cx),
        Some(PendingDecision::Consent {
            account_id: FAKE_ACCOUNT_ID,
        })
    );
    assert_eq!(server.push_count(), 0);
    assert_eq!(
        device.settings_json().await,
        json!({ "tab_size": 2, "settings_sync": { "enabled": true } })
    );
    assert_eq!(server.doc().unwrap().doc, json!({ "tab_size": 8 }));

    device.accept_consent(FAKE_ACCOUNT_ID, cx).await;
    settle(cx);
    let preview = device.first_sync_preview(cx);
    assert_eq!(preview.local, path_map(&[("/tab_size", json!(2))]));
    assert_eq!(preview.remote, path_map(&[("/tab_size", json!(8))]));
    device.choose_first_sync(preview, FirstSyncChoice::Merge, cx);
    settle(cx);
    assert_eq!(device.activity(cx), SyncActivity::On);

    fs.insert_file(&state_path, b"not-json-at-all".to_vec())
        .await;
    device.write_settings(tab_size_settings(4)).await;
    sync(&device, cx);
    assert_eq!(
        device.pending_decision(cx),
        Some(PendingDecision::Consent {
            account_id: FAKE_ACCOUNT_ID,
        })
    );
    assert_eq!(server.doc().unwrap().doc, json!({ "tab_size": 8 }));
}

#[gpui::test]
async fn test_lost_upload_response_recovery_and_pending_push_limit(cx: &mut TestAppContext) {
    init_test(cx);
    let server = FakeSettingsSyncServer::new();
    let device = make_consented_device(&server, "lost-push-response", DEFAULT_SETTINGS, cx).await;
    settle(cx);
    let initial_preview = device.first_sync_preview(cx);
    device.choose_first_sync(initial_preview, FirstSyncChoice::ReplaceRemote, cx);
    settle(cx);

    let fs_for_hook = device.fs.clone();
    let path_for_hook = device.settings_path.clone();
    device.engine.update(cx, |engine, _| {
        engine.set_after_pending_push_persist_hook(move || {
            async move {
                fs_for_hook
                    .insert_file(&path_for_hook, tab_size_settings(3).into_bytes())
                    .await;
            }
            .boxed_local()
        });
    });
    device.write_settings(tab_size_settings(5)).await;
    sync(&device, cx);
    settle(cx);
    assert_eq!(server.doc().unwrap().doc, json!({ "tab_size": 3 }));
    assert_eq!(device.state().await.pending_pushes, Vec::new());
    device.write_settings(DEFAULT_SETTINGS).await;
    sync(&device, cx);

    server.lose_next_push_response();
    device.write_settings(tab_size_settings(4)).await;
    sync(&device, cx);
    assert_eq!(server.doc().unwrap().doc, json!({ "tab_size": 4 }));
    assert_eq!(device.state().await.pending_pushes.len(), 1);

    device.write_settings(DEFAULT_SETTINGS).await;
    sync(&device, cx);
    assert_eq!(device.state().await.pending_pushes, Vec::new());
    assert_eq!(
        device.settings_json().await,
        json!({ "tab_size": 2, "settings_sync": { "enabled": true } })
    );
    assert_eq!(server.doc().unwrap().doc, json!({ "tab_size": 2 }));

    let release_old_push = server.gate_next(FakeRequest::Push);
    device.write_settings(tab_size_settings(4)).await;
    sync(&device, cx);
    assert_eq!(device.state().await.pending_pushes.len(), 1);

    let device_b = make_device_at(
        server.clone(),
        device.fs.clone(),
        device.settings_path.clone(),
        device.state_path.clone(),
        cx,
    );
    server.set_push_failure(Some(StatusCode::GATEWAY_TIMEOUT));
    for value in 5..(5 + MAX_PENDING_PUSHES - 1) {
        device_b
            .write_settings(
                json!({ "tab_size": value, "settings_sync": { "enabled": true } }).to_string(),
            )
            .await;
        sync(&device_b, cx);
    }
    assert_eq!(
        device_b.state().await.pending_pushes.len(),
        MAX_PENDING_PUSHES
    );
    server.set_push_failure(None);
    device_b.write_settings(DEFAULT_SETTINGS).await;
    sync(&device_b, cx);
    assert_eq!(
        device_b.activity(cx),
        SyncActivity::Paused(PauseReason::PendingPushLimit)
    );

    device_b
        .engine
        .update(cx, |engine, cx| {
            engine.reset_pending_pushes_and_reconcile(cx)
        })
        .await
        .unwrap();
    settle(cx);
    assert_eq!(device_b.state().await.pending_pushes, Vec::new());
    let reconcile_preview = device_b.first_sync_preview(cx);
    assert_eq!(
        reconcile_preview.local,
        path_map(&[("/tab_size", json!(2))])
    );
    assert_eq!(reconcile_preview.remote, reconcile_preview.local);
    let version_before_approval = server.doc().unwrap().version;
    device_b.choose_first_sync(reconcile_preview, FirstSyncChoice::ReplaceRemote, cx);
    settle(cx);
    let approved_state = device_b.state().await;
    assert_eq!(device_b.activity(cx), SyncActivity::On);
    assert_eq!(approved_state.pending_pushes, Vec::new());
    assert_eq!(approved_state.base.unwrap().doc, json!({ "tab_size": 2 }));
    assert_eq!(server.doc().unwrap().version, version_before_approval + 1);

    server.lose_next_push_response();
    release_old_push.send(()).unwrap();
    cx.run_until_parked();
    drop(device);
    sync(&device_b, cx);
    settle(cx);
    assert_eq!(
        (device_b.settings_json().await, server.doc().unwrap().doc),
        (
            json!({ "tab_size": 2, "settings_sync": { "enabled": true } }),
            json!({ "tab_size": 2 })
        )
    );
}

#[gpui::test]
async fn test_pending_apply_recovery_committed_unapplied_and_diverged(cx: &mut TestAppContext) {
    init_test(cx);
    let schema_epoch = crate::settings_schema_epoch();
    let old_text = r#"{ "tab_size": 2, "settings_sync": { "enabled": true } }"#;
    let new_text = r#"{ "tab_size": 4, "settings_sync": { "enabled": true } }"#;
    let diverged_text = r#"{ "tab_size": 6, "settings_sync": { "enabled": true } }"#;
    let base_v1 = SyncBase {
        server_version: 1,
        schema_epoch,
        doc: json!({ "tab_size": 2 }),
    };
    let base_v2 = SyncBase {
        server_version: 2,
        schema_epoch,
        doc: json!({ "tab_size": 4 }),
    };
    let staged_state = SyncState {
        format_version: 1,
        user_id: Some(FAKE_ACCOUNT_ID),
        consented: true,
        group_id: Some(String::from("fake-group")),
        device_id: None,
        base: Some(base_v1.clone()),
        pending_pushes: Vec::new(),
        pending_apply: Some(PendingApply {
            group_id: String::from("fake-group"),
            expected_settings_hash: sha256_hex(old_text),
            target_settings_hash: sha256_hex(new_text),
            next_base: base_v2.clone(),
        }),
        force_first_sync: false,
        require_server_bump: false,
    };

    for (
        name,
        initial_text,
        remote_version,
        remote_tab,
        expected_base,
        expected_tab,
        check_no_push,
    ) in [
        ("recover-committed", new_text, 3, 2, base_v2, 2, true),
        ("recover-unapplied", old_text, 2, 4, base_v1, 4, false),
    ] {
        let server = FakeSettingsSyncServer::new();
        server.set_doc(seeded_doc(
            remote_version,
            schema_epoch,
            json!({ "tab_size": remote_tab }),
        ));
        let (fs, settings_path, state_path) = insert_device_files(name, initial_text, cx).await;
        fs.insert_file(&state_path, serde_json::to_vec(&staged_state).unwrap())
            .await;
        let release_fetch = server.gate_next(FakeRequest::Fetch);
        let device = make_device_at(server.clone(), fs, settings_path, state_path, cx);
        settle(cx);
        let reconciled = device.state().await;
        assert_eq!(reconciled.pending_apply, None);
        assert_eq!(reconciled.base, Some(expected_base));

        release_fetch.send(()).unwrap();
        settle(cx);
        assert_eq!(
            device.settings_json().await,
            json!({ "tab_size": expected_tab, "settings_sync": { "enabled": true } })
        );
        if check_no_push {
            assert_eq!(
                server.doc().unwrap().doc,
                json!({ "tab_size": expected_tab })
            );
            assert_eq!(server.push_count(), 0);
        }
        assert_eq!(recent_conflicts(&device.engine, cx), Vec::new());
    }

    let server = FakeSettingsSyncServer::new();
    server.set_doc(seeded_doc(2, schema_epoch, json!({ "tab_size": 4 })));
    let (fs, settings_path, state_path) =
        insert_device_files("recover-diverged", diverged_text, cx).await;
    fs.insert_file(&state_path, serde_json::to_vec(&staged_state).unwrap())
        .await;
    let device = make_device_at(
        server.clone(),
        fs.clone(),
        settings_path.clone(),
        state_path,
        cx,
    );
    device.engine.update(cx, |engine, _| {
        engine.set_before_reconcile_pending_apply_persist_hook(move || {
            async move {
                fs.insert_file(
                    &settings_path,
                    br#"{ "tab_size": 7, "settings_sync": { "enabled": true } }"#.to_vec(),
                )
                .await;
            }
            .boxed_local()
        });
    });
    settle(cx);
    settle(cx);
    let reconciled = device.state().await;
    assert_eq!(reconciled.pending_apply, None);
    assert_eq!(reconciled.base, None);
    let preview = device.first_sync_preview(cx);
    assert_eq!(preview.local, path_map(&[("/tab_size", json!(7))]));
    assert_eq!(preview.remote, path_map(&[("/tab_size", json!(4))]));
}

#[gpui::test]
async fn test_pre_apply_backup_rotation_three_slots(cx: &mut TestAppContext) {
    let fs = FakeFs::new(cx.background_executor.clone());
    let dir = PathBuf::from("/backups");
    let state_path = dir.join("state.json");
    let slot_0 = dir.join("settings_pre_apply_backup.json");
    let slot_1 = dir.join("settings_pre_apply_backup.1.json");
    let slot_2 = dir.join("settings_pre_apply_backup.2.json");
    let slot_3 = dir.join("settings_pre_apply_backup.3.json");

    write_pre_apply_backup(fs.as_ref(), &state_path, "v1").await;
    write_pre_apply_backup(fs.as_ref(), &state_path, "v1").await;
    assert_eq!(fs.load(&slot_0).await.unwrap(), "v1");
    assert!(!fs.is_file(&slot_1).await);

    write_pre_apply_backup(fs.as_ref(), &state_path, "v2").await;
    write_pre_apply_backup(fs.as_ref(), &state_path, "v3").await;
    write_pre_apply_backup(fs.as_ref(), &state_path, "v4").await;

    assert_eq!(fs.load(&slot_0).await.unwrap(), "v4");
    assert_eq!(fs.load(&slot_1).await.unwrap(), "v3");
    assert_eq!(fs.load(&slot_2).await.unwrap(), "v2");
    assert!(!fs.is_file(&slot_3).await);
}

#[gpui::test]
async fn test_two_engines_sharing_files_serialize_cleanly(cx: &mut TestAppContext) {
    init_test(cx);
    let server = FakeSettingsSyncServer::new();
    let (fs, settings_path, state_path) =
        insert_device_files("shared-files", DEFAULT_SETTINGS, cx).await;
    insert_consented_state(&fs, &state_path).await;

    let stable = make_device_with(
        server.clone(),
        fs.clone(),
        settings_path.clone(),
        state_path.clone(),
        cx,
    )
    .await;
    let preview = make_device_with(
        server.clone(),
        fs.clone(),
        settings_path.clone(),
        state_path.clone(),
        cx,
    )
    .await;
    settle(cx);

    assert_eq!(server.doc().unwrap().doc, json!({ "tab_size": 2 }));

    let _lock = stable
        .engine
        .read_with(cx, |engine, _| engine.state_write_lock());
    let injected_concurrent_write = Arc::new(AtomicBool::new(false));
    for device in [&stable, &preview] {
        let fs_for_apply = fs.clone();
        let path_for_apply = settings_path.clone();
        let injected = injected_concurrent_write.clone();
        device.engine.update(cx, |engine, _| {
            engine.set_before_apply_write_hook(move || {
                async move {
                    if !injected.swap(true, Ordering::SeqCst) {
                        fs_for_apply
                            .insert_file(
                                &path_for_apply,
                                br#"{"tab_size":2,"vim_mode":true,"settings_sync":{"enabled":true}}"#
                                    .to_vec(),
                            )
                            .await;
                    }
                }
                .boxed_local()
            });
        });
    }
    change_remote(&server, json!({ "tab_size": 2, "buffer_font_size": 16 }));
    stable.engine.update(cx, |engine, _| engine.schedule_sync());
    preview
        .engine
        .update(cx, |engine, _| engine.schedule_sync());
    settle(cx);
    settle(cx);

    let final_state = stable.state().await;
    assert_eq!(
        (
            stable.settings_json().await,
            final_state.pending_apply,
            final_state.base.map(|base| base.doc),
            stable.activity(cx),
            preview.activity(cx),
        ),
        (
            json!({
                "tab_size": 2,
                "buffer_font_size": 16,
                "vim_mode": true,
                "settings_sync": { "enabled": true }
            }),
            None,
            Some(json!({ "tab_size": 2, "buffer_font_size": 16, "vim_mode": true })),
            SyncActivity::On,
            SyncActivity::On,
        )
    );
}

#[gpui::test]
async fn test_remote_invalidation_fences_queued_and_staged_old_group_apply(
    cx: &mut TestAppContext,
) {
    for staged_phase in [false, true] {
        init_test(cx);
        let backend = Arc::new(FakeSettingsSyncBackend::default());
        let server = FakeSettingsSyncServer::in_group(backend.clone(), "home");
        let work = FakeSettingsSyncServer::in_group(backend, "work");
        work.set_doc(seeded_doc(
            1,
            crate::settings_schema_epoch(),
            json!({ "buffer_font_size": 20 }),
        ));
        let device = make_device(
            &server,
            if staged_phase {
                "stage-invalidation"
            } else {
                "queue-invalidation"
            },
            r#"{"buffer_font_size":15,"settings_sync":{"enabled":true}}"#,
            cx,
        )
        .await;
        settle(cx);
        assert_eq!(server.doc().unwrap().doc, json!({ "buffer_font_size": 15 }));
        let system_id = server.system_id().unwrap();

        if staged_phase {
            change_remote(&server, json!({ "buffer_font_size": 16 }));
            let engine_weak = device.engine.downgrade();
            let fs_for_hook = device.fs.clone();
            let state_path_for_hook = device.state_path.clone();
            let work_for_hook = work.clone();
            let staged_had_pending_apply = Arc::new(AtomicBool::new(false));
            let staged_flag = staged_had_pending_apply.clone();
            let mut async_cx = cx.to_async();
            device.engine.update(cx, |engine, _| {
                engine.set_after_pending_apply_stage_hook(move || {
                    async move {
                        let staged = load_state(&fs_for_hook, &state_path_for_hook).await;
                        staged_flag.store(staged.pending_apply.is_some(), Ordering::SeqCst);
                        update_host_via_server(&work_for_hook, &system_id, None, Some("work"))
                            .await;
                        engine_weak
                            .update(&mut async_cx, |engine, cx| {
                                engine.handle_remote_invalidated(cx)
                            })
                            .unwrap();
                    }
                    .boxed_local()
                });
            });
            sync(&device, cx);
            settle(cx);
            settle(cx);
            assert!(staged_had_pending_apply.load(Ordering::SeqCst));
        } else {
            let release_queue = block_settings_file_queue(cx).await;
            change_remote(&server, json!({ "buffer_font_size": 16 }));
            let fetches_before = server.fetch_count();
            sync(&device, cx);
            assert_eq!(server.fetch_count(), fetches_before + 1);
            assert_eq!(
                device.settings_json().await,
                json!({ "buffer_font_size": 15, "settings_sync": { "enabled": true } })
            );
            let before_invalidation = device.fs.load(&device.state_path).await.unwrap();
            update_host_via_server(&work, &system_id, None, Some("work")).await;
            device
                .engine
                .update(cx, |engine, cx| engine.handle_remote_invalidated(cx));
            assert_eq!(
                device.fs.load(&device.state_path).await.unwrap(),
                before_invalidation
            );
            release_queue.send(()).unwrap();
            settle(cx);
            settle(cx);
        }

        let state = device.state().await;
        assert_eq!(
            (
                state.pending_apply,
                state.group_id.as_deref(),
                device.settings_json().await,
            ),
            (
                None,
                Some("work"),
                json!({ "buffer_font_size": 15, "settings_sync": { "enabled": true } }),
            )
        );
    }
}

#[gpui::test]
async fn test_replaced_registration_cannot_push_or_erase_group(cx: &mut TestAppContext) {
    init_test(cx);
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let server_a = FakeSettingsSyncServer::in_group(backend.clone(), "team");
    let server_b = FakeSettingsSyncServer::in_group(backend, "team");
    let device_a = make_device(&server_a, "replaced-reg-a", DEFAULT_SETTINGS, cx).await;
    settle(cx);
    let device_b = make_device(&server_b, "replaced-reg-b", DEFAULT_SETTINGS, cx).await;
    settle(cx);
    let old_device_id = server_a.device_id().unwrap();
    let system_id_a = server_a.system_id().unwrap();
    let group_id = server_a.group_id().unwrap();
    assert_eq!(
        device_a.state().await.device_id,
        Some(old_device_id.clone())
    );

    let stale_state_snapshot = device_a.fs.load(&device_a.state_path).await.unwrap();
    let release_stale_push = server_a.gate_next(FakeRequest::Push);
    device_a.write_settings(tab_size_settings(9)).await;
    sync(&device_a, cx);

    server_b
        .delete_host(FAKE_ACCOUNT_ID, &system_id_a, &old_device_id, &group_id)
        .await
        .unwrap();
    let rejoined = server_a
        .join_group(
            FAKE_ACCOUNT_ID,
            JoinSyncedSettingsGroupBody {
                label: String::from("rejoined"),
                group: SyncedSettingsGroupTarget::Existing {
                    group_id: group_id.clone(),
                },
            },
        )
        .await
        .unwrap();
    assert_eq!(rejoined.group_id, group_id);
    assert_ne!(rejoined.id, old_device_id);

    let direct_stale_push = server_a
        .push(
            FAKE_ACCOUNT_ID,
            UpdateSyncedSettingsBody {
                kind: String::from(SYNCED_SETTINGS_KIND_SETTINGS),
                base_version: Some(1),
                schema_epoch: crate::settings_schema_epoch(),
                doc: json!({ "tab_size": 10 }),
                expected_group_id: group_id.clone(),
                expected_device_id: old_device_id.clone(),
                exclusions: Vec::new(),
                operation_id: String::from("stale-op-1"),
            },
        )
        .await
        .unwrap();
    assert_eq!(direct_stale_push, UpdateSyncedSettingsResult::GroupChanged);
    assert_eq!(server_b.doc().unwrap().doc, json!({ "tab_size": 2 }));

    release_stale_push.send(()).unwrap();
    settle(cx);
    assert_eq!(server_b.doc().unwrap().doc, json!({ "tab_size": 2 }));
    assert_eq!(
        device_a.pending_decision(cx),
        Some(PendingDecision::Consent {
            account_id: FAKE_ACCOUNT_ID,
        })
    );

    let group_moved_error =
        "this device moved to another sync group, review the sync status and try again";
    assert_eq!(
        server_a
            .erase(
                FAKE_ACCOUNT_ID,
                SyncedSettingsErasureScope::Group,
                Some(&group_id),
                Some(&old_device_id),
            )
            .await
            .unwrap_err()
            .to_string(),
        group_moved_error
    );

    let (stale_fs, stale_settings_path, stale_state_path) =
        insert_device_files("replaced-reg-stale-erase", DEFAULT_SETTINGS, cx).await;
    stale_fs
        .insert_file(&stale_state_path, stale_state_snapshot.into_bytes())
        .await;
    let release_fetch = server_a.gate_next(FakeRequest::Fetch);
    let stale_engine_device = make_device_at(
        server_a.clone(),
        stale_fs,
        stale_settings_path,
        stale_state_path,
        cx,
    );
    stale_engine_device
        .engine
        .update(cx, |engine, cx| engine.ensure_state_loaded(cx));
    settle(cx);
    assert_eq!(
        stale_engine_device.engine.read_with(cx, |engine, _| engine
            .state()
            .and_then(|state| state.device_id.clone())),
        Some(old_device_id.clone())
    );
    let erase_err = |device: &TestDevice, device_id: Option<String>, cx: &mut TestAppContext| {
        device.engine.update(cx, |engine, cx| {
            engine.erase_cloud_data(
                SyncedSettingsErasureScope::Group,
                FAKE_ACCOUNT_ID,
                Some(group_id.clone()),
                device_id,
                cx,
            )
        })
    };
    assert_eq!(
        erase_err(&stale_engine_device, None, cx)
            .await
            .unwrap_err()
            .to_string(),
        group_moved_error
    );
    release_fetch.send(()).unwrap();

    let (unloaded_fs, unloaded_settings_path, unloaded_state_path) =
        insert_device_files("replaced-reg-unloaded", DEFAULT_SETTINGS, cx).await;
    let release_unloaded_fetch = server_a.gate_next(FakeRequest::Fetch);
    let unloaded_device = make_device_at(
        server_a.clone(),
        unloaded_fs,
        unloaded_settings_path,
        unloaded_state_path,
        cx,
    );
    assert_eq!(
        unloaded_device
            .engine
            .read_with(cx, |engine, _| engine.state().cloned()),
        None
    );
    assert_eq!(
        erase_err(&unloaded_device, None, cx)
            .await
            .unwrap_err()
            .to_string(),
        "this device is not registered in that sync group, review the sync status and try again"
    );
    assert_eq!(
        erase_err(&unloaded_device, Some(old_device_id), cx)
            .await
            .unwrap_err()
            .to_string(),
        group_moved_error
    );
    assert_eq!(server_b.doc().unwrap().doc, json!({ "tab_size": 2 }));
    release_unloaded_fetch.send(()).unwrap();
    drop(device_b);
}

#[gpui::test]
async fn test_erase_fences_queued_disable_on_account_switch_and_reenable(cx: &mut TestAppContext) {
    {
        let (server, device) = start_default_synced_device(cx).await;
        let release_queue = block_settings_file_queue(cx).await;
        let events = subscribe_to_events(&device.engine, cx);
        let erase = device.erase_group(&server, cx);
        cx.run_until_parked();
        assert_eq!(server.doc(), None);
        assert!(!device.state().await.consented);
        assert_eq!(
            device.settings_json().await,
            json!({ "tab_size": 2, "settings_sync": { "enabled": true } })
        );

        let account_b = FAKE_ACCOUNT_ID + 1;
        server.set_account(Some(account_b), Some("account-b-group"));
        server.set_doc(seeded_doc(
            1,
            crate::settings_schema_epoch(),
            json!({ "tab_size": 2 }),
        ));
        device.handle_inputs_changed(cx);
        assert_eq!(
            erase.await.err().map(|error| error.to_string()).as_deref(),
            Some("the settings sync operation was interrupted")
        );
        settle(cx);
        assert_eq!(
            device.pending_decision(cx),
            Some(PendingDecision::Consent {
                account_id: account_b,
            })
        );
        device.accept_consent(account_b, cx).await;
        settle(cx);
        let state_before_release = device.state().await;
        assert_eq!(state_before_release.user_id, Some(account_b));
        assert!(state_before_release.consented);

        release_queue.send(()).unwrap();
        settle(cx);
        assert_eq!(
            (
                device.settings_json().await,
                cx.read(|cx| crate::sync_enabled(cx)),
                device.activity(cx),
                erased_count(&events),
            ),
            (
                json!({ "tab_size": 2, "settings_sync": { "enabled": true } }),
                true,
                SyncActivity::On,
                0,
            )
        );
    }

    {
        let (server, device) = start_default_synced_device(cx).await;
        let release_queue = block_settings_file_queue(cx).await;
        let events = subscribe_to_events(&device.engine, cx);
        let erase = device.erase_group(&server, cx);
        cx.run_until_parked();
        assert_eq!(server.doc(), None);

        set_switch_in_store(false, cx);
        set_switch_in_store(true, cx);
        release_queue.send(()).unwrap();
        erase.await.unwrap();
        settle(cx);
        assert_eq!(
            (
                device.settings_json().await,
                cx.read(|cx| crate::sync_enabled(cx)),
                erased_count(&events),
                device.pending_decision(cx),
            ),
            (
                json!({ "tab_size": 2, "settings_sync": { "enabled": true } }),
                true,
                0,
                Some(PendingDecision::Consent {
                    account_id: FAKE_ACCOUNT_ID,
                }),
            )
        );
    }
}

#[gpui::test]
async fn test_erase_survives_invalidation_flag_flips_and_concurrent_disable(
    cx: &mut TestAppContext,
) {
    {
        let (server, device) = start_default_synced_device(cx).await;
        let fetches_before_erase = server.fetch_count();
        let release_queue = block_settings_file_queue(cx).await;
        let events = subscribe_to_events(&device.engine, cx);
        let release_erase = server.gate_next(FakeRequest::EraseOrJoin);
        let erase = device.erase_group(&server, cx);
        cx.run_until_parked();

        device
            .engine
            .update(cx, |engine, cx| engine.handle_remote_invalidated(cx));
        set_feature_flag_in_store(false, cx);
        set_feature_flag_in_store(true, cx);
        cx.background_executor.advance_clock(SYNC_DEBOUNCE);
        cx.run_until_parked();
        assert_eq!(server.fetch_count(), fetches_before_erase);

        release_erase.send(()).unwrap();
        cx.run_until_parked();
        assert_eq!(server.doc(), None);
        assert!(!device.state().await.consented);

        device
            .engine
            .update(cx, |engine, cx| engine.handle_remote_invalidated(cx));
        set_feature_flag_in_store(false, cx);
        set_feature_flag_in_store(true, cx);
        release_queue.send(()).unwrap();
        erase.await.unwrap();
        settle(cx);
        assert_eq!(
            (
                device.settings_json().await,
                cx.read(|cx| crate::sync_enabled(cx)),
                device.activity(cx),
                erased_count(&events),
            ),
            (
                json!({ "tab_size": 2, "settings_sync": { "enabled": false } }),
                false,
                SyncActivity::Off,
                1,
            )
        );
    }

    {
        let (server, device) = start_default_synced_device(cx).await;
        let events = subscribe_to_events(&device.engine, cx);
        let release_erase = server.gate_next(FakeRequest::EraseOrJoin);
        let erase = device.erase_group(&server, cx);
        cx.run_until_parked();

        device
            .write_settings(r#"{"tab_size":2,"settings_sync":{"enabled":false}}"#)
            .await;
        set_switch_in_store(false, cx);
        cx.run_until_parked();

        release_erase.send(()).unwrap();
        erase.await.unwrap();
        settle(cx);
        assert_eq!(
            (
                server.doc(),
                cx.read(|cx| crate::sync_enabled(cx)),
                device.activity(cx),
                erased_count(&events),
            ),
            (None, false, SyncActivity::Off, 1)
        );
    }
}

#[gpui::test]
async fn test_erase_when_feature_flag_off_or_already_disabled(cx: &mut TestAppContext) {
    {
        let (server, device) = start_default_synced_device(cx).await;
        set_feature_flag_in_store(false, cx);
        assert!(!cx.read(|cx| cx.has_flag::<SettingsSyncFeatureFlag>()));
        assert!(cx.read(|cx| crate::sync_enabled(cx)));

        let events = subscribe_to_events(&device.engine, cx);
        device.erase_group(&server, cx).await.unwrap();
        settle(cx);
        assert_eq!(
            (
                server.doc(),
                device.settings_json().await,
                cx.read(|cx| crate::sync_enabled(cx)),
                erased_count(&events),
            ),
            (
                None,
                json!({ "tab_size": 2, "settings_sync": { "enabled": false } }),
                false,
                1,
            )
        );
    }

    {
        let (server, device) = start_default_synced_device(cx).await;
        let disabled_text = r#"{"tab_size":2}"#;
        device.write_settings(disabled_text).await;
        set_switch_in_store(false, cx);
        let mtime_before = device
            .fs
            .metadata(&device.settings_path)
            .await
            .unwrap()
            .unwrap()
            .mtime;
        assert!(!cx.read(|cx| crate::sync_enabled(cx)));

        let events = subscribe_to_events(&device.engine, cx);
        device.erase_group(&server, cx).await.unwrap();
        settle(cx);
        let mtime_after = device
            .fs
            .metadata(&device.settings_path)
            .await
            .unwrap()
            .unwrap()
            .mtime;
        assert_eq!(
            (
                server.doc(),
                device.settings_text().await,
                mtime_after,
                erased_count(&events),
            ),
            (None, String::from(disabled_text), mtime_before, 1)
        );
    }
}

#[gpui::test]
async fn test_reconcile_pending_apply_diverged_sets_require_server_bump_and_fences_delayed_push(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let schema_epoch = crate::settings_schema_epoch();
    let server = FakeSettingsSyncServer::new();
    let device_a = make_device(&server, "diverged-fence", DEFAULT_SETTINGS, cx).await;
    settle(cx);
    let state_path = PathBuf::from("/diverged-fence/sync_state.json");
    let release_delayed_push = server.gate_next(FakeRequest::Push);
    device_a.write_settings(tab_size_settings(9)).await;
    sync(&device_a, cx);

    let mut staged = load_state(&device_a.fs, &state_path).await;
    assert_eq!(staged.pending_pushes.len(), 1);
    let old_text = DEFAULT_SETTINGS;
    let target_text = &tab_size_settings(4);
    let diverged_text = &tab_size_settings(6);
    staged.pending_apply = Some(PendingApply {
        group_id: staged.group_id.clone().unwrap(),
        expected_settings_hash: sha256_hex(old_text),
        target_settings_hash: sha256_hex(target_text),
        next_base: SyncBase {
            server_version: 1,
            schema_epoch,
            doc: json!({ "tab_size": 4 }),
        },
    });
    device_a
        .fs
        .insert_file(&device_a.settings_path, diverged_text.as_bytes().to_vec())
        .await;
    device_a
        .fs
        .insert_file(&state_path, serde_json::to_vec(&staged).unwrap())
        .await;

    let device_b = make_device_at(
        server.clone(),
        device_a.fs.clone(),
        device_a.settings_path.clone(),
        state_path.clone(),
        cx,
    );
    settle(cx);
    let reconciled = load_state(&device_b.fs, &state_path).await;
    assert_eq!(reconciled.pending_apply, None);
    assert_eq!(reconciled.base, None);
    assert_eq!(reconciled.pending_pushes, Vec::<PendingPush>::new());
    assert!(reconciled.require_server_bump);

    let preview = device_b.first_sync_preview(cx);
    let version_before = server.doc().unwrap().version;
    device_b.choose_first_sync(preview, FirstSyncChoice::ReplaceLocal, cx);
    settle(cx);
    let after_reconcile = load_state(&device_b.fs, &state_path).await;
    assert_eq!(server.doc().unwrap().version, version_before + 1);
    assert!(!after_reconcile.require_server_bump);

    server.lose_next_push_response();
    release_delayed_push.send(()).unwrap();
    cx.run_until_parked();
    drop(device_a);
    sync(&device_b, cx);
    settle(cx);
    assert_eq!(
        (device_b.settings_json().await, server.doc().unwrap().doc),
        (
            json!({ "tab_size": 2, "settings_sync": { "enabled": true } }),
            json!({ "tab_size": 2 }),
        )
    );
}

#[gpui::test]
async fn test_first_sync_preview_shows_redacted_cloud_exclusion_removals(cx: &mut TestAppContext) {
    init_test(cx);
    let schema_epoch = crate::settings_schema_epoch();
    let server = FakeSettingsSyncServer::new();
    server.set_doc(seeded_doc(
        1,
        schema_epoch,
        json!({
            "tab_size": 4,
            "theme": "Secret Cloud Theme",
            "proxy": "http://secret-proxy:8080",
            "context_servers": {
                "private": {
                    "command": {
                        "path": "srv",
                        "env": { "TOKEN": "cloud-secret" }
                    }
                }
            }
        }),
    ));
    let local_text = r#"{
        "tab_size": 4,
        "theme": "Local Theme",
        "settings_sync": {
            "enabled": true,
            "exclude": ["/theme"]
        }
    }"#;
    let device = make_consented_device(&server, "first-sync-exclusions", local_text, cx).await;
    settle(cx);

    let preview = device.first_sync_preview(cx);
    assert_eq!(
        preview.remote_excluded_removals,
        sync_paths(&["/context_servers/private/command/env", "/proxy", "/theme"])
    );
    let debug_preview = format!("{preview:?}");
    assert!(!debug_preview.contains("Secret Cloud Theme"));
    assert!(!debug_preview.contains("http://secret-proxy:8080"));
    assert!(!debug_preview.contains("cloud-secret"));

    let (_, replace_local_remote) = preview.changes(FirstSyncChoice::ReplaceLocal);
    assert_eq!(
        replace_local_remote,
        Vec::from([
            delete_excluded_op("/context_servers/private/command/env"),
            delete_excluded_op("/proxy"),
            delete_excluded_op("/theme"),
            set_op("/settings_sync/exclude", json!(["/theme"])),
        ])
    );
    let (_, merge_remote) = preview.changes(FirstSyncChoice::Merge);
    assert_eq!(
        merge_remote,
        Vec::from([
            delete_excluded_op("/context_servers/private/command/env"),
            delete_excluded_op("/proxy"),
            delete_excluded_op("/theme"),
            set_op("/settings_sync/exclude", json!(["/theme"])),
        ])
    );
    let (_, replace_remote_remote) = preview.changes(FirstSyncChoice::ReplaceRemote);
    assert_eq!(
        replace_remote_remote,
        Vec::from([
            delete_op("/context_servers/private"),
            delete_excluded_op("/context_servers/private/command/env"),
            delete_excluded_op("/proxy"),
            delete_excluded_op("/theme"),
            set_op("/settings_sync/exclude", json!(["/theme"])),
        ])
    );

    device.choose_first_sync(preview, FirstSyncChoice::ReplaceLocal, cx);
    settle(cx);
    assert_eq!(
        server.doc().unwrap().doc,
        json!({
            "tab_size": 4,
            "context_servers": {
                "private": {
                    "command": {
                        "path": "srv"
                    }
                }
            },
            "settings_sync": {
                "exclude": ["/theme"]
            }
        })
    );
}

#[gpui::test]
async fn test_remote_deletion_or_type_change_of_parent_with_excluded_child_keeps_local_and_syncs_unrelated(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let backend = Arc::new(FakeSettingsSyncBackend::default());
    let server_a = FakeSettingsSyncServer::in_group(backend.clone(), "team");
    let server_b = FakeSettingsSyncServer::in_group(backend, "team");
    let device_a = make_device(
        &server_a,
        "protect-a",
        r#"{
            "tab_size": 2,
            "context_servers": {
                "private": {
                    "command": "srv",
                    "env": { "API_KEY": "local-secret" }
                }
            },
            "terminal": {
                "font_size": 14,
                "env": { "TERM_SECRET": "keep-local" }
            },
            "settings_sync": { "enabled": true }
        }"#,
        cx,
    )
    .await;
    settle(cx);

    let events_a = subscribe_to_events(&device_a.engine, cx);
    let system_id_b = server_b.system_id().unwrap();
    update_host_via_server(&server_a, &system_id_b, Some("Other Mac"), None).await;

    let mut remote_delete_parent = seeded_doc(
        2,
        crate::settings_schema_epoch(),
        json!({
            "tab_size": 8,
            "terminal": { "font_size": 14 }
        }),
    );
    remote_delete_parent.updated_by_system_id = system_id_b.clone();
    server_b.set_doc(remote_delete_parent);

    sync(&device_a, cx);
    assert_eq!(device_a.activity(cx), SyncActivity::On);
    assert_eq!(
        count_events(&events_a, |event| matches!(
            event,
            SettingsSyncEvent::ConflictsResolved
        )),
        1
    );
    assert_eq!(
        device_a.settings_json().await,
        json!({
            "tab_size": 8,
            "context_servers": {
                "private": {
                    "command": "srv",
                    "env": { "API_KEY": "local-secret" }
                }
            },
            "terminal": {
                "font_size": 14,
                "env": { "TERM_SECRET": "keep-local" }
            },
            "settings_sync": { "enabled": true }
        })
    );
    assert_eq!(
        server_a.doc().unwrap().doc,
        json!({
            "tab_size": 8,
            "context_servers": {
                "private": {
                    "command": "srv"
                }
            },
            "terminal": { "font_size": 14 }
        })
    );
    let expected_delete_conflict = Vec::from([Conflict {
        path: SyncPath::from_segments(["context_servers", "private"]),
        local: Some(json!({ "command": "srv" })),
        local_unredacted: Some(json!({
            "command": "srv",
            "env": { "API_KEY": "local-secret" }
        })),
        remote: None,
        changed_by: Some(String::from("Other Mac")),
        resolution: ConflictResolution::KeptLocalForExclusions,
    }]);
    assert_eq!(
        recent_conflicts(&device_a.engine, cx),
        expected_delete_conflict
    );

    let pushes_after_protection = server_a.push_count();
    sync(&device_a, cx);
    assert_eq!(server_a.push_count(), pushes_after_protection);
    assert_eq!(
        recent_conflicts(&device_a.engine, cx),
        expected_delete_conflict
    );

    device_a
        .engine
        .update(cx, |engine, cx| {
            engine.revert_conflicts(&sync_paths(&["/context_servers/private"]), cx)
        })
        .await
        .unwrap();
    settle(cx);
    assert_eq!(
        device_a.settings_json().await,
        json!({
            "tab_size": 8,
            "terminal": {
                "font_size": 14,
                "env": { "TERM_SECRET": "keep-local" }
            },
            "settings_sync": { "enabled": true }
        })
    );
    assert_eq!(
        server_a.doc().unwrap().doc,
        json!({
            "tab_size": 8,
            "terminal": { "font_size": 14 }
        })
    );
    assert_eq!(recent_conflicts(&device_a.engine, cx), Vec::new());

    let current_version = server_b.doc().unwrap().version;
    let mut remote_non_object_parent = seeded_doc(
        current_version + 1,
        crate::settings_schema_epoch(),
        json!({
            "tab_size": 6,
            "terminal": null
        }),
    );
    remote_non_object_parent.updated_by_system_id = system_id_b;
    server_b.set_doc(remote_non_object_parent);

    sync(&device_a, cx);
    assert_eq!(device_a.activity(cx), SyncActivity::On);
    assert_eq!(
        device_a.settings_json().await,
        json!({
            "tab_size": 6,
            "terminal": {
                "font_size": 14,
                "env": { "TERM_SECRET": "keep-local" }
            },
            "settings_sync": { "enabled": true }
        })
    );
    assert_eq!(
        server_a.doc().unwrap().doc,
        json!({
            "tab_size": 6,
            "terminal": { "font_size": 14 }
        })
    );
    assert_eq!(
        recent_conflicts(&device_a.engine, cx),
        Vec::from([Conflict {
            path: SyncPath::from_segments(["terminal"]),
            local: Some(json!({ "font_size": 14 })),
            local_unredacted: Some(json!({
                "font_size": 14,
                "env": { "TERM_SECRET": "keep-local" }
            })),
            remote: Some(serde_json::Value::Null),
            changed_by: Some(String::from("Other Mac")),
            resolution: ConflictResolution::KeptLocalForExclusions,
        }])
    );

    let pushes_before_fixed_point = server_a.push_count();
    sync(&device_a, cx);
    assert_eq!(server_a.push_count(), pushes_before_fixed_point);

    device_a
        .engine
        .update(cx, |engine, cx| {
            engine.revert_conflicts(&sync_paths(&["/terminal"]), cx)
        })
        .await
        .unwrap();
    settle(cx);
    assert_eq!(
        device_a.settings_json().await,
        json!({
            "tab_size": 6,
            "terminal": null,
            "settings_sync": { "enabled": true }
        })
    );
    assert_eq!(
        server_a.doc().unwrap().doc,
        json!({
            "tab_size": 6,
            "terminal": null
        })
    );
    assert_eq!(recent_conflicts(&device_a.engine, cx), Vec::new());
}

#[gpui::test]
async fn test_external_write_before_apply_rolls_back_pending_apply_and_merges_on_retry(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let server = FakeSettingsSyncServer::new();
    let device = make_device(&server, "external-write-race", DEFAULT_SETTINGS, cx).await;
    settle(cx);
    let base_before = device.state().await.base.unwrap();
    assert_eq!(base_before.doc, json!({ "tab_size": 2 }));

    let fs_for_hook = device.fs.clone();
    let settings_path_for_hook = device.settings_path.clone();
    let state_path_for_hook = device.state_path.clone();
    let staged_had_pending_apply = Arc::new(AtomicBool::new(false));
    let staged_flag = staged_had_pending_apply.clone();
    device.engine.update(cx, |engine, _| {
        engine.set_before_apply_write_hook(move || {
            async move {
                let staged = load_state(&fs_for_hook, &state_path_for_hook).await;
                staged_flag.store(staged.pending_apply.is_some(), Ordering::SeqCst);
                fs_for_hook
                    .insert_file(
                        &settings_path_for_hook,
                        br#"{"tab_size":2,"vim_mode":true,"settings_sync":{"enabled":true}}"#
                            .to_vec(),
                    )
                    .await;
            }
            .boxed_local()
        });
    });

    change_remote(&server, json!({ "tab_size": 2, "buffer_font_size": 16 }));
    sync(&device, cx);

    let after_abort = device.state().await;
    assert_eq!(
        (
            staged_had_pending_apply.load(Ordering::SeqCst),
            after_abort.pending_apply,
            after_abort.base,
            device.settings_json().await,
        ),
        (
            true,
            None,
            Some(base_before),
            json!({ "tab_size": 2, "vim_mode": true, "settings_sync": { "enabled": true } }),
        )
    );

    settle(cx);
    let expected_cloud = json!({ "tab_size": 2, "buffer_font_size": 16, "vim_mode": true });
    let after_retry = device.state().await;
    assert_eq!(
        (
            device.activity(cx),
            device.settings_json().await,
            server.doc().unwrap().doc,
            after_retry.pending_apply,
            after_retry.base.map(|base| base.doc),
        ),
        (
            SyncActivity::On,
            json!({
                "tab_size": 2,
                "buffer_font_size": 16,
                "vim_mode": true,
                "settings_sync": { "enabled": true }
            }),
            expected_cloud.clone(),
            None,
            Some(expected_cloud),
        )
    );
}

#[gpui::test]
async fn test_distinct_settings_paths_under_same_data_dir_isolate_sync_state(
    cx: &mut TestAppContext,
) {
    init_test(cx);
    let server = FakeSettingsSyncServer::new();
    let fs = FakeFs::new(cx.background_executor.clone());
    let data_dir = PathBuf::from("/shared-data/settings_sync");
    let settings_path_a = PathBuf::from("/config-a/settings.json");
    let settings_path_b = PathBuf::from("/config-b/settings.json");
    let state_dir_a = paths::settings_sync_state_dir_for(&data_dir, &settings_path_a);
    let state_dir_b = paths::settings_sync_state_dir_for(&data_dir, &settings_path_b);
    assert_ne!(state_dir_a, state_dir_b);

    fs.insert_tree(
        Path::new("/config-a"),
        json!({ "settings.json": DEFAULT_SETTINGS }),
    )
    .await;
    fs.insert_tree(
        Path::new("/config-b"),
        json!({ "settings.json": DEFAULT_SETTINGS }),
    )
    .await;
    let state_path_a = state_dir_a.join("state.json");
    let state_path_b = state_dir_b.join("state.json");
    fs.create_dir(&state_dir_a).await.unwrap();
    fs.create_dir(&state_dir_b).await.unwrap();

    let device_a = make_device_with(
        server.clone(),
        fs.clone(),
        settings_path_a,
        state_path_a.clone(),
        cx,
    )
    .await;
    settle(cx);
    device_a.write_settings(tab_size_settings(4)).await;
    sync(&device_a, cx);
    assert_eq!(server.doc().unwrap().doc, json!({ "tab_size": 4 }));
    assert_eq!(
        device_a.state().await.base.unwrap().doc,
        json!({ "tab_size": 4 })
    );
    drop(device_a);

    insert_consented_state(&fs, &state_path_b).await;
    let device_b = make_device_at(
        server.clone(),
        fs.clone(),
        settings_path_b,
        state_path_b,
        cx,
    );
    settle(cx);
    assert_eq!(server.doc().unwrap().doc, json!({ "tab_size": 4 }));
    assert_eq!(device_b.state().await.base, None);
    let preview = device_b.first_sync_preview(cx);
    assert_eq!(preview.local, path_map(&[("/tab_size", json!(2))]));
    assert_eq!(preview.remote, path_map(&[("/tab_size", json!(4))]));

    device_b.choose_first_sync(preview, FirstSyncChoice::Merge, cx);
    settle(cx);
    assert_eq!(
        (
            device_b.settings_json().await,
            server.doc().unwrap().doc,
            load_state(&fs, &state_path_a).await.base.unwrap().doc,
            device_b.state().await.base.unwrap().doc,
        ),
        (
            json!({ "tab_size": 4, "settings_sync": { "enabled": true } }),
            json!({ "tab_size": 4 }),
            json!({ "tab_size": 4 }),
            json!({ "tab_size": 4 }),
        )
    );
}

const DEFAULT_SETTINGS: &str = r#"{"tab_size":2,"settings_sync":{"enabled":true}}"#;

fn tab_size_settings(tab_size: u64) -> String {
    format!(r#"{{"tab_size":{tab_size},"settings_sync":{{"enabled":true}}}}"#)
}

fn init_test(cx: &mut TestAppContext) {
    cx.update(|cx| {
        let store = SettingsStore::test(cx);
        cx.set_global(store);
        cx.set_staff(true);
    });
    set_switch_in_store(true, cx);
}

fn set_switch_in_store(enabled: bool, cx: &mut TestAppContext) {
    cx.update(|cx| {
        SettingsStore::update(cx, |store, cx| {
            store.update_user_settings(cx, |content| {
                content.settings_sync.get_or_insert_default().enabled = Some(enabled);
            });
        });
    });
}

fn set_feature_flag_in_store(enabled: bool, cx: &mut TestAppContext) {
    let value = if enabled { "on" } else { "off" };
    cx.update(|cx| {
        SettingsStore::update(cx, |store, cx| {
            store.register_setting::<FeatureFlagsSettings>();
            store.update_user_settings(cx, |content| {
                content.feature_flags.get_or_insert_default().insert(
                    String::from(SettingsSyncFeatureFlag::NAME),
                    String::from(value),
                );
            });
        });
    });
}

struct TestDevice {
    fs: Arc<FakeFs>,
    engine: Entity<SettingsSyncEngine>,
    settings_path: PathBuf,
    state_path: PathBuf,
}

impl TestDevice {
    async fn settings_text(&self) -> String {
        self.fs.load(&self.settings_path).await.unwrap()
    }

    async fn write_settings(&self, text: impl Into<Vec<u8>>) {
        self.fs.insert_file(&self.settings_path, text.into()).await;
    }

    async fn settings_json(&self) -> serde_json::Value {
        settings_json::parse_json_with_comments(&self.settings_text().await).unwrap()
    }

    async fn state(&self) -> SyncState {
        load_state(&self.fs, &self.state_path).await
    }

    fn pending_decision(&self, cx: &mut TestAppContext) -> Option<PendingDecision> {
        self.engine
            .read_with(cx, |engine, _| engine.pending_decision().cloned())
    }

    fn last_error(&self, cx: &mut TestAppContext) -> Option<String> {
        self.engine
            .read_with(cx, |engine, _| engine.status().last_error.clone())
    }

    fn activity(&self, cx: &mut TestAppContext) -> SyncActivity {
        self.engine.read_with(cx, |engine, cx| engine.activity(cx))
    }

    fn paused(&self, cx: &mut TestAppContext) -> bool {
        self.engine.read_with(cx, |engine, _| engine.paused())
    }

    fn handle_inputs_changed(&self, cx: &mut TestAppContext) {
        self.engine
            .update(cx, |engine, cx| engine.handle_inputs_changed(cx));
    }

    async fn accept_consent(&self, account_id: u32, cx: &mut TestAppContext) {
        self.engine
            .update(cx, |engine, cx| engine.accept_consent(account_id, cx))
            .await
            .unwrap();
    }

    fn first_sync_preview(&self, cx: &mut TestAppContext) -> FirstSyncPreview {
        match self.pending_decision(cx) {
            Some(PendingDecision::FirstSync(preview)) => preview,
            other => panic!("expected a first sync choice, got {other:?}"),
        }
    }

    fn choose_first_sync(
        &self,
        preview: FirstSyncPreview,
        choice: FirstSyncChoice,
        cx: &mut TestAppContext,
    ) {
        self.engine.update(cx, |engine, cx| {
            engine.choose_first_sync(preview, choice, cx);
        });
    }

    fn erase_group(
        &self,
        server: &FakeSettingsSyncServer,
        cx: &mut TestAppContext,
    ) -> Task<anyhow::Result<()>> {
        self.engine.update(cx, |engine, cx| {
            engine.erase_cloud_data(
                SyncedSettingsErasureScope::Group,
                FAKE_ACCOUNT_ID,
                server.group_id(),
                server.device_id(),
                cx,
            )
        })
    }

    async fn join_group(&self, group_id: &str, cx: &mut TestAppContext) {
        self.engine
            .update(cx, |engine, cx| {
                engine.join_group(
                    FAKE_ACCOUNT_ID,
                    SyncedSettingsGroupTarget::Existing {
                        group_id: String::from(group_id),
                    },
                    String::from("laptop"),
                    cx,
                )
            })
            .await
            .unwrap();
    }

    async fn move_to_group(&self, group_id: &str, cx: &mut TestAppContext) {
        let hosts = self
            .engine
            .update(cx, |engine, cx| engine.list_hosts(FAKE_ACCOUNT_ID, cx))
            .await
            .unwrap();
        let system_id = self
            .engine
            .read_with(cx, |engine, _| engine.this_system_id())
            .unwrap();
        let current_host = hosts
            .hosts
            .into_iter()
            .find(|host| host.system_id == system_id)
            .unwrap();
        self.engine
            .update(cx, |engine, cx| {
                engine.move_current_host(
                    FAKE_ACCOUNT_ID,
                    current_host.id,
                    current_host.group_id,
                    SyncedSettingsGroupTarget::Existing {
                        group_id: String::from(group_id),
                    },
                    cx,
                )
            })
            .await
            .unwrap();
    }
}

async fn make_device(
    server: &Arc<FakeSettingsSyncServer>,
    name: &str,
    settings_text: &str,
    cx: &mut TestAppContext,
) -> TestDevice {
    let (fs, settings_path, state_path) = insert_device_files(name, settings_text, cx).await;
    make_device_with(server.clone(), fs, settings_path, state_path, cx).await
}

async fn make_consented_device(
    server: &Arc<FakeSettingsSyncServer>,
    name: &str,
    settings_text: &str,
    cx: &mut TestAppContext,
) -> TestDevice {
    let (fs, settings_path, state_path) = insert_device_files(name, settings_text, cx).await;
    insert_consented_state(&fs, &state_path).await;
    make_device_at(server.clone(), fs, settings_path, state_path, cx)
}

async fn make_default_paths_device(
    server: &Arc<FakeSettingsSyncServer>,
    settings_text: &str,
    cx: &mut TestAppContext,
) -> TestDevice {
    let fs = FakeFs::new(cx.background_executor.clone());
    fs.insert_tree(
        paths::config_dir(),
        json!({ "settings.json": settings_text }),
    )
    .await;
    let state_path = paths::settings_sync_state_dir().join("state.json");
    fs.create_dir(state_path.parent().unwrap()).await.unwrap();
    make_device_with(
        server.clone(),
        fs,
        paths::settings_file().clone(),
        state_path,
        cx,
    )
    .await
}

async fn start_default_synced_device(
    cx: &mut TestAppContext,
) -> (Arc<FakeSettingsSyncServer>, TestDevice) {
    init_test(cx);
    let server = FakeSettingsSyncServer::new();
    let device = make_default_paths_device(&server, DEFAULT_SETTINGS, cx).await;
    settle(cx);
    assert_eq!(device.activity(cx), SyncActivity::On);
    (server, device)
}

async fn make_device_with(
    server: Arc<FakeSettingsSyncServer>,
    fs: Arc<FakeFs>,
    settings_path: PathBuf,
    state_path: PathBuf,
    cx: &mut TestAppContext,
) -> TestDevice {
    insert_consented_state(&fs, &state_path).await;
    let device = make_device_at(server, fs, settings_path, state_path, cx);
    cx.update(|cx| {
        cx.subscribe(&device.engine, |engine, event: &SettingsSyncEvent, cx| {
            if let SettingsSyncEvent::DecisionRequired = event
                && let Some(PendingDecision::FirstSync(preview)) =
                    engine.read(cx).pending_decision().cloned()
            {
                engine.update(cx, |engine, cx| {
                    engine.choose_first_sync(preview, FirstSyncChoice::Merge, cx)
                });
            }
        })
        .detach();
    });
    device
}

async fn insert_device_files(
    name: &str,
    settings_text: &str,
    cx: &mut TestAppContext,
) -> (Arc<FakeFs>, PathBuf, PathBuf) {
    let fs = FakeFs::new(cx.background_executor.clone());
    let root = PathBuf::from(format!("/{name}"));
    fs.insert_tree(&root, json!({ "settings.json": settings_text }))
        .await;
    (fs, root.join("settings.json"), root.join("sync_state.json"))
}

async fn insert_consented_state(fs: &FakeFs, state_path: &Path) {
    if !fs.is_file(state_path).await {
        let state = SyncState {
            format_version: 1,
            user_id: Some(FAKE_ACCOUNT_ID),
            consented: true,
            group_id: None,
            device_id: None,
            base: None,
            pending_pushes: Vec::new(),
            pending_apply: None,
            force_first_sync: false,
            require_server_bump: false,
        };
        fs.insert_file(state_path, serde_json::to_vec(&state).unwrap())
            .await;
    }
}

fn make_device_at(
    server: Arc<FakeSettingsSyncServer>,
    fs: Arc<FakeFs>,
    settings_path: PathBuf,
    state_path: PathBuf,
    cx: &mut TestAppContext,
) -> TestDevice {
    let engine = cx.new(|cx| {
        SettingsSyncEngine::new(
            server,
            fs.clone(),
            SyncedDocument {
                file_path: settings_path.clone(),
                ..SyncedDocument::user_settings()
            },
            state_path.clone(),
            cx,
        )
    });
    TestDevice {
        fs,
        engine,
        settings_path,
        state_path,
    }
}

async fn block_settings_file_queue(cx: &mut TestAppContext) -> oneshot::Sender<()> {
    let (release_queue, wait_for_queue) = oneshot::channel::<()>();
    let (queue_entered, wait_for_entry) = oneshot::channel::<()>();
    cx.update(|cx| {
        cx.global::<SettingsStore>()
            .enqueue_settings_file_job(move |_| {
                async move {
                    queue_entered.send(()).unwrap();
                    wait_for_queue.await.unwrap();
                    anyhow::Ok(())
                }
                .boxed_local()
            });
    });
    wait_for_entry.await.unwrap();
    release_queue
}

async fn update_host_via_server(
    server: &FakeSettingsSyncServer,
    target_system_id: &str,
    label: Option<&str>,
    target_group_id: Option<&str>,
) {
    let host = server
        .list_hosts(FAKE_ACCOUNT_ID)
        .await
        .unwrap()
        .into_iter()
        .find(|host| host.system_id == target_system_id)
        .unwrap();
    server
        .update_host(
            FAKE_ACCOUNT_ID,
            target_system_id,
            UpdateSyncedSettingsHostBody {
                label: label.map(String::from),
                group: target_group_id.map(|group_id| SyncedSettingsGroupTarget::Existing {
                    group_id: String::from(group_id),
                }),
                expected_device_id: host.id,
                expected_current_group_id: target_group_id.map(|_| host.group_id),
            },
        )
        .await
        .unwrap();
}

fn sync(device: &TestDevice, cx: &mut TestAppContext) {
    device.engine.update(cx, |engine, _| engine.schedule_sync());
    settle(cx);
}

fn settle(cx: &mut TestAppContext) {
    cx.run_until_parked();
    cx.executor().advance_clock(SYNC_DEBOUNCE);
    cx.run_until_parked();
}

fn subscribe_to_events(
    engine: &Entity<SettingsSyncEngine>,
    cx: &mut TestAppContext,
) -> Arc<Mutex<Vec<SettingsSyncEvent>>> {
    let events = Arc::new(Mutex::new(Vec::new()));
    cx.update(|cx| {
        cx.subscribe(engine, {
            let events = events.clone();
            move |_, event: &SettingsSyncEvent, _| events.lock().push(event.clone())
        })
        .detach();
    });
    events
}

fn recent_conflicts(engine: &Entity<SettingsSyncEngine>, cx: &mut TestAppContext) -> Vec<Conflict> {
    engine.read_with(cx, |engine, _| {
        engine
            .recent_conflicts()
            .map(|batch| batch.conflicts.clone())
            .unwrap_or_default()
    })
}

async fn load_state(fs: &FakeFs, state_file_path: &Path) -> SyncState {
    serde_json::from_str(&fs.load(state_file_path).await.unwrap()).unwrap()
}

fn count_events(
    events: &Mutex<Vec<SettingsSyncEvent>>,
    is_counted: impl Fn(&SettingsSyncEvent) -> bool,
) -> usize {
    events
        .lock()
        .iter()
        .filter(|event| is_counted(event))
        .count()
}

fn erased_count(events: &Mutex<Vec<SettingsSyncEvent>>) -> usize {
    count_events(events, |event| matches!(event, SettingsSyncEvent::Erased))
}

fn seeded_doc(version: u64, schema_epoch: u64, doc: serde_json::Value) -> SyncedSettings {
    SyncedSettings {
        version,
        schema_epoch,
        doc,
        updated_by_system_id: String::from("seeding-device"),
        provenance: BTreeMap::new(),
        last_redaction_version: 0,
        tombstone_floor_version: 0,
    }
}

fn set_op(pointer: &str, value: serde_json::Value) -> PreviewChange {
    PreviewChange::Set {
        path: SyncPath::parse(pointer).unwrap(),
        value,
    }
}

fn delete_op(pointer: &str) -> PreviewChange {
    PreviewChange::Delete {
        path: SyncPath::parse(pointer).unwrap(),
    }
}

fn delete_excluded_op(pointer: &str) -> PreviewChange {
    PreviewChange::DeleteExcluded {
        path: SyncPath::parse(pointer).unwrap(),
    }
}

fn change_remote(server: &FakeSettingsSyncServer, doc: serde_json::Value) {
    server.push_remote_doc(doc);
}

fn sync_paths(pointers: &[&str]) -> Vec<SyncPath> {
    pointers
        .iter()
        .map(|pointer| SyncPath::parse(pointer).unwrap())
        .collect()
}

fn path_map(entries: &[(&str, serde_json::Value)]) -> PathMap {
    entries
        .iter()
        .map(|(pointer, value)| (SyncPath::parse(pointer).unwrap(), value.clone()))
        .collect()
}
