use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;

use futures_util::future::try_join_all;

use crate::action::ActionDef;
use crate::context::Context;
use crate::data_layer::{CompiledQuery, DataLayer, PerKey, Sort};
use crate::error::{Error, Result};
use crate::filter::Filter;
use crate::pipeline::read_action;
use crate::resource::{LoadedRow, RelKind, RelationshipDef, ResourceDef};
use crate::value::{FieldMap, Value, required_pk};

const MAX_LOAD_DEPTH: usize = 64;

/// The rows related to each of `sources` (records of `resource`) through
/// `relationship`, in the same order.
///
/// Destination rows, and join rows for `many_to_many`, are read as that resource's
/// default read sees them in `ctx`: its preparations, the actor's read policies, and
/// the tenant, with fields the actor may not read redacted. The read's sort orders each
/// source's rows, and its limit and offset page them per source. Rows link on every key
/// column, so composite and non-`id` keys work. Typed relationship loads and GraphQL
/// both load through it.
pub async fn load_related<D: DataLayer>(
    ctx: &Context<D>,
    resource: &'static ResourceDef,
    relationship: &str,
    sources: &[crate::RelationshipSource],
) -> Result<Vec<Vec<crate::View>>> {
    load_related_query(
        ctx,
        resource,
        relationship,
        sources,
        &RelatedQuery::default(),
    )
    .await
}

/// How a relationship's rows are read, as a query given to `Ash.Query.load` shapes
/// them: an optional read action (and its arguments), filter, sort, per-source limit
/// and offset, selected attributes, aggregates, calculations, and nested relationship
/// loads. What it leaves out, the destination's primary/default read decides.
#[derive(Clone, Debug, Default)]
pub struct RelatedQuery {
    /// Optional read action on the destination resource (`None` uses the destination's
    /// primary/default read, matching `Ash.Actions.Read.Relationships.related_query/4`).
    pub action: Option<String>,
    /// Arguments for the destination read action.
    pub arguments: FieldMap,
    /// Original effective sort for sealing a page before its rows are projected.
    /// A backward read may use the reversed sort in `sort`.
    pub cursor_sort: Option<Vec<Sort>>,
    pub filter: Option<Filter>,
    pub sort: Vec<Sort>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    /// The destination's attributes to read, as Ash's `select` (`None`: every one). The
    /// keys the load links rows to their sources by are read whatever it says.
    pub select: Option<Vec<String>>,
    /// The destination's aggregates and calculations to load with its rows.
    pub aggregates: Vec<String>,
    pub calculations: Vec<String>,
    /// The arguments each calculation that takes them is loaded with.
    pub calculation_args: HashMap<String, FieldMap>,
    /// Nested relationships to load on the destination rows, executed breadth-first.
    pub loads: Vec<(String, RelatedQuery)>,
}

impl RelatedQuery {
    /// This query, reading `keys` too if it selects attributes.
    fn reading(&self, keys: &[&str]) -> RelatedQuery {
        let mut query = self.clone();
        if let Some(select) = &mut query.select {
            for key in keys {
                if !select.iter().any(|name| name == key) {
                    select.push(key.to_string());
                }
            }
        }
        query
    }

    /// Merges `other` into this query, matching `Ash.Query.load/3`'s merge of repeated
    /// relationship loads: filters AND together, selections/aggregates/calculations union,
    /// and nested loads merge recursively.
    pub fn merge(&mut self, other: RelatedQuery) {
        if other.action.is_some() {
            self.action = other.action;
        }
        self.arguments.extend(other.arguments);
        if other.cursor_sort.is_some() {
            self.cursor_sort = other.cursor_sort;
        }
        self.filter = match (self.filter.take(), other.filter) {
            (Some(left), Some(right)) => Some(Filter::and([left, right])),
            (left, right) => left.or(right),
        };
        for sort in other.sort {
            if !self
                .sort
                .iter()
                .any(|existing| existing.field == sort.field)
            {
                self.sort.push(sort);
            }
        }
        if other.limit.is_some() {
            self.limit = other.limit;
        }
        if other.offset.is_some() {
            self.offset = other.offset;
        }
        self.select = match (self.select.take(), other.select) {
            (Some(mut left), Some(right)) => {
                for field in right {
                    if !left.iter().any(|existing| existing == &field) {
                        left.push(field);
                    }
                }
                Some(left)
            }
            _ => None,
        };
        for agg in other.aggregates {
            if !self.aggregates.iter().any(|existing| existing == &agg) {
                self.aggregates.push(agg);
            }
        }
        for calc in other.calculations {
            if !self.calculations.iter().any(|existing| existing == &calc) {
                self.calculations.push(calc);
            }
        }
        self.calculation_args.extend(other.calculation_args);
        for (name, nested) in other.loads {
            push_load(&mut self.loads, name, nested);
        }
    }
}

