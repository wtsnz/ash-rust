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

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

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
    resource: &ResourceDef,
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
    /// switching actions replaces arguments together with the action, sorts deduplicate by
    /// field, and nested loads merge recursively.
    pub fn merge(&mut self, other: RelatedQuery) {
        merge_action_and_args(
            &mut self.action,
            &mut self.arguments,
            other.action,
            other.arguments,
        );
        if other.cursor_sort.is_some() {
            self.cursor_sort = other.cursor_sort;
        }
        self.filter = match (self.filter.take(), other.filter) {
            (Some(left), Some(right)) => Some(Filter::and([left, right])),
            (left, right) => left.or(right),
        };
        merge_sorts(&mut self.sort, other.sort);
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

pub(crate) fn merge_action_and_args(
    target_action: &mut Option<String>,
    target_args: &mut FieldMap,
    other_action: Option<String>,
    other_args: FieldMap,
) {
    match other_action {
        Some(action) if target_action.as_deref() != Some(action.as_str()) => {
            *target_action = Some(action);
            *target_args = other_args;
        }
        Some(_) | None => {
            target_args.extend(other_args);
        }
    }
}

pub(crate) fn merge_sorts(target: &mut Vec<Sort>, other: Vec<Sort>) {
    for sort in other {
        if !target.iter().any(|existing| existing.field == sort.field) {
            target.push(sort);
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
    /// nested loads moved from `query.loads` into `nested` so they are stored once.
    pub fn new(relationship: impl Into<String>, mut query: RelatedQuery) -> Self {
        let relationship = relationship.into();
        let nested = view_loads_from_related(std::mem::take(&mut query.loads));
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

fn view_loads_from_related(loads: Vec<(String, RelatedQuery)>) -> Vec<ViewLoad> {
    loads
        .into_iter()
        .map(|(name, mut query)| {
            let nested = view_loads_from_related(std::mem::take(&mut query.loads));
            ViewLoad {
                key: name.clone(),
                relationship: name,
                query,
                nested,
            }
        })
        .collect()
}

/// Validates a `RelatedQuery` tree against `dest`, including action, calculations,
/// aggregates, and all nested relationships, up to [`MAX_LOAD_DEPTH`] relationship hops
/// (`depth == 0` is the root resource, `depth == 1` is the first relationship hop).
pub(crate) fn validate_related_query(
    dest: &ResourceDef,
    query: &RelatedQuery,
    depth: usize,
) -> Result<()> {
    if depth > MAX_LOAD_DEPTH {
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
    if loads.is_empty() {
        return Ok(());
    }
    if depth > MAX_LOAD_DEPTH {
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
    resource: &ResourceDef,
    relationship: &str,
    sources: &[crate::RelationshipSource],
    query: &RelatedQuery,
) -> Result<Vec<Vec<crate::View>>> {
    validate_related_query_rel(resource, relationship, query, 1)?;
    if sources.is_empty() {
        return Ok(Vec::new());
    }
    let mut query_without_loads = query.clone();
    let nested = view_loads_from_related(std::mem::take(&mut query_without_loads.loads));
    let source_maps: Vec<Option<FieldMap>> = sources
        .iter()
        .map(|source| (!source.is_forbidden()).then(|| source.fields()))
        .collect();
    let source_refs: Vec<Option<&FieldMap>> = source_maps.iter().map(Option::as_ref).collect();
    load_related_views_level_unchecked(
        ctx,
        resource,
        relationship,
        &source_refs,
        &query_without_loads,
        &nested,
    )
    .await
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
    resource: &'a ResourceDef,
    records: &'a mut [crate::View],
    loads: &'a [ViewLoad],
) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
    Box::pin(async move {
        validate_view_loads(resource, loads, 1)?;
        load_views_unchecked(ctx, resource, records, loads).await
    })
}

fn load_views_unchecked<'a, D: DataLayer>(
    ctx: &'a Context<D>,
    resource: &'a ResourceDef,
    records: &'a mut [crate::View],
    loads: &'a [ViewLoad],
) -> BoxFuture<'a, Result<()>> {
    Box::pin(async move {
        if records.is_empty() || loads.is_empty() {
            return Ok(());
        }
        let records_ref: &[crate::View] = records;
        let loaded = try_join_all(loads.iter().map(|load| async move {
            let rel = resource
                .relationship(&load.relationship)
                .expect("validated at entry");
            let source_maps: Vec<Option<FieldMap>> = records_ref
                .iter()
                .map(|record| {
                    let source = record.relationship_source(rel);
                    (!source.is_forbidden()).then(|| source.fields())
                })
                .collect();
            let source_refs: Vec<Option<&FieldMap>> =
                source_maps.iter().map(Option::as_ref).collect();
            let effective_nested: Vec<ViewLoad>;
            let nested_slice: &[ViewLoad] = if !load.nested.is_empty() {
                &load.nested
            } else if !load.query.loads.is_empty() {
                effective_nested = view_loads_from_related(load.query.loads.clone());
                &effective_nested
            } else {
                &[]
            };
            let values = load_related_views_level_unchecked(
                ctx,
                resource,
                &load.relationship,
                &source_refs,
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

fn load_related_views_level_unchecked<'a, D: DataLayer>(
    ctx: &'a Context<D>,
    resource: &'a ResourceDef,
    relationship: &'a str,
    sources: &'a [Option<&'a FieldMap>],
    query: &'a RelatedQuery,
    nested: &'a [ViewLoad],
) -> BoxFuture<'a, Result<Vec<Vec<crate::View>>>> {
    Box::pin(async move {
        let rel = resource
            .relationship(relationship)
            .expect("validated at entry");
        let dest = (rel.destination)();
        if sources.is_empty() {
            return Ok(Vec::new());
        }
        let child_source_cols =
            child_source_columns(dest, nested.iter().map(|load| load.relationship.as_str()));
        let mut fetched =
            fetch_related_level(ctx, resource, rel, sources, query, &child_source_cols).await?;
        if fetched.ran_dest_read {
            super::read::after_read(fetched.action, &fetched.arguments, &mut fetched.rows)?;
        }
        if fetched.rows.is_empty() {
            return Ok(vec![Vec::new(); sources.len()]);
        }

        let selected = query.select.as_ref().map(|select| {
            select
                .iter()
                .chain(&query.calculations)
                .chain(&query.aggregates)
                .cloned()
                .collect::<Vec<_>>()
        });
        let presenter = ctx.presenter(dest)?;
        let mut flat_views: Vec<crate::View> = Vec::with_capacity(fetched.rows.len());
        for row in fetched.rows {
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
            load_views_unchecked(ctx, dest, &mut flat_views, nested).await?;
        }

        Ok(distribute_indices(&fetched.per_source, flat_views))
    })
}

/// Loads `relationship` (and its entire recursive `query.loads` subtree) breadth-first,
/// returning presented [`LoadedRow`] trees ready for [`crate::Resource::attach`] /
/// [`crate::Resource::from_loaded`]. Callers must validate `query` at the public entry
/// point before invoking this helper.
pub(crate) fn load_related_loaded_unchecked<'a, D: DataLayer>(
    ctx: &'a Context<D>,
    resource: &'a ResourceDef,
    relationship: &'a str,
    sources: &'a [Option<&'a FieldMap>],
    query: &'a RelatedQuery,
) -> BoxFuture<'a, Result<Vec<Vec<LoadedRow>>>> {
    Box::pin(async move {
        let rel = resource
            .relationship(relationship)
            .expect("validated at entry");
        let dest = (rel.destination)();
        if sources.is_empty() {
            return Ok(Vec::new());
        }
        let child_source_cols =
            child_source_columns(dest, query.loads.iter().map(|(name, _)| name.as_str()));
        let mut fetched =
            fetch_related_level(ctx, resource, rel, sources, query, &child_source_cols).await?;
        if fetched.ran_dest_read {
            super::read::after_read(fetched.action, &fetched.arguments, &mut fetched.rows)?;
        }
        if fetched.rows.is_empty() {
            return Ok(vec![Vec::new(); sources.len()]);
        }

        let presenter = ctx.presenter(dest)?;
        let mut flat_related: Vec<Vec<(String, Vec<LoadedRow>)>> =
            vec![Vec::new(); fetched.rows.len()];
        let mut precomputed_hidden: Option<Vec<HashSet<String>>> = None;

        if !query.loads.is_empty() {
            let check_rel_policies = query
                .loads
                .iter()
                .any(|(child_rel, _)| presenter.has_field_policy(child_rel));
            if check_rel_policies {
                let hidden = fetched
                    .rows
                    .iter()
                    .map(|row| presenter.hidden_fields_for(row))
                    .collect::<Result<Vec<_>>>()?;
                precomputed_hidden = Some(hidden);
            }
            let raw_ref: &[FieldMap] = &fetched.rows;
            let hidden_ref: Option<&[HashSet<String>]> = precomputed_hidden.as_deref();
            let child_results = try_join_all(query.loads.iter().map(
                |(child_rel, child_query)| async move {
                    let child_sources: Vec<Option<&FieldMap>> = match hidden_ref {
                        None => raw_ref.iter().map(Some).collect(),
                        Some(hidden_rows) => raw_ref
                            .iter()
                            .zip(hidden_rows)
                            .map(|(row, hidden)| {
                                (!hidden.contains(child_rel.as_str())).then_some(row)
                            })
                            .collect(),
                    };
                    let groups = load_related_loaded_unchecked(
                        ctx,
                        dest,
                        child_rel,
                        &child_sources,
                        child_query,
                    )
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

        let mut flat_loaded: Vec<LoadedRow> = Vec::with_capacity(fetched.rows.len());
        match precomputed_hidden {
            Some(hidden_rows) => {
                for ((raw, related), hidden) in
                    fetched.rows.into_iter().zip(flat_related).zip(hidden_rows)
                {
                    let mut fields = presenter.present_fields_with_hidden(raw.into(), hidden)?;
                    for operand in &fetched.operands {
                        fields.remove(*operand);
                    }
                    flat_loaded.push(LoadedRow { fields, related });
                }
            }
            None => {
                for (raw, related) in fetched.rows.into_iter().zip(flat_related) {
                    let mut fields = presenter.present_fields(raw.into())?;
                    for operand in &fetched.operands {
                        fields.remove(*operand);
                    }
                    flat_loaded.push(LoadedRow { fields, related });
                }
            }
        }

        Ok(distribute_indices(&fetched.per_source, flat_loaded))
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
    /// Distinct destination rows to run `after_read`, nested loads, and presentation on once.
    rows: Vec<FieldMap>,
    /// For each source in `sources`, the indices into `rows` belonging to that source.
    per_source: Vec<Vec<usize>>,
    operands: Vec<&'static str>,
    action: &'static ActionDef,
    arguments: FieldMap,
    ran_dest_read: bool,
}

async fn fetch_related_level<D: DataLayer>(
    ctx: &Context<D>,
    resource: &ResourceDef,
    rel: &RelationshipDef,
    sources: &[Option<&FieldMap>],
    query: &RelatedQuery,
    extra_source_cols: &[&str],
) -> Result<FetchedLevel> {
    let dest = (rel.destination)();
    let dest_action = read_action(dest, query.action.as_deref())?;
    let arguments = query.arguments.clone();

    // Every parent had this relationship hidden by a parent-level field policy: do not
    // run destination authorization/tenancy checks or queries.
    if sources.iter().all(Option::is_none) {
        return Ok(FetchedLevel {
            rows: Vec::new(),
            per_source: vec![Vec::new(); sources.len()],
            operands: Vec::new(),
            action: dest_action,
            arguments,
            ran_dest_read: false,
        });
    }

    match rel.kind {
        RelKind::BelongsTo | RelKind::HasMany | RelKind::HasOne => {
            let keys: Vec<Option<Vec<Value>>> = sources
                .iter()
                .map(|source| source.and_then(|fields| rel.source_key(fields)))
                .collect();
            let columns = rel.destination_columns();
            let env = ctx.template_env();
            let mut reading_cols: Vec<&str> = columns.clone();
            for col in extra_source_cols {
                if !reading_cols.contains(col) {
                    reading_cols.push(*col);
                }
            }
            let (mut read, operands) = related_read(
                ctx,
                dest,
                dest_action,
                &arguments,
                crate::policy::readable_condition(dest, &columns, &env)?,
                &query.reading(&reading_cols),
            )?;
            if rel.kind == RelKind::HasOne {
                read.limit = Some(read.limit.map_or(1, |limit| limit.min(1)));
            }
            let first_values: Vec<Value> = keys
                .iter()
                .flatten()
                .filter_map(|key| key.first().cloned())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            if first_values.is_empty() {
                return Ok(FetchedLevel {
                    rows: Vec::new(),
                    per_source: vec![Vec::new(); sources.len()],
                    operands,
                    action: dest_action,
                    arguments,
                    ran_dest_read: true,
                });
            }
            let mut flat_rows: Vec<FieldMap> = Vec::new();
            let mut group_indices: BTreeMap<Vec<Value>, Vec<usize>> = BTreeMap::new();
            let by = PerKey::Attribute(columns[0]);
            if columns.len() == 1 && paged(&read) && ctx.raw_data().can_run_query_per_key(dest, &by)
            {
                let per_key = read_per_key(ctx, dest, &read, &by, &first_values).await?;
                for (value, rows) in first_values.into_iter().zip(per_key) {
                    let start = flat_rows.len();
                    flat_rows.extend(rows);
                    let end = flat_rows.len();
                    if start < end {
                        group_indices.insert(vec![value], (start..end).collect());
                    }
                }
            } else {
                let mut related = read_batch(ctx, dest, columns[0], first_values, read).await?;
                let wanted: Option<BTreeSet<&Vec<Value>>> =
                    (columns.len() > 1).then(|| keys.iter().flatten().collect());
                let mut grouped: BTreeMap<Vec<Value>, Vec<FieldMap>> = BTreeMap::new();
                for row in std::mem::take(&mut related.rows) {
                    if let Some(key) = rel.destination_key(&row)
                        && wanted.as_ref().is_none_or(|wanted| wanted.contains(&key))
                    {
                        grouped.entry(key).or_default().push(row);
                    }
                }
                for (key, rows) in grouped {
                    let paged_rows = related.page(rows);
                    let start = flat_rows.len();
                    flat_rows.extend(paged_rows);
                    let end = flat_rows.len();
                    if start < end {
                        group_indices.insert(key, (start..end).collect());
                    }
                }
            }
            let per_source = keys
                .into_iter()
                .map(|key| {
                    key.and_then(|key| group_indices.get(&key).cloned())
                        .unwrap_or_default()
                })
                .collect();
            Ok(FetchedLevel {
                rows: flat_rows,
                per_source,
                operands,
                action: dest_action,
                arguments,
                ran_dest_read: true,
            })
        }
        RelKind::ManyToMany => {
            let keys: Vec<Option<Value>> = sources
                .iter()
                .map(|source| {
                    source.and_then(|fields| required_pk(fields, rel.source_attribute).ok())
                })
                .collect();
            let source_ids: Vec<Value> = keys
                .iter()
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
            let through_action = through.default_read();
            let through_args = FieldMap::new();
            let (joins, _) = related_read(
                ctx,
                through,
                through_action,
                &through_args,
                crate::policy::readable_condition(through, &[source_on_join, dest_on_join], &env)?,
                &RelatedQuery::default(),
            )?;
            if source_ids.is_empty() {
                super::read::after_read(through_action, &through_args, &mut [])?;
                return Ok(FetchedLevel {
                    rows: Vec::new(),
                    per_source: vec![Vec::new(); sources.len()],
                    operands,
                    action: dest_action,
                    arguments,
                    ran_dest_read: true,
                });
            }
            let by = PerKey::Through {
                resource: through,
                filter: joins.filter.as_ref(),
                source: source_on_join,
                destination: dest_on_join,
                attribute: rel.destination_attribute,
            };
            let through_has_after_action = through_action
                .preparations
                .iter()
                .any(|prep| matches!(prep, crate::action::PreparationDef::AfterAction(_)));
            let mut flat_rows: Vec<FieldMap> = Vec::new();
            let mut source_indices: BTreeMap<Value, Vec<usize>> = BTreeMap::new();
            if !through_has_after_action
                && paged(&read)
                && ctx.raw_data().can_run_query_per_key(dest, &by)
            {
                let per_key = read_per_key(ctx, dest, &read, &by, &source_ids).await?;
                let mut seen_dest: HashMap<Value, usize> = HashMap::new();
                for (source_id, rows) in source_ids.into_iter().zip(per_key) {
                    let mut indices = Vec::with_capacity(rows.len());
                    for row in rows {
                        let idx = if let Ok(dest_id) = required_pk(&row, rel.destination_attribute)
                        {
                            if let Some(&existing) = seen_dest.get(&dest_id) {
                                existing
                            } else {
                                let idx = flat_rows.len();
                                flat_rows.push(row);
                                seen_dest.insert(dest_id, idx);
                                idx
                            }
                        } else {
                            let idx = flat_rows.len();
                            flat_rows.push(row);
                            idx
                        };
                        indices.push(idx);
                    }
                    source_indices.insert(source_id, indices);
                }
            } else {
                let mut join_rows =
                    read_batch(ctx, through, source_on_join, source_ids, joins.clone()).await?;
                super::read::after_read(through_action, &through_args, &mut join_rows.rows)?;
                let mut source_to_dest: BTreeMap<Value, HashSet<Value>> = BTreeMap::new();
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
                // Each source's rows keep the destination read's order, while each distinct
                // destination row is retained once for `after_read`, nested loads, and
                // presentation.
                let related = read_batch(
                    ctx,
                    dest,
                    rel.destination_attribute,
                    all_dest_ids.into_iter().collect(),
                    read,
                )
                .await?;
                let row_dest_ids: Vec<Option<Value>> = related
                    .rows
                    .iter()
                    .map(|row| required_pk(row, rel.destination_attribute).ok())
                    .collect();
                let mut raw_per_source: BTreeMap<Value, Vec<usize>> = BTreeMap::new();
                let mut used = vec![false; related.rows.len()];
                for (source_id, linked) in source_to_dest {
                    let matching: Vec<usize> = row_dest_ids
                        .iter()
                        .enumerate()
                        .filter_map(|(idx, id)| {
                            id.as_ref()
                                .is_some_and(|id| linked.contains(id))
                                .then_some(idx)
                        })
                        .collect();
                    let paged = related.page(matching);
                    for &idx in &paged {
                        used[idx] = true;
                    }
                    raw_per_source.insert(source_id, paged);
                }
                let mut remap = vec![0usize; related.rows.len()];
                for (idx, row) in related.rows.into_iter().enumerate() {
                    if used[idx] {
                        remap[idx] = flat_rows.len();
                        flat_rows.push(row);
                    }
                }
                for (source_id, indices) in raw_per_source {
                    source_indices.insert(
                        source_id,
                        indices.into_iter().map(|idx| remap[idx]).collect(),
                    );
                }
            }
            let per_source = keys
                .into_iter()
                .map(|key| {
                    key.and_then(|key| source_indices.get(&key).cloned())
                        .unwrap_or_default()
                })
                .collect();
            Ok(FetchedLevel {
                rows: flat_rows,
                per_source,
                operands,
                action: dest_action,
                arguments,
                ran_dest_read: true,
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
    let rel = resource.relationship(relationship).ok_or_else(|| {
        Error::Invalid(format!(
            "unknown relationship `{relationship}` on {}",
            resource.name
        ))
    })?;
    let dest = (rel.destination)();
    let dest_action = read_action(dest, query.action.as_deref())?;
    if sources.iter().all(crate::RelationshipSource::is_forbidden) {
        return Ok(vec![0; sources.len()]);
    }
    let records: Vec<Option<FieldMap>> = sources
        .iter()
        .map(|source| (!source.is_forbidden()).then(|| source.fields()))
        .collect();
    let arguments = query.arguments.clone();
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
            let base = linkable(&rel.destination_columns())?;
            let keys: Vec<Option<Vec<Value>>> = records
                .iter()
                .map(|source| source.as_ref().and_then(|fields| rel.source_key(fields)))
                .collect();
            if keys.iter().all(Option::is_none) {
                return Ok(vec![0; sources.len()]);
            }
            let mut counts: BTreeMap<Vec<Value>, usize> = BTreeMap::new();
            for source in records.iter().flatten() {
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
            let through_args = FieldMap::new();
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
            let base = linkable(&[rel.destination_attribute])?;
            let keys: Vec<Option<Value>> = records
                .iter()
                .map(|source| {
                    source
                        .as_ref()
                        .and_then(|fields| required_pk(fields, rel.source_attribute).ok())
                })
                .collect();
            let source_ids: Vec<Value> = keys
                .iter()
                .flatten()
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            if source_ids.is_empty() {
                super::read::after_read(through_action, &through_args, &mut [])?;
                return Ok(vec![0; sources.len()]);
            }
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

/// Fans `items` out to each source according to `per_source`, moving an item on its last
/// use and cloning only when multiple sources share it.
fn distribute_indices<T: Clone>(per_source: &[Vec<usize>], items: Vec<T>) -> Vec<Vec<T>> {
    let mut remaining = vec![0usize; items.len()];
    for indices in per_source {
        for &idx in indices {
            remaining[idx] += 1;
        }
    }
    let mut slots: Vec<Option<T>> = items.into_iter().map(Some).collect();
    per_source
        .iter()
        .map(|indices| {
            indices
                .iter()
                .map(|&idx| {
                    remaining[idx] -= 1;
                    if remaining[idx] == 0 {
                        slots[idx].take().expect("index counted once per use")
                    } else {
                        slots[idx]
                            .as_ref()
                            .expect("item still has remaining uses")
                            .clone()
                    }
                })
                .collect()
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
    /// One source's items, paged as its read pages them.
    fn page<T>(&self, items: Vec<T>) -> Vec<T> {
        if self.offset == 0 && self.limit.is_none_or(|limit| items.len() <= limit) {
            return items;
        }
        items
            .into_iter()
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
