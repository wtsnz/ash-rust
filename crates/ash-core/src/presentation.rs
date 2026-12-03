//! Reader-specific records. Only core can construct a view from engine data.

use std::collections::{HashMap, HashSet};

use crate::{AttrType, Context, FieldMap, RelationshipDef, Resource, ResourceDef, Result, Value};

/// A hook or persistence record. It deliberately does not implement `Serialize`.
/// Trusted callbacks can inspect and change its fields before core presents it.
///
/// ```compile_fail
/// fn serialize(raw: ash_core::RawRecord) {
///     let _ = serde_json::to_value(raw);
/// }
/// ```
#[derive(Clone, Debug, Default)]
pub struct RawRecord<R = ()> {
    fields: FieldMap,
    resource: std::marker::PhantomData<fn() -> R>,
}

impl<R> From<FieldMap> for RawRecord<R> {
    fn from(fields: FieldMap) -> Self {
        Self {
            fields,
            resource: std::marker::PhantomData,
        }
    }
}

impl<R> RawRecord<R> {
    pub fn from_raw(record: RawRecord) -> Self {
        Self::from(record.fields)
    }

    pub fn into_raw(self) -> RawRecord {
        RawRecord::from(self.fields)
    }

    pub fn fields(&self) -> &FieldMap {
        &self.fields
    }

    pub fn fields_mut(&mut self) -> &mut FieldMap {
        &mut self.fields
    }

    pub fn get(&self, name: &str) -> Option<&Value> {
        self.fields.get(name)
    }

    pub fn insert(&mut self, name: String, value: Value) -> Option<Value> {
        self.fields.insert(name, value)
    }

    pub fn into_fields(self) -> FieldMap {
        self.fields
    }
}

/// Opaque relationship keys for core loaders. This handle cannot be serialized or
/// dereferenced to its values, including keys hidden in the source View.
///
/// ```compile_fail
/// fn serialize(view: &ash_core::View, rel: &ash_core::RelationshipDef) {
///     let _ = serde_json::to_value(view.relationship_source(rel));
/// }
/// ```
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct RelationshipSource(Vec<(String, Value)>);

impl From<FieldMap> for RelationshipSource {
    fn from(fields: FieldMap) -> Self {
        let mut fields: Vec<_> = fields.into_iter().collect();
        fields.sort_by(|a, b| a.0.cmp(&b.0));
        Self(fields)
    }
}

impl RelationshipSource {
    pub(crate) fn fields(&self) -> FieldMap {
        self.0.iter().cloned().collect()
    }
}

impl std::fmt::Debug for RelationshipSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelationshipSource").finish_non_exhaustive()
    }
}

/// Projected values and policy decisions for one reader. There is no dereference to
/// an engine record. Serialization includes projected fields only.
///
/// ```compile_fail
/// fn raw_fields(view: ash_core::View) {
///     let _: &ash_core::FieldMap = &*view;
/// }
/// ```
#[derive(Clone, Default)]
pub struct View {
    keyset: Option<Box<CursorToken>>,
    fields: FieldMap,
    forbidden: HashSet<String>,
    nested: HashMap<String, PresentedValue>,
    relationship_keys: FieldMap,
    metadata: FieldMap,
    reader: Option<std::sync::Arc<crate::Actor>>,
}

#[derive(Clone)]
struct CursorToken(String);

/// The structure of a projected composite value, including nested forbidden masks.
#[derive(Clone, Debug)]
pub enum PresentedValue {
    Scalar(Value),
    Record(View),
    Array(Vec<PresentedValue>),
    Map(HashMap<String, PresentedValue>),
}

impl PresentedValue {
    pub(crate) fn has_forbidden(&self) -> bool {
        match self {
            Self::Scalar(_) => false,
            Self::Record(view) => {
                !view.forbidden.is_empty() || view.nested.values().any(Self::has_forbidden)
            }
            Self::Array(items) => items.iter().any(Self::has_forbidden),
            Self::Map(fields) => fields.values().any(Self::has_forbidden),
        }
    }

    pub fn to_value(&self) -> Value {
        match self {
            Self::Scalar(value) => value.clone(),
            Self::Record(view) => Value::Map(view.fields.clone()),
            Self::Array(items) => Value::Array(items.iter().map(Self::to_value).collect()),
            Self::Map(fields) => Value::Map(
                fields
                    .iter()
                    .map(|(k, v)| (k.clone(), v.to_value()))
                    .collect(),
            ),
        }
    }

    /// [`Self::to_value`], moving the projected values out instead of cloning them.
    fn into_value(self) -> Value {
        match self {
            Self::Scalar(value) => value,
            Self::Record(view) => Value::Map(view.fields),
            Self::Array(items) => Value::Array(items.into_iter().map(Self::into_value).collect()),
            Self::Map(fields) => Value::Map(
                fields
                    .into_iter()
                    .map(|(k, v)| (k, v.into_value()))
                    .collect(),
            ),
        }
    }
}