pub(crate) fn push_load(
    loads: &mut Vec<(String, RelatedQuery)>,
    name: String,
    query: RelatedQuery,
) {
    if let Some((_, existing)) = loads.iter_mut().find(|(existing, _)| existing == &name) {
        existing.merge(query);
    } else {
        loads.push((name, query));
    }
}

/// A relationship load specification for [`load_views`], pairing a relationship name,
/// the storage key on each parent [`crate::View`] (which may differ from `relationship`
/// when a transport aliases the same relationship with different arguments), its
/// [`RelatedQuery`], and any keyed nested loads to attach onto the loaded child views.
#[derive(Clone, Debug)]
pub struct ViewLoad {
    pub relationship: String,
    pub key: String,
    pub query: RelatedQuery,
    pub nested: Vec<ViewLoad>,
}

impl ViewLoad {
    /// A load stored on each parent [`crate::View`] under its relationship name, with
    /// nested loads taken from `query.loads`.
    pub fn new(relationship: impl Into<String>, query: RelatedQuery) -> Self {
        let relationship = relationship.into();
        let nested = view_loads_from_related(&query.loads);
        Self {
            key: relationship.clone(),
            relationship,
            query,
            nested,
        }
    }

    /// A load stored on each parent [`crate::View`] under an explicit cache `key`, with
    /// explicit keyed `nested` child loads.
    pub fn keyed(
        relationship: impl Into<String>,
        key: impl Into<String>,
        query: RelatedQuery,
        nested: Vec<ViewLoad>,
    ) -> Self {
        Self {
            relationship: relationship.into(),
            key: key.into(),
            query,
            nested,
        }
    }
}

fn view_loads_from_related(loads: &[(String, RelatedQuery)]) -> Vec<ViewLoad> {
    loads
        .iter()
        .map(|(name, query)| ViewLoad {
            relationship: name.clone(),
            key: name.clone(),
            query: query.clone(),
            nested: view_loads_from_related(&query.loads),
        })
        .collect()
}

/// Validates a `RelatedQuery` tree against `dest`, including action, calculations,
/// aggregates, and all nested relationships, up to [`MAX_LOAD_DEPTH`].
pub(crate) fn validate_related_query(
    dest: &ResourceDef,
    query: &RelatedQuery,
    depth: usize,
) -> Result<()> {
    if depth >= MAX_LOAD_DEPTH {
        return Err(Error::Invalid(format!(
            "nested relationship load exceeds {MAX_LOAD_DEPTH} levels"
        )));
    }
    read_action(dest, query.action.as_deref())?;
    for name in &query.calculations {
        if dest.calculation(name).is_none() {
            return Err(Error::Invalid(format!(
                "unknown calculation `{name}` on {}",
                dest.name
            )));
        }
    }
    for name in &query.aggregates {
        if dest.aggregate(name).is_none() {
            return Err(Error::Invalid(format!(
                "unknown aggregate `{name}` on {}",
                dest.name
            )));
        }
    }
    for (rel_name, nested) in &query.loads {
        validate_related_query_rel(dest, rel_name, nested, depth + 1)?;
    }
    Ok(())
}

pub(crate) fn validate_related_query_rel<'a>(
    resource: &'a ResourceDef,
    relationship: &str,
    query: &RelatedQuery,
    depth: usize,
) -> Result<&'a RelationshipDef> {
    let rel = resource.relationship(relationship).ok_or_else(|| {
        Error::Invalid(format!(
            "unknown relationship `{relationship}` on {}",
            resource.name
        ))
    })?;
    let dest = (rel.destination)();
    validate_related_query(dest, query, depth)?;
    Ok(rel)
}

fn validate_view_loads(resource: &ResourceDef, loads: &[ViewLoad], depth: usize) -> Result<()> {
    if depth >= MAX_LOAD_DEPTH {
        return Err(Error::Invalid(format!(
            "nested relationship load exceeds {MAX_LOAD_DEPTH} levels"
        )));
    }
    for load in loads {
        let rel = resource.relationship(&load.relationship).ok_or_else(|| {
            Error::Invalid(format!(
                "unknown relationship `{}` on {}",
                load.relationship, resource.name
            ))
        })?;
        let dest = (rel.destination)();
        validate_related_query(dest, &load.query, depth)?;
        validate_view_loads(dest, &load.nested, depth + 1)?;
    }
    Ok(())
}

