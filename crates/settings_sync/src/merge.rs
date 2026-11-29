use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::Bound;

use anyhow::{Context as _, Result};
use cloud_api_client::SyncedSettingsPathProvenance;
use serde_json::{Map, Number, Value};
use settings_content::{PlatformOverrides, ReleaseChannelOverrides};
use settings_json::{
    find_duplicate_object_key_paths, infer_json_indent_size, parse_json_with_comments,
    replace_object_value_in_json_text,
};

use crate::classifier::DocumentClassifier;
use crate::sync_path::SyncPath;

pub type PathMap = BTreeMap<SyncPath, Value>;

pub const SETTINGS_SYNC_KEY: &str = "settings_sync";
pub const SETTINGS_SYNC_ENABLED_KEY: &str = "enabled";
pub const SETTINGS_SYNC_EXCLUDE_KEY: &str = "exclude";
pub const MAX_EXCLUSIONS: usize = 1024;
pub const MAX_EXCLUSION_BYTES: usize = 64 * 1024;

pub(crate) const BUILT_IN_EXCLUSIONS: &[&[&str]] = &[
    &[SETTINGS_SYNC_KEY, SETTINGS_SYNC_ENABLED_KEY],
    &["proxy"],
    &["edit_predictions", "copilot", "proxy"],
    &["edit_predictions", "copilot", "proxy_no_verify"],
    &["server_url"],
    &["credentials_url"],
    &["ssh_connections"],
    &["wsl_connections"],
    &["dev_container_connections"],
    &["audio", "experimental.input_audio_device"],
    &["audio", "experimental.output_audio_device"],
    &["terminal", "env"],
    &["lsp", "*", "binary", "env"],
    &["dap", "*", "env"],
    &["context_servers", "*", "env"],
    &["context_servers", "*", "command", "env"],
    &["context_servers", "*", "headers"],
    &["context_servers", "*", "oauth"],
    &["context_servers", "*", "settings"],
    &["agent_servers", "*", "env"],
    &["language_models", "anthropic", "custom_headers"],
    &["language_models", "bedrock", "custom_headers"],
    &["language_models", "deepseek", "custom_headers"],
    &["language_models", "google", "custom_headers"],
    &["language_models", "llama.cpp", "custom_headers"],
    &["language_models", "lmstudio", "api_key"],
    &["language_models", "lmstudio", "custom_headers"],
    &["language_models", "mistral", "custom_headers"],
    &["language_models", "ollama", "custom_headers"],
    &["language_models", "opencode", "custom_headers"],
    &["language_models", "open_router", "custom_headers"],
    &["language_models", "openai", "custom_headers"],
    &["language_models", "vercel_ai_gateway", "custom_headers"],
    &["language_models", "x_ai", "custom_headers"],
    &[
        "language_models",
        "openai_compatible",
        "*",
        "custom_headers",
    ],
    &[
        "language_models",
        "anthropic_compatible",
        "*",
        "custom_headers",
    ],
];

const EXCLUSION_LIST_PATH: [&str; 2] = [SETTINGS_SYNC_KEY, SETTINGS_SYNC_EXCLUDE_KEY];
const POINTER_EDGE_WHITESPACE: [char; 4] = [' ', '\t', '\r', '\n'];

