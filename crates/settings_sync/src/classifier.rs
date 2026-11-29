use serde_json::{Map, Value};
use settings_content::UserSettingsContent;

use crate::sync_path::SyncPath;

pub struct DocumentClassifier {
    schema: Value,
}

pub struct ContainerView<'a> {
    properties: Option<&'a Map<String, Value>>,
    has_pattern_properties: bool,
    additional: Option<&'a Value>,
}

impl<'a> ContainerView<'a> {
    pub fn child_schema(&self, key: &str) -> Option<&'a Value> {
        self.properties
            .and_then(|properties| properties.get(key))
            .or(self.additional)
    }

    pub fn is_dynamic_map_key(&self, key: &str) -> bool {
        self.additional.is_some()
            && !self
                .properties
                .is_some_and(|properties| properties.contains_key(key))
    }

    fn is_empty(&self) -> bool {
        self.properties.is_none_or(Map::is_empty)
            && !self.has_pattern_properties
            && self.additional.is_none()
    }
}

impl DocumentClassifier {
    pub fn for_user_settings() -> Self {
        let mut generator = schemars::generate::SchemaSettings::draft2019_09().into_generator();
        let schema = generator
            .root_schema_for::<UserSettingsContent>()
            .to_value();
        Self { schema }
    }

    pub fn root_schema(&self) -> &Value {
        &self.schema
    }

    pub fn container_view<'a>(&'a self, schema: &'a Value) -> Option<ContainerView<'a>> {
        let schema = self.resolve(schema)?;
        let object = schema.as_object()?;
        if object
            .get("required")
            .and_then(Value::as_array)
            .is_some_and(|required| !required.is_empty())
        {
            return None;
        }

        let view = ContainerView {
            properties: object.get("properties").and_then(Value::as_object),
            has_pattern_properties: object
                .get("patternProperties")
                .and_then(Value::as_object)
                .is_some_and(|pattern_properties| !pattern_properties.is_empty()),
            additional: object
                .get("additionalProperties")
                .filter(|additional| additional.is_object()),
        };

        if view.is_empty()
            && let Some(branch) = single_non_null_branch(object)
        {
            return self.container_view(branch);
        }

        if view.is_empty() { None } else { Some(view) }
    }

    pub fn setting_split_by(&self, path: &SyncPath) -> Option<SyncPath> {
        let mut schema = self.root_schema();
        for (depth, segment) in path.segments().iter().enumerate() {
            let Some(view) = self.container_view(schema) else {
                return (!self.accepts_any_value(schema))
                    .then(|| SyncPath::from_segments(path.segments().iter().take(depth)));
            };
            schema = view.child_schema(segment)?;
        }
        None
    }

    pub fn dynamic_map_entry_prefixes(&self, path: &SyncPath) -> Vec<SyncPath> {
        let mut prefixes = Vec::new();
        let mut schema = self.root_schema();
        let segments = path.segments();
        for (depth, segment) in segments.iter().enumerate() {
            let Some(view) = self.container_view(schema) else {
                break;
            };
            let Some(child_schema) = view.child_schema(segment) else {
                break;
            };
            if view.is_dynamic_map_key(segment) && self.container_view(child_schema).is_some() {
                prefixes.push(SyncPath::from_segments(
                    segments.iter().take(depth + 1).cloned(),
                ));
            }
            schema = child_schema;
        }
        prefixes
    }

    fn accepts_any_value(&self, schema: &Value) -> bool {
        self.resolve(schema)
            .and_then(Value::as_object)
            .is_some_and(|object| object.keys().all(|keyword| keyword == "description"))
    }

    fn resolve<'a>(&'a self, schema: &'a Value) -> Option<&'a Value> {
        let Some(reference) = schema.get("$ref").and_then(Value::as_str) else {
            return Some(schema);
        };
        let definition_name = reference.strip_prefix("#/$defs/")?;
        let definition = self.schema.get("$defs")?.get(definition_name)?;
        self.resolve(definition)
    }
}

fn single_non_null_branch(object: &Map<String, Value>) -> Option<&Value> {
    let branches = object.get("anyOf")?.as_array()?;
    let mut non_null_branches = branches.iter().filter(|branch| !is_null_schema(branch));
    let first = non_null_branches.next()?;
    if non_null_branches.next().is_some() {
        return None;
    }
    Some(first)
}

fn is_null_schema(schema: &Value) -> bool {
    schema.get("type").and_then(Value::as_str) == Some("null")
}