/// [`load_related`], shaped by `query`: one read of the destination for every source,
/// and one batched read per nested relationship level in `query.loads`.
/// A limit or offset pages each source's rows: in the read itself, once per source, where
/// the data layer can join laterally, as AshPostgres loads a relationship; else in memory,
/// as Ash does for a data layer that can't.
pub async fn load_related_query<D: DataLayer>(
    ctx: &Context<D>,
    resource: &'static ResourceDef,
    relationship: &str,
    sources: &[crate::RelationshipSource],
    query: &RelatedQuery,
) -> Result<Vec<Vec<crate::View>>> {
    let nested = view_loads_from_related(&query.loads);
    let source_maps: Vec<FieldMap> = sources
        .iter()
        .map(crate::RelationshipSource::fields)
        .collect();
    load_related_views_level(ctx, resource, relationship, &source_maps, query, &nested).await
}

/// Loads every relationship in `loads` onto `records` breadth-first (one batched query per
/// relationship level, running sibling relationships concurrently) and attaches each result
/// on its parent [`crate::View`] under [`ViewLoad::key`].
///
/// Transport adapters (GraphQL preloading, TypeScript RPC field loading) delegate their
/// nested relationship trees here so batching, authorization, preparations, tenancy, and
/// field-policy redaction run in one place.
pub fn load_views<'a, D: DataLayer>(
    ctx: &'a Context<D>,
    resource: &'static ResourceDef,
    records: &'a mut [crate::View],
    loads: &'a [ViewLoad],
) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
    Box::pin(async move {
        validate_view_loads(resource, loads, 0)?;
        if records.is_empty() || loads.is_empty() {
            return Ok(());
        }
        let records_ref: &[crate::View] = records;
        let loaded = try_join_all(loads.iter().map(|load| async move {
            let rel = resource.relationship(&load.relationship).ok_or_else(|| {
                Error::Invalid(format!(
                    "unknown relationship `{}` on {}",
                    load.relationship, resource.name
                ))
            })?;
            let sources: Vec<FieldMap> = records_ref
                .iter()
                .map(|record| {
                    if record.is_forbidden(&load.relationship) {
                        FieldMap::new()
                    } else {
                        record.relationship_source(rel).fields()
                    }
                })
                .collect();
            let effective_nested: Vec<ViewLoad>;
            let nested_slice: &[ViewLoad] = if !load.nested.is_empty() {
                &load.nested
            } else if !load.query.loads.is_empty() {
                effective_nested = view_loads_from_related(&load.query.loads);
                &effective_nested
            } else {
                &[]
            };
            let values = load_related_views_level(
                ctx,
                resource,
                &load.relationship,
                &sources,
                &load.query,
                nested_slice,
            )
            .await?;
            let to_one = matches!(rel.kind, RelKind::BelongsTo | RelKind::HasOne);
            Ok::<_, Error>((load.key.clone(), values, to_one))
        }))
        .await?;

        for (key, values, to_one) in loaded {
            for (record, value) in records.iter_mut().zip(values) {
                record.with_loaded(key.clone(), value, to_one);
            }
        }
        Ok(())
    })
}

fn load_related_views_level<'a, D: DataLayer>(
    ctx: &'a Context<D>,
    resource: &'static ResourceDef,
    relationship: &'a str,
    sources: &'a [FieldMap],
    query: &'a RelatedQuery,
    nested: &'a [ViewLoad],
) -> Pin<Box<dyn Future<Output = Result<Vec<Vec<crate::View>>>> + Send + 'a>> {
    Box::pin(async move {
        let rel = validate_related_query_rel(resource, relationship, query, 0)?;
        let dest = (rel.destination)();
        validate_view_loads(dest, nested, 1)?;
        if sources.is_empty() {
            return Ok(Vec::new());
        }
        let child_source_cols =
            child_source_columns(dest, nested.iter().map(|load| load.relationship.as_str()));
        let fetched =
            fetch_related_level(ctx, resource, rel, sources, query, &child_source_cols).await?;
        if fetched.groups.is_empty() {
            return Ok(vec![Vec::new(); sources.len()]);
        }

        let mut group_entries: Vec<(Vec<Value>, usize)> = Vec::with_capacity(fetched.groups.len());
        let mut flat_raw: Vec<FieldMap> = Vec::new();
        for (key, rows) in fetched.groups {
            group_entries.push((key, rows.len()));
            flat_raw.extend(rows);
        }

        super::read::after_read(fetched.action, &fetched.arguments, &mut flat_raw)?;

        let selected = query.select.as_ref().map(|select| {
            select
                .iter()
                .chain(&query.calculations)
                .chain(&query.aggregates)
                .cloned()
                .collect::<Vec<_>>()
        });
        let presenter = ctx.presenter(dest)?;
        let mut flat_views: Vec<crate::View> = Vec::with_capacity(flat_raw.len());
        for row in flat_raw {
            let keyset = query
                .cursor_sort
                .as_ref()
                .map(|sort| ctx.seal_keyset(dest, fetched.action.name, sort, &row))
                .transpose()?;
            let mut view = presenter.present(row.into(), selected.as_deref())?;
            if selected.is_none() && !fetched.operands.is_empty() {
                view.remove_unrequested(&fetched.operands);
            }
            view.set_keyset(keyset);
            flat_views.push(view);
        }

        if !nested.is_empty() && !flat_views.is_empty() {
            load_views(ctx, dest, &mut flat_views, nested).await?;
        }

        let mut view_groups: BTreeMap<Vec<Value>, Vec<crate::View>> = BTreeMap::new();
        let mut iter = flat_views.into_iter();
        for (key, count) in group_entries {
            view_groups.insert(key, iter.by_ref().take(count).collect());
        }
        Ok(distribute(fetched.keys, view_groups))
    })
}