pub struct ThreeWayMerge {
    pub merged: PathMap,
    pub conflicts: Vec<SyncPath>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SyncOp {
    Set { path: SyncPath, value: Value },
    Delete { path: SyncPath },
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ExclusionPattern(Vec<PatternSegment>);

impl ExclusionPattern {
    pub fn parse(pointer: &str) -> Option<Self> {
        if pointer == "/" {
            return Some(Self(Vec::new()));
        }
        SyncPath::parse(pointer)
            .map(|path| Self::from_segments(path.segments().iter().map(String::as_str)))
    }

    pub fn from_segments<'a>(segments: impl IntoIterator<Item = &'a str>) -> Self {
        Self(
            segments
                .into_iter()
                .map(|segment| match segment {
                    "*" => PatternSegment::AnyOne,
                    _ => PatternSegment::Literal(segment.to_owned()),
                })
                .collect(),
        )
    }

    fn covers(&self, path: &SyncPath) -> bool {
        self.0.len() <= path.segments().len() && self.matches_prefix_of(path)
    }

    fn remainder_below(&self, path: &SyncPath) -> Option<&[PatternSegment]> {
        let remainder = self.0.get(path.segments().len()..)?;
        (!remainder.is_empty() && self.matches_prefix_of(path)).then_some(remainder)
    }

    fn matches_prefix_of(&self, path: &SyncPath) -> bool {
        self.0
            .iter()
            .zip(path.segments())
            .all(|(segment, key)| segment.matches(key))
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ExclusionSet {
    patterns: BTreeSet<ExclusionPattern>,
}

impl ExclusionSet {
    pub fn built_in() -> Self {
        let mut exclusions = Self::built_in_root();
        let override_keys = ReleaseChannelOverrides::OVERRIDE_KEYS
            .iter()
            .chain(PlatformOverrides::OVERRIDE_KEYS);
        for exclusion in BUILT_IN_EXCLUSIONS {
            for override_key in override_keys.clone() {
                exclusions.insert(ExclusionPattern::from_segments(
                    std::iter::once(*override_key).chain(exclusion.iter().copied()),
                ));
            }
            exclusions.insert(ExclusionPattern::from_segments(
                ["profiles", "*", "settings"]
                    .into_iter()
                    .chain(exclusion.iter().copied()),
            ));
        }
        exclusions
    }

    pub fn built_in_root() -> Self {
        Self {
            patterns: BUILT_IN_EXCLUSIONS
                .iter()
                .map(|exclusion| ExclusionPattern::from_segments(exclusion.iter().copied()))
                .collect(),
        }
    }

    pub fn insert(&mut self, pattern: ExclusionPattern) {
        self.patterns.insert(pattern);
    }

    pub fn extend_from_pointers<'a>(&mut self, pointers: impl IntoIterator<Item = &'a str>) {
        self.patterns
            .extend(pointers.into_iter().filter_map(ExclusionPattern::parse));
    }

    pub fn extend_from_doc(&mut self, doc: &Value) {
        if let Some(list) = value_at_path(doc, &exclusion_list_path()) {
            self.extend_from_list(list);
        }
    }

    pub fn extend_from_list(&mut self, exclusion_list: &Value) {
        if let Value::Array(pointers) = exclusion_list {
            self.extend_from_pointers(pointers.iter().filter_map(Value::as_str));
        }
    }

    pub fn is_excluded(&self, path: &SyncPath) -> bool {
        !is_exclusion_list(path) && self.patterns.iter().any(|pattern| pattern.covers(path))
    }

    pub(crate) fn overlaps(&self, path: &SyncPath) -> bool {
        self.patterns
            .iter()
            .any(|pattern| pattern.matches_prefix_of(path))
    }

    pub(crate) fn has_pattern_below(&self, path: &SyncPath) -> bool {
        !is_exclusion_list(path)
            && self
                .patterns
                .iter()
                .any(|pattern| pattern.remainder_below(path).is_some())
    }

    pub fn pointers(&self) -> Vec<String> {
        self.patterns
            .iter()
            .map(|pattern| {
                if pattern.0.is_empty() {
                    return String::from("/");
                }
                pattern
                    .0
                    .iter()
                    .map(|segment| match segment {
                        PatternSegment::AnyOne => String::from("/*"),
                        PatternSegment::Literal(literal) => {
                            SyncPath::from_segments([literal.as_str()]).to_string()
                        }
                    })
                    .collect()
            })
            .collect()
    }

    pub fn strip(&self, paths: &mut PathMap) {
        paths.retain(|path, value| !self.redact_entry(path, value));
    }

    pub fn excluded_paths(&self, paths: &PathMap) -> Vec<SyncPath> {
        let mut excluded = BTreeSet::new();
        for (path, value) in paths {
            if is_exclusion_list(path) {
                continue;
            }
            if self.is_excluded(path) {
                excluded.insert(path.clone());
            } else {
                self.collect_matched_subpaths(path, value, path.clone(), &mut excluded);
            }
        }
        deduplicate_ancestor_paths(excluded)
    }

    pub fn restore_protecting_exclusions(
        &self,
        local: &PathMap,
        merged: &mut PathMap,
    ) -> (PathMap, Vec<(SyncPath, Option<Value>)>) {
        let mut protected = BTreeMap::new();
        let restored = self.restore_with(local, merged.clone(), |restored, conflict| {
            let root = match conflict {
                RestoreConflict::Blocked(ancestor, path, kind) => {
                    log::warn!("settings sync: keeping local {ancestor} to protect {kind} {path}");
                    ancestor
                }
                RestoreConflict::Incompatible(path) => {
                    log::warn!("settings sync: keeping local {path} to protect local excluded parts");
                    path.clone()
                }
                RestoreConflict::DeletedParent(path) => {
                    let root = blocking_ancestor(restored, path).unwrap_or_else(|| path.clone());
                    log::warn!(
                        "settings sync: keeping local {root} to protect local excluded parts of {path}"
                    );
                    root
                }
            };
            preserve_local_subtree(self, local, merged, restored, &mut protected, root);
        });
        (restored, protected.into_iter().collect())
    }

    pub fn restore_reporting_drops(
        &self,
        local: &PathMap,
        merged: &PathMap,
    ) -> (PathMap, Vec<SyncPath>) {
        let mut dropped = Vec::new();
        let restored = self.restore_with(local, merged.clone(), |_, conflict| match conflict {
            RestoreConflict::Blocked(ancestor, path, kind) => {
                log::warn!(
                    "settings sync: dropping {kind} {path}, the synced value at {ancestor} has no room for it"
                );
                if !dropped.contains(&ancestor) {
                    dropped.push(ancestor);
                }
            }
            RestoreConflict::Incompatible(path) => {
                log::warn!(
                    "settings sync: dropping local excluded parts of {path}, the synced value has no room for them"
                );
                dropped.push(path.clone());
            }
            RestoreConflict::DeletedParent(path) => {
                log::warn!(
                    "settings sync: dropping local excluded parts of {path}, the synced settings no longer hold it"
                );
                dropped.push(path.clone());
            }
        });
        (restored, dropped)
    }

    pub(crate) fn strip_remote(&self, paths: &mut PathMap) {
        paths.retain(|path, value| {
            !(self.redact_entry(path, value)
                && (self.is_excluded(path) || !is_empty_object(Some(value))))
        });
    }

    pub(crate) fn strip_doc_for_migration(
        &self,
        classifier: &DocumentClassifier,
        doc: &Value,
    ) -> Value {
        let mut stripped = self.stripped_doc(classifier, doc);
        if let Some(list) = value_at_path(doc, &exclusion_list_path()) {
            set_at_path(&mut stripped, &exclusion_list_path(), list.clone());
        }
        stripped
    }

    pub(crate) fn local_view<'a>(
        &self,
        local: &PathMap,
        synced_paths: impl IntoIterator<Item = &'a SyncPath>,
    ) -> PathMap {
        let mut view = local.clone();
        self.strip(&mut view);
        for path in synced_paths {
            let local_is_object =
                local.get(path).is_some_and(Value::is_object) || has_strict_descendant(local, path);
            if local_is_object && !holds_at_or_below(&view, path) {
                view.insert(path.clone(), Value::Object(Map::new()));
            }
        }
        view
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn remove_from_doc(&self, doc: &mut Value) {
        let exclusion_list = value_at_path(doc, &exclusion_list_path()).cloned();
        for pattern in &self.patterns {
            if pattern.0.is_empty() {
                *doc = Value::Object(Map::new());
            } else {
                remove_matching(doc, &pattern.0);
            }
        }
        if let Some(list) = exclusion_list {
            set_at_path(doc, &exclusion_list_path(), list);
        }
    }

    pub(crate) fn upload_differences(
        &self,
        classifier: &DocumentClassifier,
        doc: &Value,
        reference: &Value,
    ) -> Vec<SyncPath> {
        let mut differences = Vec::new();
        collect_differences(
            Some(&self.stripped_doc(classifier, doc)),
            Some(&self.stripped_doc(classifier, reference)),
            SyncPath::root(),
            &mut differences,
        );
        differences
    }

    pub(crate) fn excluded_parts(&self, path: &SyncPath, value: &Value) -> Option<Value> {
        if is_exclusion_list(path) {
            return None;
        }
        let mut matched = BTreeSet::new();
        self.collect_matched_subpaths(path, value, SyncPath::root(), &mut matched);
        let matched = deduplicate_ancestor_paths(matched);
        if matched.is_empty() {
            return None;
        }
        if matched.iter().any(|subpath| subpath.segments().is_empty()) {
            return Some(value.clone());
        }
        let mut extracted = Value::Object(Map::new());
        for subpath in matched {
            if let Some(subvalue) = value_at_path(value, &subpath) {
                set_at_path(&mut extracted, &subpath, subvalue.clone());
            }
        }
        Some(extracted)
    }

    pub(crate) fn redact_entry(&self, path: &SyncPath, value: &mut Value) -> bool {
        if self.is_excluded(path) {
            return true;
        }
        !is_exclusion_list(path)
            && self.patterns.iter().any(|pattern| {
                pattern
                    .remainder_below(path)
                    .is_some_and(|remainder| redact_matching(value, remainder))
            })
    }

    fn stripped_doc(&self, classifier: &DocumentClassifier, doc: &Value) -> Value {
        let mut paths = flatten_doc(classifier, doc);
        self.strip(&mut paths);
        unflatten(&paths)
    }

    fn collect_matched_subpaths(
        &self,
        path: &SyncPath,
        value: &Value,
        prefix: SyncPath,
        out: &mut BTreeSet<SyncPath>,
    ) {
        for remainder in self
            .patterns
            .iter()
            .filter_map(|pattern| pattern.remainder_below(path))
        {
            collect_excluded_paths(value, remainder, prefix.clone(), out);
        }
    }

    fn restore_with(
        &self,
        local: &PathMap,
        mut restored: PathMap,
        mut on_conflict: impl FnMut(&mut PathMap, RestoreConflict<'_>),
    ) -> PathMap {
        for (path, local_value) in local {
            if is_exclusion_list(path) {
                continue;
            }
            let placement = if self.is_excluded(path) {
                Some((local_value.clone(), "local excluded"))
            } else if let Some(excluded_parts) = self.excluded_parts(path, local_value) {
                match restored.get_mut(path) {
                    Some(restored_value) if is_empty_object(Some(restored_value)) => {
                        *restored_value = excluded_parts;
                        None
                    }
                    Some(restored_value) => {
                        if !merge_keeping(restored_value, excluded_parts) {
                            on_conflict(&mut restored, RestoreConflict::Incompatible(path));
                        }
                        None
                    }
                    None if self.redact_entry(path, &mut local_value.clone()) => {
                        Some((excluded_parts, "local excluded parts of"))
                    }
                    None => {
                        on_conflict(&mut restored, RestoreConflict::DeletedParent(path));
                        None
                    }
                }
            } else {
                None
            };
            if let Some((value, kind)) = placement {
                if let Some(ancestor) = blocking_ancestor(&restored, path) {
                    on_conflict(
                        &mut restored,
                        RestoreConflict::Blocked(ancestor, path, kind),
                    );
                } else {
                    restore_excluded_entry(&mut restored, path, value);
                }
            }
        }
        restored
    }
}

pub fn flatten_doc(classifier: &DocumentClassifier, doc: &Value) -> PathMap {
    let mut paths = PathMap::new();
    if let Value::Object(object) = doc {
        let root_view = classifier.container_view(classifier.root_schema());
        for (key, value) in object {
            let child_schema = root_view.as_ref().and_then(|view| view.child_schema(key));
            flatten_value(
                classifier,
                child_schema,
                SyncPath::root().join(key),
                value,
                &mut paths,
            );
        }
    }
    paths
}

pub fn unflatten(paths: &PathMap) -> Value {
    let mut doc = Value::Object(Map::new());
    for (path, value) in paths {
        set_at_path(&mut doc, path, value.clone());
    }
    doc
}

pub fn value_under(paths: &PathMap, path: &SyncPath) -> Option<Value> {
    if let Some(value) = paths.get(path) {
        return Some(value.clone());
    }
    let depth = path.segments().len();
    let descendants = descendants_of(paths, path)
        .map(|(descendant, value)| {
            (
                SyncPath::from_segments(descendant.segments().iter().skip(depth).cloned()),
                value.clone(),
            )
        })
        .collect::<PathMap>();
    (!descendants.is_empty()).then(|| unflatten(&descendants))
}

pub fn invalid_exclusion_list(doc: &Value) -> Option<String> {
    let root = doc.as_object()?;
    let list_path = exclusion_list_path();
    if let Some(settings_sync) = root.get(SETTINGS_SYNC_KEY) {
        if !settings_sync.is_object() {
            return Some(format!("/{SETTINGS_SYNC_KEY} must be an object"));
        }
        match settings_sync.get(SETTINGS_SYNC_EXCLUDE_KEY) {
            None => {}
            Some(Value::Array(pointers)) => {
                if let Some(pointer) = pointers
                    .iter()
                    .find(|pointer| !pointer.as_str().is_some_and(is_valid_exclusion_pointer))
                {
                    return Some(format!(
                        "{list_path} holds {pointer}, which is not a valid exclusion"
                    ));
                }
            }
            Some(_) => return Some(format!("{list_path} must be a list of exclusions")),
        }
    }
    let override_blocks = ReleaseChannelOverrides::OVERRIDE_KEYS
        .iter()
        .chain(PlatformOverrides::OVERRIDE_KEYS)
        .filter_map(|key| Some((SyncPath::root().join(key), root.get(*key)?)));
    let profile_blocks = root
        .get("profiles")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(name, profile)| {
            Some((
                SyncPath::from_segments(["profiles", name.as_str(), "settings"]),
                profile.get("settings")?,
            ))
        });
    override_blocks
        .chain(profile_blocks)
        .find_map(|(block_path, block)| {
            block
                .get(SETTINGS_SYNC_KEY)?
                .get(SETTINGS_SYNC_EXCLUDE_KEY)?;
            Some(format!(
                "{block_path} holds a list of sync exclusions, move its entries to {list_path}"
            ))
        })
}

pub fn partial_exclusion(classifier: &DocumentClassifier, doc: &Value) -> Option<String> {
    let list_path = exclusion_list_path();
    let built_in = ExclusionSet::built_in();
    value_at_path(doc, &list_path)?.as_array()?.iter().find_map(|pointer| {
        let path = SyncPath::parse(pointer.as_str().filter(|&raw| raw != "/")?)?;
        if built_in.is_excluded(&path) {
            return None;
        }
        let covering = Value::String(classifier.setting_split_by(&path)?.to_string());
        Some(format!(
            "{list_path} holds {pointer}, which excludes only a part of a setting; exclude the whole setting with {covering} instead"
        ))
    })
}

pub fn is_valid_exclusion_pointer(pointer: &str) -> bool {
    pointer == "/"
        || pointer
            .strip_prefix('/')
            .unwrap_or(pointer)
            .split('/')
            .all(is_valid_exclusion_segment)
}

pub fn merge_three_way(base: &PathMap, local: &PathMap, remote: &PathMap) -> ThreeWayMerge {
    merge_three_way_inner(None, base, local, local, remote)
}

pub fn merge_three_way_with_classifier(
    classifier: &DocumentClassifier,
    base: &PathMap,
    local: &PathMap,
    local_full: &PathMap,
    remote: &PathMap,
) -> ThreeWayMerge {
    merge_three_way_inner(Some(classifier), base, local, local_full, remote)
}

pub fn diff_paths(current: &PathMap, target: &PathMap) -> Vec<SyncOp> {
    let mut deletions = Vec::new();
    let mut updates = Vec::new();
    for path in current.keys().chain(target.keys()).collect::<BTreeSet<_>>() {
        match (current.get(path), target.get(path)) {
            (Some(current_value), Some(target_value)) if current_value == target_value => {}
            (_, Some(target_value)) => updates.push(SyncOp::Set {
                path: path.clone(),
                value: target_value.clone(),
            }),
            (Some(_), None) => deletions.push(SyncOp::Delete { path: path.clone() }),
            (None, None) => {}
        }
    }
    deletions.extend(updates);
    deletions
}

pub fn apply_target_to_text(
    classifier: &DocumentClassifier,
    text: &str,
    current: &PathMap,
    target: &PathMap,
) -> Result<String> {
    let ops = diff_paths(current, target)
        .into_iter()
        .flat_map(|op| match op {
            SyncOp::Delete { path }
                if is_empty_object(current.get(&path)) && has_strict_descendant(target, &path) =>
            {
                Vec::new()
            }
            SyncOp::Set { path, value }
                if is_empty_object(Some(&value)) && has_strict_descendant(current, &path) =>
            {
                Vec::new()
            }
            SyncOp::Set { path, value } => {
                let existing = current.get(&path);
                object_edits(path, existing, value)
            }
            delete => Vec::from([delete]),
        })
        .collect::<Vec<_>>();
    if ops.is_empty() {
        return Ok(String::from(text));
    }
    if let Some(duplicate) = find_duplicate_object_key_paths(text).first() {
        let duplicate = SyncPath::from_segments(duplicate.iter().map(String::as_str));
        anyhow::bail!("settings file contains duplicate keys at {duplicate}");
    }
    let tab_size = infer_json_indent_size(text);
    let mut new_text = String::from(text);
    let apply_edit = |text: &mut String, path: &SyncPath, value: Option<&Value>| {
        let (range, replacement) =
            replace_object_value_in_json_text(text, path.segments(), tab_size, value);
        text.replace_range(range, &replacement);
    };
    for op in &ops {
        match op {
            SyncOp::Set { path, value } => apply_edit(&mut new_text, path, Some(value)),
            SyncOp::Delete { path } => apply_edit(&mut new_text, path, None),
        }
    }
    let mut applied = parse_json_with_comments::<Value>(&new_text)
        .context("applying synced settings produced unparsable text")?;
    let target_doc = unflatten(target);
    for op in &ops {
        let SyncOp::Delete { path } = op else {
            continue;
        };
        for ancestor in strict_ancestors(path) {
            if value_at_path(&target_doc, &ancestor).is_some()
                || !is_empty_object(value_at_path(&applied, &ancestor))
            {
                break;
            }
            apply_edit(&mut new_text, &ancestor, None);
            remove_at_path(&mut applied, &ancestor);
        }
    }
    let applied = parse_json_with_comments::<Value>(&new_text)
        .context("applying synced settings produced unparsable text")?;
    let applied_paths = flatten_doc(classifier, &applied);
    if applied_paths != *target {
        let mismatched = applied_paths
            .keys()
            .chain(target.keys())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|path| applied_paths.get(*path) != target.get(*path))
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        anyhow::bail!(
            "applying synced settings produced unexpected values at {}",
            mismatched.join(", ")
        );
    }
    Ok(new_text)
}

pub(crate) fn is_valid_exclusion_segment(segment: &str) -> bool {
    if segment.is_empty()
        || segment == "*"
        || segment == "**"
        || segment.contains('\0')
        || segment.starts_with(POINTER_EDGE_WHITESPACE)
        || segment.ends_with(POINTER_EDGE_WHITESPACE)
    {
        return false;
    }
    let mut bytes = segment.as_bytes().iter();
    while let Some(&byte) = bytes.next() {
        if byte == b'~' && !matches!(bytes.next().copied(), Some(b'0' | b'1')) {
            return false;
        }
    }
    true
}

pub(crate) fn merged_exclusion_list(
    base: Option<&PathMap>,
    local: &PathMap,
    remote: &PathMap,
) -> Option<Value> {
    let list_path = exclusion_list_path();
    merge_exclusion_lists(
        base.and_then(|base| base.get(&list_path)),
        local.get(&list_path),
        remote.get(&list_path),
    )
}

pub(crate) fn merged_exclusion_list_from_docs(
    base: Option<&Value>,
    local: &Value,
    remote: Option<&Value>,
) -> Option<Value> {
    let list_path = exclusion_list_path();
    merge_exclusion_lists(
        base.and_then(|doc| value_at_path(doc, &list_path)),
        value_at_path(local, &list_path),
        remote.and_then(|doc| value_at_path(doc, &list_path)),
    )
}

pub(crate) fn union_exclusion_list(merged: &mut PathMap, local: &PathMap, remote: &PathMap) {
    let list_path = exclusion_list_path();
    if let Some(list) = merge_exclusion_lists(None, local.get(&list_path), remote.get(&list_path)) {
        merged.retain(|path, _| !list_path.starts_with(path) || *path == list_path);
        merged.insert(list_path, list);
    }
}

pub(crate) fn has_missing_base_leaf(base: &PathMap, remote: &PathMap) -> bool {
    base.iter()
        .any(|(path, base_value)| value_has_missing_leaf(base_value, remote.get(path)))
}

pub(crate) fn has_ambiguous_missing_base_leaf(
    base: &PathMap,
    remote: &PathMap,
    local: &PathMap,
    provenance: &BTreeMap<String, SyncedSettingsPathProvenance>,
    base_server_version: u64,
) -> bool {
    reconcile_redacted_base(base, remote, Some(local), provenance, base_server_version).1
}

pub(crate) fn strip_redacted_from_base(
    base: &PathMap,
    remote: &PathMap,
    provenance: &BTreeMap<String, SyncedSettingsPathProvenance>,
    base_server_version: u64,
) -> PathMap {
    reconcile_redacted_base(base, remote, None, provenance, base_server_version).0
}

pub(crate) fn deduplicate_ancestor_paths(paths: BTreeSet<SyncPath>) -> Vec<SyncPath> {
    let mut result = Vec::<SyncPath>::new();
    for path in paths {
        if !result
            .last()
            .is_some_and(|previous| path.starts_with(previous))
        {
            result.push(path);
        }
    }
    result
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum PatternSegment {
    Literal(String),
    AnyOne,
}

impl PatternSegment {
    fn matches(&self, key: &str) -> bool {
        match self {
            Self::AnyOne => true,
            Self::Literal(literal) => literal == key,
        }
    }
}

#[derive(PartialEq, Eq, Hash)]
enum ExclusionListKey<'a> {
    Path(SyncPath),
    Raw(&'a Value),
}

enum RestoreConflict<'a> {
    Blocked(SyncPath, &'a SyncPath, &'static str),
    Incompatible(&'a SyncPath),
    DeletedParent(&'a SyncPath),
}

struct RedactionContext<'a> {
    provenance: &'a BTreeMap<String, SyncedSettingsPathProvenance>,
    base_server_version: u64,
}

impl RedactionContext<'_> {
    fn is_tombstoned(&self, path: &SyncPath) -> bool {
        self.provenance
            .get(&path.to_string())
            .is_some_and(|entry| entry.deleted && entry.version > self.base_server_version)
    }

    fn has_tombstoned_descendant(&self, path: &SyncPath) -> bool {
        let prefix = format!("{path}/");
        self.provenance
            .range::<str, _>((Bound::Included(prefix.as_str()), Bound::Unbounded))
            .take_while(|(key, _)| key.starts_with(&prefix))
            .any(|(_, entry)| entry.deleted && entry.version > self.base_server_version)
    }

    fn has_deleted_absent_ancestor(&self, remote: &PathMap, path: &SyncPath) -> bool {
        strict_ancestors(path)
            .take_while(|ancestor| !holds_at_or_below(remote, ancestor))
            .any(|ancestor| self.is_tombstoned(&ancestor))
    }

    fn strip_value(
        &self,
        path: &SyncPath,
        base: &Value,
        remote: Option<&Value>,
        local: Option<&Value>,
        ambiguous: &mut bool,
    ) -> Option<Value> {
        if remote.is_none() && self.is_tombstoned(path) {
            return Some(base.clone());
        }
        if let Value::Object(base_object) = base
            && !base_object.is_empty()
        {
            let remote_object = match remote {
                Some(Value::Object(remote_object)) => Some(remote_object),
                None => None,
                Some(_) => return Some(base.clone()),
            };
            let adjusted = base_object
                .iter()
                .filter_map(|(key, child)| {
                    let child_remote = remote_object.and_then(|object| object.get(key));
                    let child_local = local.and_then(|local| {
                        local
                            .as_object()
                            .map_or(Some(local), |object| object.get(key))
                    });
                    let kept = self.strip_value(
                        &path.join(key),
                        child,
                        child_remote,
                        child_local,
                        ambiguous,
                    )?;
                    Some((key.clone(), kept))
                })
                .collect::<Map<_, _>>();
            return if adjusted.is_empty() {
                remote_object.map(|_| Value::Object(Map::new()))
            } else {
                Some(Value::Object(adjusted))
            };
        }
        if remote.is_some() || self.has_tombstoned_descendant(path) {
            Some(base.clone())
        } else {
            *ambiguous |= local.is_some();
            None
        }
    }
}

fn value_has_missing_leaf(base: &Value, remote: Option<&Value>) -> bool {
    match (base, remote) {
        (Value::Object(base_object), Some(Value::Object(remote_object)))
            if !base_object.is_empty() =>
        {
            base_object
                .iter()
                .any(|(key, child)| value_has_missing_leaf(child, remote_object.get(key)))
        }
        (_, None) => true,
        (_, Some(_)) => false,
    }
}

fn reconcile_redacted_base(
    base: &PathMap,
    remote: &PathMap,
    local_for_ambiguity: Option<&PathMap>,
    provenance: &BTreeMap<String, SyncedSettingsPathProvenance>,
    base_server_version: u64,
) -> (PathMap, bool) {
    let context = RedactionContext {
        provenance,
        base_server_version,
    };
    let mut ambiguous = false;
    let mut adjusted = PathMap::new();
    for (path, base_value) in base {
        let remote_value = remote.get(path);
        if remote_value.is_none() && context.has_deleted_absent_ancestor(remote, path) {
            adjusted.insert(path.clone(), base_value.clone());
            continue;
        }
        let local_value = local_for_ambiguity.and_then(|local| local.get(path));
        if let Some(kept) =
            context.strip_value(path, base_value, remote_value, local_value, &mut ambiguous)
        {
            adjusted.insert(path.clone(), kept);
        }
        if ambiguous {
            return (adjusted, true);
        }
    }
    (adjusted, false)
}

fn merge_three_way_inner(
    classifier: Option<&DocumentClassifier>,
    base: &PathMap,
    local: &PathMap,
    local_full: &PathMap,
    remote: &PathMap,
) -> ThreeWayMerge {
    let mut merged = PathMap::new();
    let mut conflicts = BTreeSet::new();
    let is_dynamic_conflict = |path: &SyncPath,
                               base_value: Option<&Value>,
                               changed_value: Option<&Value>,
                               unchanged_full: &PathMap,
                               changed_full: &PathMap,
                               unchanged_synced: &PathMap| {
        let Some(classifier) = classifier else {
            return false;
        };
        classifier
            .dynamic_map_entry_prefixes(path)
            .into_iter()
            .any(|prefix| {
                holds_at_or_below(base, &prefix)
                    && match (base_value, changed_value) {
                        (None, Some(_)) => !holds_at_or_below(unchanged_full, &prefix),
                        (Some(_), None) => {
                            !holds_at_or_below(changed_full, &prefix)
                                && descendants_of(unchanged_synced, &prefix)
                                    .any(|(candidate, value)| base.get(candidate) != Some(value))
                        }
                        _ => false,
                    }
            })
    };
    for path in base
        .keys()
        .chain(local.keys())
        .chain(remote.keys())
        .collect::<BTreeSet<_>>()
    {
        let (base_value, local_value, remote_value) =
            (base.get(path), local.get(path), remote.get(path));
        if is_exclusion_list(path) {
            if let Some(list) = merge_exclusion_lists(base_value, local_value, remote_value) {
                merged.insert(path.clone(), list);
            }
            continue;
        }
        let winner = if local_value == remote_value {
            local_value
        } else if local_value == base_value {
            if is_dynamic_conflict(path, base_value, remote_value, local_full, remote, local) {
                conflicts.insert(path.clone());
            }
            remote_value
        } else if remote_value == base_value {
            if is_dynamic_conflict(path, base_value, local_value, remote, local_full, remote) {
                conflicts.insert(path.clone());
                remote_value
            } else {
                local_value
            }
        } else {
            conflicts.insert(path.clone());
            remote_value
        };
        if let Some(value) = winner {
            merged.insert(path.clone(), value.clone());
        }
    }
    resolve_structural_overlaps(remote, &mut merged, &mut conflicts);
    ThreeWayMerge {
        merged,
        conflicts: conflicts.into_iter().collect(),
    }
}

fn flatten_value(
    classifier: &DocumentClassifier,
    schema: Option<&Value>,
    path: SyncPath,
    value: &Value,
    paths: &mut PathMap,
) {
    if let Value::Object(object) = value
        && let Some(view) = schema.and_then(|schema| classifier.container_view(schema))
    {
        if object.is_empty() {
            paths.insert(path, Value::Object(Map::new()));
            return;
        }
        for (key, child) in object {
            flatten_value(
                classifier,
                view.child_schema(key),
                path.join(key),
                child,
                paths,
            );
        }
    } else {
        let mut value = value.clone();
        normalize_numbers(&mut value);
        paths.insert(path, value);
    }
}

fn normalize_numbers(value: &mut Value) {
    match value {
        Value::Number(number) => {
            if number.is_f64()
                && let Some(float) = number.as_f64()
                && float.is_finite()
                && float.fract() == 0.0
                && let Some(integer) = if float.abs() <= (1u64 << 53) as f64 {
                    Number::from_i128(float as i128)
                } else {
                    float.to_string().parse().ok().and_then(Number::from_i128)
                }
            {
                *number = integer;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(normalize_numbers),
        Value::Object(object) => object.values_mut().for_each(normalize_numbers),
        _ => {}
    }
}

fn set_at_path(doc: &mut Value, path: &SyncPath, value: Value) {
    if let Some((leaf_key, parents)) = path.segments().split_last()
        && let Some(parent) = parents
            .iter()
            .try_fold(doc, |current, segment| {
                Some(
                    current
                        .as_object_mut()?
                        .entry(segment.clone())
                        .or_insert_with(|| Value::Object(Map::new())),
                )
            })
            .and_then(Value::as_object_mut)
    {
        parent.insert(leaf_key.clone(), value);
    }
}

fn remove_at_path(doc: &mut Value, path: &SyncPath) {
    if let Some((leaf_key, parents)) = path.segments().split_last()
        && let Some(parent) = parents
            .iter()
            .try_fold(doc, |current, segment| {
                current.as_object_mut()?.get_mut(segment)
            })
            .and_then(Value::as_object_mut)
    {
        parent.remove(leaf_key);
    }
}

fn resolve_structural_overlaps(
    remote: &PathMap,
    merged: &mut PathMap,
    conflicts: &mut BTreeSet<SyncPath>,
) {
    let paths = merged.keys().cloned().collect::<Vec<_>>();
    let mut compatible_markers = BTreeSet::new();
    let mut losers = BTreeSet::new();
    for (index, ancestor) in paths.iter().enumerate() {
        let ancestor_is_empty = is_empty_object(merged.get(ancestor));
        for descendant in paths[index + 1..]
            .iter()
            .take_while(|path| path.starts_with(ancestor))
        {
            if ancestor_is_empty {
                compatible_markers.insert(ancestor.clone());
            } else if remote.contains_key(descendant) {
                losers.insert(ancestor.clone());
            } else {
                losers.insert(descendant.clone());
            }
        }
    }
    for marker in compatible_markers {
        merged.remove(&marker);
    }
    for loser in losers {
        merged.remove(&loser);
        merged.extend(
            descendants_of(remote, &loser).map(|(path, value)| (path.clone(), value.clone())),
        );
        conflicts.retain(|conflict| !conflict.starts_with(&loser));
        conflicts.insert(loser);
    }
}

fn merge_exclusion_lists(
    base: Option<&Value>,
    local: Option<&Value>,
    remote: Option<&Value>,
) -> Option<Value> {
    fn key_of(item: &Value) -> ExclusionListKey<'_> {
        match item.as_str() {
            Some("/") => ExclusionListKey::Path(SyncPath::root()),
            Some(pointer) => {
                SyncPath::parse(pointer).map_or(ExclusionListKey::Raw(item), ExclusionListKey::Path)
            }
            None => ExclusionListKey::Raw(item),
        }
    }
    let [base_items, local_items, remote_items] =
        [base, local, remote].map(|value| value.and_then(Value::as_array));
    let [base_set, local_set, remote_set] = [base_items, local_items, remote_items].map(|items| {
        items
            .into_iter()
            .flatten()
            .map(key_of)
            .collect::<HashSet<_>>()
    });
    let mut merged = Vec::new();
    let mut merged_set = HashSet::new();
    for item in remote_items.into_iter().chain(local_items).flatten() {
        let key = key_of(item);
        let kept =
            !base_set.contains(&key) || (local_set.contains(&key) && remote_set.contains(&key));
        if kept && merged_set.insert(key) {
            merged.push(item.clone());
        }
    }
    if merged.is_empty() {
        let present = if local_items.is_some() == base_items.is_some() {
            remote_items.is_some()
        } else {
            local_items.is_some()
        };
        return present.then(|| Value::Array(Vec::new()));
    }
    let verbatim = local_items
        .filter(|items| {
            Some(*items) != base_items && items.len() == merged_set.len() && local_set == merged_set
        })
        .or(remote_items
            .filter(|items| items.len() == merged_set.len() && remote_set == merged_set))
        .cloned();
    Some(Value::Array(verbatim.unwrap_or(merged)))
}

fn object_edits(path: SyncPath, current: Option<&Value>, target: Value) -> Vec<SyncOp> {
    match (current, target) {
        (Some(Value::Object(current)), Value::Object(target)) => {
            let mut ops = current
                .keys()
                .filter(|key| !target.contains_key(*key))
                .map(|key| SyncOp::Delete {
                    path: path.join(key),
                })
                .collect::<Vec<_>>();
            for (key, target_value) in target {
                let current_value = current.get(&key);
                if current_value != Some(&target_value) {
                    ops.extend(object_edits(path.join(&key), current_value, target_value));
                }
            }
            ops
        }
        (_, value) => Vec::from([SyncOp::Set { path, value }]),
    }
}

fn is_empty_object(value: Option<&Value>) -> bool {
    value.and_then(Value::as_object).is_some_and(Map::is_empty)
}

fn descendants_of<'a>(
    paths: &'a PathMap,
    prefix: &'a SyncPath,
) -> impl Iterator<Item = (&'a SyncPath, &'a Value)> {
    paths
        .range(prefix.clone()..)
        .take_while(|(candidate, _)| candidate.starts_with(prefix))
}

fn holds_at_or_below(paths: &PathMap, path: &SyncPath) -> bool {
    descendants_of(paths, path).next().is_some()
}

fn has_strict_descendant(paths: &PathMap, path: &SyncPath) -> bool {
    descendants_of(paths, path).any(|(descendant, _)| descendant != path)
}

fn strict_ancestors(path: &SyncPath) -> impl Iterator<Item = SyncPath> + '_ {
    let segments = path.segments();
    (1..segments.len())
        .rev()
        .map(|len| SyncPath::from_segments(segments[..len].iter().cloned()))
}

