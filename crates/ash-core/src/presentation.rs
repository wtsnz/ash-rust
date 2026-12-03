//! Reader-specific records. Only core can construct a view from engine data.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use crate::{
    AttrType, Context, FieldMap, Filter, RelationshipDef, Resource, ResourceDef, Result, Value,
};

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
pub struct RelationshipSource {
    fields: Vec<(String, Value)>,
    forbidden: bool,
}

impl From<FieldMap> for RelationshipSource {
    fn from(fields: FieldMap) -> Self {
        let mut fields: Vec<_> = fields.into_iter().collect();
        fields.sort_by(|a, b| a.0.cmp(&b.0));
        Self {
            fields,
            forbidden: false,
        }
    }
}

impl RelationshipSource {
    /// A source whose relationship field was hidden by a parent-level field policy.
    /// Loaders treat it as empty without leaking destination errors or running queries.
    pub fn forbidden() -> Self {
        Self {
            fields: Vec::new(),
            forbidden: true,
        }
    }

    /// Whether this source's relationship field was hidden by a parent-level field policy.
    pub fn is_forbidden(&self) -> bool {
        self.forbidden
    }

    pub(crate) fn fields(&self) -> FieldMap {
        if self.forbidden {
            FieldMap::new()
        } else {
            self.fields.iter().cloned().collect()
        }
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
    reader_env: Option<Arc<ReaderEnv>>,
}

#[derive(Clone)]
struct ReaderEnv {
    actor: Option<crate::Actor>,
    tenant: Option<String>,
    context: FieldMap,
}

impl ReaderEnv {
    fn from_env(env: &crate::TemplateEnv<'_>) -> Self {
        Self {
            actor: env.actor.cloned(),
            tenant: env.tenant.map(str::to_owned),
            context: env.context.clone(),
        }
    }