/// Loads `relationship` (and its entire recursive `query.loads` subtree) breadth-first,
/// returning presented [`LoadedRow`] trees ready for [`crate::Resource::attach`] /
/// [`crate::Resource::from_loaded`].
pub(crate) fn load_related_loaded<'a, D: DataLayer>(
    ctx: &'a Context<D>,
    resource: &'static ResourceDef,
    relationship: &'a str,
    sources: &'a [FieldMap],
    query: &'a RelatedQuery,
) -> Pin<Box<dyn Future<Output = Result<Vec<Vec<LoadedRow>>>> + Send + 'a>> {
    Box::pin(async move {
        let rel = validate_related_query_rel(resource, relationship, query, 0)?;
        let dest = (rel.destination)();
        if sources.is_empty() {
            return Ok(Vec::new());
        }
        let child_source_cols =
            child_source_columns(dest, query.loads.iter().map(|(name, _)| name.as_str()));
        let fetched =
            fetch_related_level(ctx, resource, rel, sources, query, &child_source_cols).await?;
        if fetched.groups.is_empty() {
            return Ok(vec![Vec::new(); sources.len()]);
        }

        let mut group_entries: Vec<(Vec<Value>, usize)> = Vec::with_capacity(fetched.groups.len());
        let mut flat_raw: Vec<FieldMap> = Vec::new();
        for (key, rows) in fetched.groups {
            group_entries.push((key, rows.len()));
            flat_raw.extend(rows);
        }

        super::read::after_read(fetched.action, &fetched.arguments, &mut flat_raw)?;

        let mut flat_related: Vec<Vec<(String, Vec<LoadedRow>)>> = vec![Vec::new(); flat_raw.len()];

        if !query.loads.is_empty() && !flat_raw.is_empty() {
            let env = ctx.template_env();
            let hidden_per_row: Vec<Vec<&'static str>> = if dest.field_policies.is_empty() {
                vec![Vec::new(); flat_raw.len()]
            } else {
                flat_raw
                    .iter()
                    .map(|row| crate::policy::hidden_fields_with_env(dest, &env, row))
                    .collect::<Result<Vec<_>>>()?
            };
            let raw_ref: &[FieldMap] = &flat_raw;
            let hidden_ref: &[Vec<&'static str>] = &hidden_per_row;
            let child_results = try_join_all(query.loads.iter().map(
                |(child_rel, child_query)| async move {
                    let child_sources: Vec<FieldMap> = if dest.field_policies.is_empty() {
                        raw_ref.to_vec()
                    } else {
                        raw_ref
                            .iter()
                            .zip(hidden_ref)
                            .map(|(row, hidden)| {
                                if hidden.iter().any(|field| *field == child_rel.as_str()) {
                                    FieldMap::new()
                                } else {
                                    row.clone()
                                }
                            })
                            .collect()
                    };
                    let groups =
                        load_related_loaded(ctx, dest, child_rel, &child_sources, child_query)
                            .await?;
                    Ok::<_, Error>((child_rel.clone(), groups))
                },
            ))
            .await?;

            for (child_rel, groups) in child_results {
                for (slot, children) in flat_related.iter_mut().zip(groups) {
                    slot.push((child_rel.clone(), children));
                }
            }
        }

        let presenter = ctx.presenter(dest)?;
        let mut flat_loaded: Vec<LoadedRow> = Vec::with_capacity(flat_raw.len());
        for (raw, related) in flat_raw.into_iter().zip(flat_related) {
            let mut fields = presenter.present_fields(raw.into())?;
            for operand in &fetched.operands {
                fields.remove(*operand);
            }
            flat_loaded.push(LoadedRow { fields, related });
        }

        let mut loaded_groups: BTreeMap<Vec<Value>, Vec<LoadedRow>> = BTreeMap::new();
        let mut iter = flat_loaded.into_iter();
        for (key, count) in group_entries {
            loaded_groups.insert(key, iter.by_ref().take(count).collect());
        }
        Ok(distribute(fetched.keys, loaded_groups))
    })
}