/// What a presentation keeps. Both shapes project and mask fields the same way.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// A full [`View`]: nested values with their masks, relationship keys, metadata.
    View,
    /// Only the projected fields, for callers that keep nothing else, such as typed reads.
    Fields,
}

impl View {
    /// An opaque server-sealed cursor, when this View was read for a keyset page.
    pub fn keyset(&self) -> Option<&str> {
        self.keyset.as_deref().map(|cursor| cursor.0.as_str())
    }

    pub(crate) fn set_keyset(&mut self, token: Option<String>) {
        self.keyset = token.map(|token| Box::new(CursorToken(token)));
    }

    pub fn fields(&self) -> &FieldMap {
        &self.fields
    }

    /// Present explicitly declared hook metadata for this View's reader. Metadata
    /// has its own type, and may itself contain protected embedded resources.
    pub fn metadata(&self, definition: &crate::MetadataDef) -> Result<Option<PresentedValue>> {
        crate::get_metadata(&self.metadata, definition.name)
            .map(|value| project_value(definition.ty, self.reader.as_deref(), value.clone()))
            .transpose()
    }

    pub fn get(&self, name: &str) -> Option<&Value> {
        self.fields.get(name)
    }

    pub fn is_forbidden(&self, name: &str) -> bool {
        self.forbidden.contains(name)
    }

    pub fn nested(&self, name: &str) -> Option<&PresentedValue> {
        self.nested.get(name)
    }

    pub fn into_fields(self) -> FieldMap {
        self.fields
    }

    pub fn into_record<R: Resource>(self) -> Result<R> {
        R::from_fields(&self.fields)
    }

    /// The source columns needed by a relationship loader. These values are never
    /// included in serialization, even when the selected key field is forbidden.
    pub fn relationship_source(&self, rel: &RelationshipDef) -> RelationshipSource {
        rel.source_columns()
            .into_iter()
            .map(|column| {
                (
                    column.to_string(),
                    self.relationship_keys
                        .get(column)
                        .cloned()
                        .unwrap_or(Value::Null),
                )
            })
            .collect::<FieldMap>()
            .into()
    }

    /// Merge fields already presented for this reader, preserving their masks.
    pub fn merge_selected(&mut self, other: &Self, names: &[String]) {
        for name in names {
            if let Some(value) = other.get(name) {
                self.fields.insert(name.clone(), value.clone());
                if other.is_forbidden(name) {
                    self.forbidden.insert(name.clone());
                } else {
                    self.forbidden.remove(name);
                }
                if let Some(value) = other.nested(name) {
                    self.nested.insert(name.clone(), value.clone());
                } else {
                    self.nested.remove(name);
                }
            }
        }
    }

    /// Keep a preloaded result alongside its parent. Only presented children can
    /// enter this cache; response adapters choose their own cache keys.
    pub fn with_loaded(&mut self, key: String, rows: Vec<View>, to_one: bool) {
        let value = if to_one {
            rows.into_iter()
                .next()
                .map(PresentedValue::Record)
                .unwrap_or(PresentedValue::Scalar(Value::Null))
        } else {
            PresentedValue::Array(rows.into_iter().map(PresentedValue::Record).collect())
        };
        self.nested.insert(key, value);
    }
}

impl std::fmt::Debug for View {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("View")
            .field("fields", &self.fields)
            .field("forbidden", &self.forbidden)
            .finish_non_exhaustive()
    }
}

impl serde::Serialize for View {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        self.fields.serialize(serializer)
    }
}

impl<D> Context<D> {
    /// Finish an engine record for this context's reader. Selection happens after
    /// all policies have inspected the intact record.
    pub fn present(
        &self,
        resource: &ResourceDef,
        record: RawRecord,
        select: Option<&[String]>,
    ) -> Result<View> {
        let env = crate::TemplateEnv::empty()
            .with_actor(self.authorization_actor())
            .with_tenant(self.tenant())
            .with_context(self.metadata());
        present(resource, &env, record, select, Shape::View)
    }

    /// The fields of [`Self::present`]'s View, masked and projected the same way,
    /// without building the rest of the View.
    pub(crate) fn present_fields(
        &self,
        resource: &ResourceDef,
        record: RawRecord,
    ) -> Result<FieldMap> {
        let env = crate::TemplateEnv::empty()
            .with_actor(self.authorization_actor())
            .with_tenant(self.tenant())
            .with_context(self.metadata());
        present(resource, &env, record, None, Shape::Fields).map(View::into_fields)
    }

    /// Present an action's typed result, including resources nested in composites.
    pub fn present_value(&self, ty: AttrType, value: Value) -> Result<PresentedValue> {
        let env = crate::TemplateEnv::empty()
            .with_actor(self.authorization_actor())
            .with_tenant(self.tenant())
            .with_context(self.metadata());
        project_value_with_env(ty, &env, value)
    }
}