fn paths_overlap(left: &SyncPath, right: &SyncPath) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

fn value_at_path<'a>(doc: &'a Value, path: &SyncPath) -> Option<&'a Value> {
    path.segments()
        .iter()
        .try_fold(doc, |current, segment| current.as_object()?.get(segment))
}

fn exclusion_list_path() -> SyncPath {
    SyncPath::from_segments(EXCLUSION_LIST_PATH)
}

fn is_exclusion_list(path: &SyncPath) -> bool {
    path.segments() == EXCLUSION_LIST_PATH
}

fn blocking_ancestor(restored: &PathMap, path: &SyncPath) -> Option<SyncPath> {
    strict_ancestors(path).find(|ancestor| {
        restored
            .get(ancestor)
            .is_some_and(|value| !is_empty_object(Some(value)))
    })
}

fn restore_excluded_entry(restored: &mut PathMap, path: &SyncPath, value: Value) {
    restored.retain(|restored_path, restored_value| {
        let overlaps = paths_overlap(restored_path, path);
        if overlaps && !is_empty_object(Some(restored_value)) {
            log::warn!(
                "settings sync: keeping local excluded {path}, it replaces synced {restored_path}"
            );
        }
        !overlaps
    });
    restored.insert(path.clone(), value);
}

fn preserve_local_subtree(
    exclusions: &ExclusionSet,
    local: &PathMap,
    merged: &mut PathMap,
    restored: &mut PathMap,
    protected: &mut BTreeMap<SyncPath, Option<Value>>,
    root: SyncPath,
) {
    if protected.keys().any(|existing| root.starts_with(existing)) {
        return;
    }
    let remote_value = value_under(merged, &root);
    protected.retain(|existing, _| !existing.starts_with(&root));
    protected.insert(root.clone(), remote_value);
    restored.retain(|path, _| !paths_overlap(path, &root));
    merged.retain(|path, _| !paths_overlap(path, &root));
    for (local_path, local_value) in descendants_of(local, &root) {
        restored.insert(local_path.clone(), local_value.clone());
        let mut stripped = local_value.clone();
        if !exclusions.redact_entry(local_path, &mut stripped) {
            merged.insert(local_path.clone(), stripped);
        }
    }
}