fn child_source_columns<'a>(
    dest: &'static ResourceDef,
    child_rels: impl Iterator<Item = &'a str>,
) -> Vec<&'static str> {
    let mut cols = Vec::new();
    for rel_name in child_rels {
        if let Some(rel) = dest.relationship(rel_name) {
            for col in rel.source_columns() {
                if !cols.contains(&col) {
                    cols.push(col);
                }
            }
        }
    }
    cols
}

struct FetchedLevel {
    keys: Vec<Option<Vec<Value>>>,
    groups: BTreeMap<Vec<Value>, Vec<FieldMap>>,
    operands: Vec<&'static str>,
    action: &'static ActionDef,
    arguments: FieldMap,
}

async fn fetch_related_level<D: DataLayer>(
    ctx: &Context<D>,
    resource: &ResourceDef,
    rel: &RelationshipDef,
    sources: &[FieldMap],
    query: &RelatedQuery,
    extra_source_cols: &[&str],
) -> Result<FetchedLevel> {
    let dest = (rel.destination)();
    let dest_action = read_action(dest, query.action.as_deref())?;
    let mut arguments = query.arguments.clone();
    crate::apply_argument_defaults(dest_action.arguments, &mut arguments);

    match rel.kind {
        RelKind::BelongsTo | RelKind::HasMany | RelKind::HasOne => {
            let keys: Vec<Option<Vec<Value>>> = sources
                .iter()
                .map(|source| rel.source_key(source))
                .collect();
            let columns = rel.destination_columns();
            let first_values: Vec<Value> = keys
                .iter()
                .flatten()
                .filter_map(|key| key.first().cloned())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            // No source has a key: nothing to read, nor to scope a read for.
            if first_values.is_empty() {
                return Ok(FetchedLevel {
                    keys,
                    groups: BTreeMap::new(),
                    operands: Vec::new(),
                    action: dest_action,
                    arguments,
                });
            }
            let env = ctx.template_env();
            let mut reading_cols: Vec<&str> = columns.clone();
            for col in extra_source_cols {
                if !reading_cols.contains(col) {
                    reading_cols.push(*col);
                }
            }
            let (read, operands) = related_read(
                ctx,
                dest,
                dest_action,
                &arguments,
                crate::policy::readable_condition(dest, &columns, &env)?,
                &query.reading(&reading_cols),
            )?;
            let mut groups: BTreeMap<Vec<Value>, Vec<FieldMap>> = BTreeMap::new();
            let by = PerKey::Attribute(columns[0]);
            if columns.len() == 1 && paged(&read) && ctx.raw_data().can_run_query_per_key(dest, &by)
            {
                let per_key = read_per_key(ctx, dest, &read, &by, &first_values).await?;
                for (value, rows) in first_values.into_iter().zip(per_key) {
                    groups.insert(vec![value], rows);
                }
            } else {
                let mut related = read_batch(ctx, dest, columns[0], first_values, read).await?;
                // Each row moves into its key's group, and each group is paged once.
                for row in std::mem::take(&mut related.rows) {
                    if let Some(key) = rel.destination_key(&row) {
                        groups.entry(key).or_default().push(row);
                    }
                }
                for rows in groups.values_mut() {
                    *rows = related.page(std::mem::take(rows));
                }
            }
            Ok(FetchedLevel {
                keys,
                groups,
                operands,
                action: dest_action,
                arguments,
            })
        }
        RelKind::ManyToMany => {
            let keys: Vec<Option<Vec<Value>>> = sources
                .iter()
                .map(|source| {
                    required_pk(source, rel.source_attribute)
                        .ok()
                        .map(|id| vec![id])
                })
                .collect();
            let source_ids: Vec<Value> = keys
                .iter()
                .flatten()
                .flatten()
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let through = rel.through.ok_or_else(|| {
                Error::Invalid(format!(
                    "many_to_many relationship `{}` on `{}` requires through join resource",
                    rel.name, resource.name
                ))
            })?();
            let source_on_join = rel
                .source_attribute_on_join_resource
                .unwrap_or(rel.source_attribute);
            let dest_on_join = rel
                .destination_attribute_on_join_resource
                .unwrap_or(rel.destination_attribute);
            if source_ids.is_empty() {
                return Ok(FetchedLevel {
                    keys,
                    groups: BTreeMap::new(),
                    operands: Vec::new(),
                    action: dest_action,
                    arguments,
                });
            }
            let env = ctx.template_env();
            let mut reading_cols: Vec<&str> = vec![rel.destination_attribute];
            for col in extra_source_cols {
                if !reading_cols.contains(col) {
                    reading_cols.push(*col);
                }
            }
            let (read, operands) = related_read(
                ctx,
                dest,
                dest_action,
                &arguments,
                crate::policy::readable_condition(dest, &[rel.destination_attribute], &env)?,
                &query.reading(&reading_cols),
            )?;
            let mut groups: BTreeMap<Vec<Value>, Vec<FieldMap>> = BTreeMap::new();
            // The join rows as the actor reads them, linking each source to its rows.
            let through_action = through.default_read();
            let mut through_args = FieldMap::new();
            crate::apply_argument_defaults(through_action.arguments, &mut through_args);
            let (joins, _) = related_read(
                ctx,
                through,
                through_action,
                &through_args,
                crate::policy::readable_condition(through, &[source_on_join, dest_on_join], &env)?,
                &RelatedQuery::default(),
            )?;
            let by = PerKey::Through {
                resource: through,
                filter: joins.filter.as_ref(),
                source: source_on_join,
                destination: dest_on_join,
                attribute: rel.destination_attribute,
            };
            if paged(&read) && ctx.raw_data().can_run_query_per_key(dest, &by) {
                let per_key = read_per_key(ctx, dest, &read, &by, &source_ids).await?;
                for (value, rows) in source_ids.into_iter().zip(per_key) {
                    groups.insert(vec![value], rows);
                }
            } else {
                let mut join_rows =
                    read_batch(ctx, through, source_on_join, source_ids, joins.clone()).await?;
                super::read::after_read(through_action, &through_args, &mut join_rows.rows)?;
                let mut source_to_dest: HashMap<Value, HashSet<Value>> = HashMap::new();
                let mut all_dest_ids: BTreeSet<Value> = BTreeSet::new();
                for j_row in &join_rows.rows {
                    if let (Ok(s_id), Ok(d_id)) = (
                        required_pk(j_row, source_on_join),
                        required_pk(j_row, dest_on_join),
                    ) {
                        source_to_dest.entry(s_id).or_default().insert(d_id.clone());
                        all_dest_ids.insert(d_id);
                    }
                }
                // Each source's rows keep the destination read's order.
                let related = read_batch(
                    ctx,
                    dest,
                    rel.destination_attribute,
                    all_dest_ids.into_iter().collect(),
                    read,
                )
                .await?;
                for (source_id, linked) in source_to_dest {
                    let rows = related
                        .rows
                        .iter()
                        .filter(|row| {
                            required_pk(row, rel.destination_attribute)
                                .is_ok_and(|id| linked.contains(&id))
                        })
                        .cloned()
                        .collect();
                    groups.insert(vec![source_id], related.page(rows));
                }
            }
            Ok(FetchedLevel {
                keys,
                groups,
                operands,
                action: dest_action,
                arguments,
            })
        }
    }
}