fn present(
    resource: &ResourceDef,
    env: &crate::TemplateEnv<'_>,
    record: RawRecord,
    select: Option<&[String]>,
    shape: Shape,
) -> Result<View> {
    let forbidden: HashSet<String> =
        crate::policy::hidden_fields_with_env(resource, env, record.fields())?
            .into_iter()
            .map(str::to_string)
            .collect();
    let mut view = View {
        forbidden,
        fields: FieldMap::with_capacity(record.fields.len()),
        ..View::default()
    };
    if shape == Shape::View {
        view.relationship_keys = resource
            .relationships
            .iter()
            .flat_map(RelationshipDef::source_columns)
            .filter_map(|key| {
                record
                    .fields
                    .get(key)
                    .map(|value| (key.to_string(), value.clone()))
            })
            .collect();
        view.metadata = record
            .fields
            .iter()
            .filter(|(key, _)| key.starts_with("__metadata__:"))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        view.reader = env.actor.cloned().map(std::sync::Arc::new);
        view.nested = HashMap::with_capacity(record.fields.len());
    }
    let fields = crate::derived::into_projected_fields(record.fields);
    for (name, value) in fields {
        if select.is_some_and(|fields| !fields.contains(&name)) {
            continue;
        }
        let ty = resource
            .attribute(&name)
            .map(|field| field.ty)
            .or_else(|| resource.calculation(&name).map(|field| field.ty))
            .or_else(|| resource.aggregate(&name).map(|field| field.ty));
        let projected = if view.is_forbidden(&name) {
            PresentedValue::Scalar(Value::Null)
        } else if let Some(ty) = ty {
            project(ty, env, value, shape)?
        } else if let Some(rel) = resource.relationship(&name) {
            project_relationship((rel.destination)(), env, value, shape)?
        } else {
            // Hook metadata is available to explicit metadata renderers only.
            continue;
        };
        match shape {
            Shape::View => {
                view.fields.insert(name.clone(), projected.to_value());
                view.nested.insert(name, projected);
            }
            Shape::Fields => {
                view.fields.insert(name, projected.into_value());
            }
        }
    }
    Ok(view)
}

fn project_relationship(
    resource: &ResourceDef,
    env: &crate::TemplateEnv<'_>,
    value: Value,
    shape: Shape,
) -> Result<PresentedValue> {
    match value {
        Value::Map(fields) => Ok(PresentedValue::Record(present(
            resource,
            env,
            fields.into(),
            None,
            shape,
        )?)),
        Value::Array(values) => Ok(PresentedValue::Array(
            values
                .into_iter()
                .map(|value| project_relationship(resource, env, value, shape))
                .collect::<Result<_>>()?,
        )),
        value => Ok(PresentedValue::Scalar(value)),
    }
}

pub(crate) fn project_value(
    ty: AttrType,
    actor: Option<&crate::Actor>,
    value: Value,
) -> Result<PresentedValue> {
    let env = crate::TemplateEnv::empty().with_actor(actor);
    project_value_with_env(ty, &env, value)
}

fn project_value_with_env(
    ty: AttrType,
    env: &crate::TemplateEnv<'_>,
    value: Value,
) -> Result<PresentedValue> {
    project(ty, env, value, Shape::View)
}

fn project(
    ty: AttrType,
    env: &crate::TemplateEnv<'_>,
    value: Value,
    shape: Shape,
) -> Result<PresentedValue> {
    match (ty, value) {
        (AttrType::Embedded(embedded), Value::Map(fields)) => Ok(PresentedValue::Record(present(
            embedded.resource(),
            env,
            fields.into(),
            None,
            shape,
        )?)),
        (AttrType::Array { of }, Value::Array(items)) => Ok(PresentedValue::Array(
            items
                .into_iter()
                .map(|item| project(*of, env, item, shape))
                .collect::<Result<_>>()?,
        )),
        (AttrType::TypedMap { fields, .. }, Value::Map(mut values)) => {
            let mut projected = HashMap::new();
            for field in fields {
                if let Some(value) = values.remove(field.name) {
                    projected.insert(
                        field.name.to_string(),
                        project(field.ty, env, value, shape)?,
                    );
                }
            }
            Ok(PresentedValue::Map(projected))
        }
        (AttrType::Union { members, .. }, value) if !value.is_null() => {
            let Some((member, held)) = value.union_member() else {
                return Err(crate::Error::Invalid("invalid union result".into()));
            };
            let ty = members
                .iter()
                .find(|candidate| candidate.name == member)
                .ok_or_else(|| crate::Error::Invalid("unknown union result member".into()))?
                .ty;
            let mut fields = HashMap::new();
            fields.insert(
                "type".into(),
                PresentedValue::Scalar(Value::String(member.to_string())),
            );
            fields.insert("value".into(), project(ty, env, held.clone(), shape)?);
            Ok(PresentedValue::Map(fields))
        }
        (_, value) => Ok(PresentedValue::Scalar(value)),
    }
}