fn collect_excluded_paths(
    value: &Value,
    segments: &[PatternSegment],
    current_path: SyncPath,
    out: &mut BTreeSet<SyncPath>,
) {
    let Some((first, rest)) = segments.split_first() else {
        out.insert(current_path);
        return;
    };
    match value {
        Value::Array(_) => {
            out.insert(current_path);
        }
        Value::Object(object) => {
            for (key, child) in object.iter().filter(|(key, _)| first.matches(key)) {
                let child_path = current_path.join(key);
                if is_empty_object(Some(child)) {
                    out.insert(child_path);
                } else {
                    collect_excluded_paths(child, rest, child_path, out);
                }
            }
        }
        _ => {}
    }
}

fn redact_matching(value: &mut Value, segments: &[PatternSegment]) -> bool {
    let Some((first, rest)) = segments.split_first() else {
        return true;
    };
    match value {
        Value::Array(_) => true,
        Value::Object(object) => {
            let was_empty = object.is_empty();
            object.retain(|key, child| {
                !(first.matches(key)
                    && (is_empty_object(Some(child)) || redact_matching(child, rest)))
            });
            !was_empty && object.is_empty()
        }
        _ => false,
    }
}

#[cfg(test)]
fn remove_matching(value: &mut Value, segments: &[PatternSegment]) {
    let (Value::Object(object), Some((first, rest))) = (value, segments.split_first()) else {
        return;
    };
    object.retain(|key, child| !(first.matches(key) && (rest.is_empty() || child.is_array())));
    for (key, child) in object {
        if first.matches(key) {
            remove_matching(child, rest);
        }
    }
}