/// How many of `query`'s rows relate to each of `sources`, in the same order.
///
/// The count is the relationship read's, as Ash counts a nested page: the destination's
/// read policies, the tenant and `query`'s filter (with the arguments of the calculations
/// it filters on), with no limit, offset or sort. It counts the rows the page can link to
/// a source: a row whose key a field policy hides from the actor links to none, so it
/// isn't counted. Each distinct key is counted through the data layer, `COUNT(*)` where
/// it has one. Sources that share a key share a count.
pub async fn count_related_query<D: DataLayer>(
    ctx: &Context<D>,
    resource: &ResourceDef,
    relationship: &str,
    sources: &[crate::RelationshipSource],
    query: &RelatedQuery,
) -> Result<Vec<usize>> {
    let records: Vec<FieldMap> = sources
        .iter()
        .map(crate::RelationshipSource::fields)
        .collect();
    let sources = records.as_slice();
    let rel = resource.relationship(relationship).ok_or_else(|| {
        Error::Invalid(format!(
            "unknown relationship `{relationship}` on {}",
            resource.name
        ))
    })?;
    let dest = (rel.destination)();
    let dest_action = read_action(dest, query.action.as_deref())?;
    let mut arguments = query.arguments.clone();
    crate::apply_argument_defaults(dest_action.arguments, &mut arguments);
    let shape = RelatedQuery {
        action: query.action.clone(),
        arguments: query.arguments.clone(),
        filter: query.filter.clone(),
        calculation_args: query.calculation_args.clone(),
        ..RelatedQuery::default()
    };
    // The rows the page links: their keys readable to the actor.
    let policy_env = ctx.template_env();
    let linkable = |columns: &[&str]| -> Result<CompiledQuery> {
        let readable = crate::policy::readable_condition(dest, columns, &policy_env)?;
        let (read, _) = related_read(ctx, dest, dest_action, &arguments, readable, &shape)?;
        Ok(unpaged(read))
    };
    match rel.kind {
        RelKind::BelongsTo | RelKind::HasMany | RelKind::HasOne => {
            let keys: Vec<Option<Vec<Value>>> = sources
                .iter()
                .map(|source| rel.source_key(source))
                .collect();
            if keys.iter().all(Option::is_none) {
                return Ok(vec![0; sources.len()]);
            }
            let base = linkable(&rel.destination_columns())?;
            let mut counts: BTreeMap<Vec<Value>, usize> = BTreeMap::new();
            for source in sources {
                let Some(key) = rel.source_key(source) else {
                    continue;
                };
                if counts.contains_key(&key) {
                    continue;
                }
                let mut read = base.clone();
                let link = rel.destination_filter(source).expect("a present key links");
                read.filter = Some(Filter::and(read.filter.take().into_iter().chain([link])));
                counts.insert(
                    key,
                    ctx.raw_data()
                        .count(&crate::CountPlan::new(ctx, dest, &read))
                        .await?,
                );
            }
            Ok(keys
                .into_iter()
                .map(|key| key.and_then(|key| counts.get(&key).copied()).unwrap_or(0))
                .collect())
        }
        RelKind::ManyToMany => {
            let keys: Vec<Option<Value>> = sources
                .iter()
                .map(|source| required_pk(source, rel.source_attribute).ok())
                .collect();
            let source_ids: Vec<Value> = keys
                .iter()
                .flatten()
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            if source_ids.is_empty() {
                return Ok(vec![0; sources.len()]);
            }
            let through = rel.through.ok_or_else(|| {
                Error::Invalid(format!(
                    "many_to_many relationship `{}` on `{}` requires through join resource",
                    rel.name, resource.name
                ))
            })?();
            let source_on_join = rel
                .source_attribute_on_join_resource
                .unwrap_or(rel.source_attribute);
            let dest_on_join = rel
                .destination_attribute_on_join_resource
                .unwrap_or(rel.destination_attribute);
            let through_action = through.default_read();
            let mut through_args = FieldMap::new();
            crate::apply_argument_defaults(through_action.arguments, &mut through_args);
            let (mut joins, _) = related_read(
                ctx,
                through,
                through_action,
                &through_args,
                crate::policy::readable_condition(
                    through,
                    &[source_on_join, dest_on_join],
                    &policy_env,
                )?,
                &RelatedQuery::default(),
            )?;
            joins.limit = None;
            joins.offset = None;
            let mut join_rows = read_batch(ctx, through, source_on_join, source_ids, joins).await?;
            super::read::after_read(through_action, &through_args, &mut join_rows.rows)?;
            let mut linked: BTreeMap<Value, BTreeSet<Value>> = BTreeMap::new();
            for row in &join_rows.rows {
                if let (Ok(source_id), Ok(dest_id)) = (
                    required_pk(row, source_on_join),
                    required_pk(row, dest_on_join),
                ) {
                    linked.entry(source_id).or_default().insert(dest_id);
                }
            }
            let base = linkable(&[rel.destination_attribute])?;
            let mut counts: BTreeMap<Value, usize> = BTreeMap::new();
            for source_id in keys.iter().flatten() {
                if counts.contains_key(source_id) {
                    continue;
                }
                let Some(ids) = linked.get(source_id).filter(|ids| !ids.is_empty()) else {
                    counts.insert(source_id.clone(), 0);
                    continue;
                };
                let mut read = base.clone();
                let among = Filter::in_list(rel.destination_attribute, ids.iter().cloned());
                read.filter = Some(Filter::and(read.filter.take().into_iter().chain([among])));
                counts.insert(
                    source_id.clone(),
                    ctx.raw_data()
                        .count(&crate::CountPlan::new(ctx, dest, &read))
                        .await?,
                );
            }
            Ok(keys
                .into_iter()
                .map(|key| key.and_then(|key| counts.get(&key).copied()).unwrap_or(0))
                .collect())
        }
    }
}