    fn as_template_env(&self) -> crate::TemplateEnv<'_> {
        crate::TemplateEnv::from_parts(self.actor.as_ref(), self.tenant.as_deref(), &self.context)
    }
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
        let env = match self.reader_env.as_deref() {
            Some(reader) => reader.as_template_env(),
            None => crate::TemplateEnv::empty(),
        };
        crate::get_metadata(&self.metadata, definition.name)
            .map(|value| project_value_with_env(definition.ty, &env, value.clone()))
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
    ///
    /// If a field policy on this resource hides the relationship field itself, returns
    /// [`RelationshipSource::forbidden`] so every loader (views, paged RPC, GraphQL)
    /// enforces relationship field policies identically.
    pub fn relationship_source(&self, rel: &RelationshipDef) -> RelationshipSource {
        if self.is_forbidden(rel.name) {
            return RelationshipSource::forbidden();
        }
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

    pub(crate) fn remove_unrequested(&mut self, names: &[&str]) {
        for name in names {
            self.fields.remove(*name);
            self.forbidden.remove(*name);
            self.nested.remove(*name);
        }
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

struct CompiledCalcPolicy {
    condition: Option<Filter>,
    composite_deps: Vec<(String, AttrType)>,
}

/// Pre-compiled field-policy presenter for a batch of records on one resource.
/// Compiles `resource.field_policies` and anchors `now()` once per batch rather than once
/// per returned row.
pub struct Presenter<'a> {
    resource: &'a ResourceDef,
    env: crate::TemplateEnv<'a>,
    reader_env: OnceLock<Arc<ReaderEnv>>,
    system: bool,
    sensitive_fields: Vec<&'static str>,
    field_policies: Vec<(&'static str, Filter)>,
    calc_policies: Vec<(&'static str, OnceLock<CompiledCalcPolicy>)>,
}

impl<'a> Presenter<'a> {
    fn new(resource: &'a ResourceDef, env: crate::TemplateEnv<'a>) -> Result<Self> {
        let env = env.anchor_now();
        let system = env.actor.is_some_and(crate::Actor::is_system);
        let (sensitive_fields, field_policies, calc_policies) = if system {
            (Vec::new(), Vec::new(), Vec::new())
        } else {
            let sensitive: Vec<_> = resource
                .attributes
                .iter()
                .filter(|attr| resource.sensitive_attribute(attr.name))
                .map(|attr| attr.name)
                .collect();
            let mut policies = Vec::with_capacity(resource.field_policies.len());
            for fp in resource.field_policies {
                let filter = crate::policy::effects_to_filter_with_env(resource, fp.checks, &env)?;
                policies.push((fp.field, filter));
            }
            let calcs = resource
                .calculations
                .iter()
                .map(|calc| (calc.name, OnceLock::new()))
                .collect();
            (sensitive, policies, calcs)
        };
        Ok(Self {
            resource,
            env,
            reader_env: OnceLock::new(),
            system,
            sensitive_fields,
            field_policies,
            calc_policies,
        })
    }

    pub fn present(&self, record: RawRecord, select: Option<&[String]>) -> Result<View> {
        self.present_with_shape(record, select, Shape::View)
    }

    pub(crate) fn present_fields(&self, record: RawRecord) -> Result<FieldMap> {
        self.present_with_shape(record, None, Shape::Fields)
            .map(View::into_fields)
    }

    pub(crate) fn present_fields_with_hidden(
        &self,
        record: RawRecord,
        forbidden: HashSet<String>,
    ) -> Result<FieldMap> {
        self.present_with_shape_and_hidden(record, None, Shape::Fields, forbidden)
            .map(View::into_fields)
    }

    pub(crate) fn has_field_policy(&self, field: &str) -> bool {
        self.field_policies.iter().any(|(name, _)| *name == field)
    }

    pub(crate) fn hidden_fields_for(&self, record: &FieldMap) -> Result<HashSet<String>> {
        self.hidden_fields(record)
    }

    fn hidden_fields(&self, record: &FieldMap) -> Result<HashSet<String>> {
        if self.system {
            return Ok(HashSet::new());
        }
        let mut hidden = HashSet::new();
        for &field in &self.sensitive_fields {
            hidden.insert(field.to_string());
        }
        for (field, filter) in &self.field_policies {
            if !filter.matches_on(self.resource, record) {
                hidden.insert((*field).to_string());
            }
        }
        for (calc_name, cell) in &self.calc_policies {
            if !record.contains_key(*calc_name) {
                continue;
            }
            let compiled = if let Some(cached) = cell.get() {
                cached
            } else {
                let built = compile_calc_policy(self.resource, &self.env, calc_name)?;
                let _ = cell.set(built);
                cell.get().expect("just initialized")
            };
            let visible = compiled
                .condition
                .as_ref()
                .is_none_or(|cond| cond.matches_on(self.resource, record))
                && !composite_deps_have_forbidden(&compiled.composite_deps, &self.env, record)?;
            if !visible {
                hidden.insert((*calc_name).to_string());
            }
        }
        Ok(hidden)
    }

    fn shared_reader_env(&self) -> Arc<ReaderEnv> {
        Arc::clone(
            self.reader_env
                .get_or_init(|| Arc::new(ReaderEnv::from_env(&self.env))),
        )
    }

    fn present_with_shape(
        &self,
        record: RawRecord,
        select: Option<&[String]>,
        shape: Shape,
    ) -> Result<View> {
        let forbidden = self.hidden_fields(record.fields())?;
        self.present_with_shape_and_hidden(record, select, shape, forbidden)
    }

    fn present_with_shape_and_hidden(
        &self,
        record: RawRecord,
        select: Option<&[String]>,
        shape: Shape,
        forbidden: HashSet<String>,
    ) -> Result<View> {
        let mut view = View {
            forbidden,
            fields: FieldMap::with_capacity(record.fields.len()),
            ..View::default()
        };
        if shape == Shape::View {
            view.relationship_keys = self
                .resource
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
            view.reader_env = Some(self.shared_reader_env());
            view.nested = HashMap::with_capacity(record.fields.len());
        }
        let fields = crate::derived::into_projected_fields(record.fields);
        for (name, value) in fields {
            if select.is_some_and(|fields| !fields.contains(&name)) {
                continue;
            }
            let ty = self
                .resource
                .attribute(&name)
                .map(|field| field.ty)
                .or_else(|| self.resource.calculation(&name).map(|field| field.ty))
                .or_else(|| self.resource.aggregate(&name).map(|field| field.ty));
            let projected = if view.is_forbidden(&name) {
                PresentedValue::Scalar(Value::Null)
            } else if let Some(ty) = ty {
                project(ty, &self.env, value, shape)?
            } else if let Some(rel) = self.resource.relationship(&name) {
                project_relationship((rel.destination)(), &self.env, value, shape)?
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
}

pub(crate) fn is_composite_attr_type(ty: AttrType) -> bool {
    matches!(
        ty,
        AttrType::Embedded(_)
            | AttrType::Array { .. }
            | AttrType::TypedMap { .. }
            | AttrType::Union { .. }
    )
}

fn compile_calc_policy(
    resource: &ResourceDef,
    env: &crate::TemplateEnv<'_>,
    calc_name: &str,
) -> Result<CompiledCalcPolicy> {
    let condition = crate::policy::field_read_condition_with_env(resource, calc_name, env)?;
    let mut composite_deps = Vec::new();
    if let Some(calc) = resource.calculation(calc_name)
        && calc.is_custom()
        && !calc.declassify
    {
        for dependency in calc.validate_dependencies(resource)? {
            let attribute = resource
                .attribute(&dependency)
                .expect("validated dependency");
            if is_composite_attr_type(attribute.ty) {
                composite_deps.push((dependency, attribute.ty));
            }
        }
    }
    Ok(CompiledCalcPolicy {
        condition,
        composite_deps,
    })
}

fn composite_deps_have_forbidden(
    deps: &[(String, AttrType)],
    env: &crate::TemplateEnv<'_>,
    record: &FieldMap,
) -> Result<bool> {
    for (dep, ty) in deps {
        let value = record.get(dep).cloned().unwrap_or(Value::Null);
        if project_value_with_env(*ty, env, value)?.has_forbidden() {
            return Ok(true);
        }
    }
    Ok(false)
}

impl<D> Context<D> {
    /// Pre-compiles field policies once for presenting a batch of records on `resource`.
    pub fn presenter<'a>(&'a self, resource: &'a ResourceDef) -> Result<Presenter<'a>> {
        Presenter::new(resource, self.template_env())
    }

    /// Finish an engine record for this context's reader. Selection happens after
    /// all policies have inspected the intact record.
    pub fn present(
        &self,
        resource: &ResourceDef,
        record: RawRecord,
        select: Option<&[String]>,
    ) -> Result<View> {
        self.presenter(resource)?.present(record, select)
    }

    /// Present an action's typed result, including resources nested in composites.
    pub fn present_value(&self, ty: AttrType, value: Value) -> Result<PresentedValue> {
        project_value_with_env(ty, &self.template_env(), value)
    }
}

fn present(
    resource: &ResourceDef,
    env: &crate::TemplateEnv<'_>,
    record: RawRecord,
    select: Option<&[String]>,
    shape: Shape,
) -> Result<View> {
    Presenter::new(resource, env.clone())?.present_with_shape(record, select, shape)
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
        Value::Array(values) => {
            let presenter = Presenter::new(resource, env.clone())?;
            Ok(PresentedValue::Array(
                values
                    .into_iter()
                    .map(|value| match value {
                        Value::Map(fields) => Ok(PresentedValue::Record(
                            presenter.present_with_shape(fields.into(), None, shape)?,
                        )),
                        other => project_relationship(resource, env, other, shape),
                    })
                    .collect::<Result<_>>()?,
            ))
        }
        value => Ok(PresentedValue::Scalar(value)),
    }
}

pub(crate) fn project_value_with_env(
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