fn collect_differences(
    value: Option<&Value>,
    reference: Option<&Value>,
    path: SyncPath,
    differences: &mut Vec<SyncPath>,
) {
    match (value, reference) {
        (value, reference) if value == reference => {}
        (Some(Value::Object(object)), _) if !object.is_empty() => {
            let reference_object = reference.and_then(Value::as_object);
            for (key, child) in object {
                collect_differences(
                    Some(child),
                    reference_object.and_then(|reference| reference.get(key)),
                    path.join(key),
                    differences,
                );
            }
            for (key, child) in reference_object.into_iter().flatten() {
                if !object.contains_key(key) {
                    collect_differences(None, Some(child), path.join(key), differences);
                }
            }
            if reference.is_some() && reference_object.is_none() {
                differences.push(path);
            }
        }
        (None, Some(Value::Object(reference))) => {
            for (key, child) in reference {
                collect_differences(None, Some(child), path.join(key), differences);
            }
        }
        _ => differences.push(path),
    }
}

fn merge_keeping(target: &mut Value, source: Value) -> bool {
    match (target, source) {
        (Value::Object(target), Value::Object(source)) => {
            let mut fits = true;
            for (key, value) in source {
                match target.get_mut(&key) {
                    Some(existing) => fits &= merge_keeping(existing, value),
                    None => {
                        target.insert(key, value);
                    }
                }
            }
            fits
        }
        (target, source) => *target == source,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn dynamic_map_rename_and_fixed_container_merge_rules() {
        let classifier = DocumentClassifier::for_user_settings();
        let flatten = |doc: Value| flatten_doc(&classifier, &doc);
        let base = flatten(
            json!({ "profiles": { "Presenting": { "settings": { "buffer_font_size": 22 } } } }),
        );
        let renamed =
            flatten(json!({ "profiles": { "Demo": { "settings": { "buffer_font_size": 22 } } } }));
        let edited = flatten(
            json!({ "profiles": { "Presenting": { "settings": { "buffer_font_size": 22, "vim_mode": true } } } }),
        );

        let local_renamed =
            merge_three_way_with_classifier(&classifier, &base, &renamed, &renamed, &edited);
        assert_eq!(
            local_renamed
                .conflicts
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            Vec::from([
                String::from("/profiles/Presenting/settings/buffer_font_size"),
                String::from("/profiles/Presenting/settings/vim_mode"),
            ])
        );

        let remote_renamed =
            merge_three_way_with_classifier(&classifier, &base, &edited, &edited, &renamed);
        assert_eq!(unflatten(&remote_renamed.merged), unflatten(&renamed));
        assert_eq!(remote_renamed.conflicts, local_renamed.conflicts);

        let terminal_base = flatten(json!({ "terminal": { "font_size": 12 } }));
        let terminal_deleted = flatten(json!({}));
        let terminal_sibling =
            flatten(json!({ "terminal": { "font_size": 12, "blinking": "off" } }));
        let merged = merge_three_way_with_classifier(
            &classifier,
            &terminal_base,
            &terminal_deleted,
            &terminal_deleted,
            &terminal_sibling,
        );
        assert_eq!(
            unflatten(&merged.merged),
            json!({ "terminal": { "blinking": "off" } })
        );
        assert_eq!(merged.conflicts, Vec::new());
    }

    #[test]
    fn schema_language_models_secret_fields_are_covered_by_built_in_exclusions() {
        let mut generator = schemars::generate::SchemaSettings::draft2019_09().into_generator();
        let root_schema = generator
            .root_schema_for::<settings_content::SettingsContent>()
            .to_value();
        let language_models_schema = resolve_schema_node(&root_schema, &root_schema)
            .and_then(|node| node.get("properties")?.as_object()?.get("language_models"))
            .expect("SettingsContent schema must include language_models");

        let mut secret_paths = BTreeSet::new();
        collect_language_model_secret_paths(
            &root_schema,
            language_models_schema,
            &SyncPath::from_segments(["language_models"]),
            &mut secret_paths,
        );
        let root_exclusions = ExclusionSet::built_in_root();
        let full_exclusions = ExclusionSet::built_in();
        assert!(full_exclusions.pointers().len() <= MAX_EXCLUSIONS);
        for path in &secret_paths {
            assert!(
                root_exclusions.is_excluded(path) && full_exclusions.is_excluded(path),
                "{path} is not covered by built-in exclusions"
            );
        }
    }

    fn resolve_schema_node<'a>(root: &'a Value, mut schema: &'a Value) -> Option<&'a Value> {
        for _ in 0..16 {
            let object = schema.as_object()?;
            if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
                schema = root.pointer(reference.strip_prefix('#')?)?;
            } else if let Some(variants) = object
                .get("anyOf")
                .or_else(|| object.get("oneOf"))
                .and_then(Value::as_array)
            {
                let mut non_null = variants
                    .iter()
                    .filter(|variant| variant.get("type").and_then(Value::as_str) != Some("null"));
                let first = non_null.next()?;
                if non_null.next().is_some() {
                    return Some(schema);
                }
                schema = first;
            } else if let Some([only]) = object
                .get("allOf")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
            {
                schema = only;
            } else {
                return Some(schema);
            }
        }
        None
    }

    fn collect_language_model_secret_paths(
        root: &Value,
        schema: &Value,
        prefix: &SyncPath,
        out: &mut BTreeSet<SyncPath>,
    ) {
        let Some(object) = resolve_schema_node(root, schema).and_then(Value::as_object) else {
            return;
        };
        for (property, child_schema) in object
            .get("properties")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            let child_path = prefix.join(property);
            if property == "custom_headers" || property == "api_key" {
                out.insert(child_path);
            } else {
                collect_language_model_secret_paths(root, child_schema, &child_path, out);
            }
        }
        if let Some(additional) = object
            .get("additionalProperties")
            .filter(|value| value.is_object())
        {
            collect_language_model_secret_paths(
                root,
                additional,
                &prefix.join("example_provider"),
                out,
            );
        }
    }
}