/// `read` with the paging and the loads taken off, so a count counts every matching row.
/// The calculations' arguments stay: the filter may compute a calculation that takes them.
fn unpaged(mut read: CompiledQuery) -> CompiledQuery {
    read.limit = None;
    read.offset = None;
    read.sort.clear();
    read.select = None;
    read.aggregates.clear();
    read.calculations.clear();
    read
}

/// Each source's rows, by its key. Sources sharing a key (posts by one author) each get
/// its rows: copies for all but the last, which takes them.
fn distribute<T: Clone>(
    keys: Vec<Option<Vec<Value>>>,
    mut groups: BTreeMap<Vec<Value>, Vec<T>>,
) -> Vec<Vec<T>> {
    let mut seen = BTreeSet::new();
    let last: Vec<bool> = keys
        .iter()
        .rev()
        .map(|key| key.as_ref().is_some_and(|key| seen.insert(key)))
        .collect();
    keys.iter()
        .zip(last.into_iter().rev())
        .map(|(key, last)| match key {
            Some(key) if last => groups.remove(key).unwrap_or_default(),
            Some(key) => groups.get(key).cloned().unwrap_or_default(),
            None => Vec::new(),
        })
        .collect()
}

/// Whether a read pages its rows.
fn paged(read: &CompiledQuery) -> bool {
    read.limit.is_some() || read.offset.is_some_and(|offset| offset > 0)
}

/// `read` once for each of `keys`, as the data layer joins it laterally, its rows as the
/// actor may see them.
async fn read_per_key<D: DataLayer>(
    ctx: &Context<D>,
    dest: &ResourceDef,
    read: &CompiledQuery,
    by: &PerKey<'_>,
    keys: &[Value],
) -> Result<Vec<Vec<FieldMap>>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let per_key = ctx
        .raw_data()
        .run_query_per_key(&crate::PerKeyPlan::new(ctx, dest, read, *by, keys))
        .await?;
    Ok(per_key)
}

/// Rows read for many sources at once, and the paging their read applies to each
/// source's share of them.
pub(crate) struct Related {
    pub(crate) rows: Vec<FieldMap>,
    offset: usize,
    limit: Option<usize>,
}

impl Related {
    /// One source's rows, paged as its read pages them.
    fn page(&self, rows: Vec<FieldMap>) -> Vec<FieldMap> {
        if self.offset == 0 && self.limit.is_none_or(|limit| rows.len() <= limit) {
            return rows;
        }
        rows.into_iter()
            .skip(self.offset)
            .take(self.limit.unwrap_or(usize::MAX))
            .collect()
    }
}

/// The read of `dest` a relationship load runs: through `action` (with `arguments`) in
/// the context's tenant, shaped by `shape`, and filtered by pre-filled `readable_condition` too.
/// Returns the compiled query along with any unrequested policy-operand calculations and
/// aggregates that were added solely so field policies can evaluate them.
fn related_read<D>(
    ctx: &Context<D>,
    dest: &ResourceDef,
    action: &ActionDef,
    arguments: &FieldMap,
    readable_condition: Option<Filter>,
    shape: &RelatedQuery,
) -> Result<(CompiledQuery, Vec<&'static str>)> {
    let mut shape = shape.clone();
    let mut operands = Vec::new();
    for operand in crate::policy::field_policy_fields(dest) {
        if dest.attribute(operand).is_some() {
            if let Some(select) = &mut shape.select
                && !select.iter().any(|name| name == operand)
            {
                select.push(operand.to_string());
            }
        } else if dest.calculation(operand).is_some()
            && !shape.calculations.iter().any(|name| name == operand)
        {
            shape.calculations.push(operand.to_string());
            operands.push(operand);
        } else if dest.aggregate(operand).is_some()
            && !shape.aggregates.iter().any(|name| name == operand)
        {
            shape.aggregates.push(operand.to_string());
            operands.push(operand);
        }
    }
    let query = super::read::scope_read_with_filled(
        dest,
        action,
        ctx.authorization_actor(),
        arguments,
        CompiledQuery {
            filter: shape.filter.clone(),
            sort: shape.sort.clone(),
            limit: shape.limit,
            offset: shape.offset,
            select: shape.select.clone(),
            aggregates: shape.aggregates.clone(),
            calculations: shape.calculations.clone(),
            calculation_args: shape.calculation_args.clone(),
            tenant: ctx.tenant().map(str::to_owned),
            context: ctx.metadata().clone(),
            ..CompiledQuery::default()
        },
        readable_condition.into_iter().collect(),
    )?;
    Ok((query, operands))
}

/// `read` of the rows whose `field` is one of `values`, all at once. The batch serves
/// many sources, so the read's paging is taken out, for each source's rows.
async fn read_batch<D: DataLayer>(
    ctx: &Context<D>,
    dest: &ResourceDef,
    field: &str,
    values: Vec<Value>,
    mut read: CompiledQuery,
) -> Result<Related> {
    let mut related = Related {
        rows: Vec::new(),
        offset: read.offset.take().unwrap_or(0),
        limit: read.limit.take(),
    };
    if values.is_empty() {
        return Ok(related);
    }
    let by_key = Filter::in_list(field, values);
    read.filter = Some(match read.filter.take() {
        Some(filter) => Filter::and([by_key, filter]),
        None => by_key,
    });
    related.rows = ctx
        .raw_data()
        .run_query(&crate::QueryPlan::new(ctx, dest, &read))
        .await?;
    Ok(related)
}
