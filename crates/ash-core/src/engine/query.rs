use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::marker::PhantomData;

use futures_util::future::try_join_all;

use crate::context::Context;
use crate::data_layer::{CompiledQuery, DataLayer, Sort};
use crate::error::{Error, Result};
use crate::filter::Filter;
use crate::keys::{AggregateName, CalcName, FieldName, RelName, Relation};
use crate::pipeline::read_action;
use crate::resource::{LoadedRow, Resource};
use crate::value::{FieldMap, Value};

use super::pagination::{Page, keyset_sort};
use super::read::scope_read;
use super::relations::{
    RelatedQuery, load_related_loaded_unchecked, merge_action_and_args, merge_sorts, push_load,
    validate_related_query, validate_related_query_rel,
};

/// Typed load plan for resource `R`.
///
/// Shapes a nested relationship load in [`Query::load_rel_with`] or [`Load::load_rel_with`],
/// or loads calculations, aggregates, and relationships onto already-fetched records via
/// [`load_on`] (matching Elixir Ash's `Ash.Query.load/2` and `Ash.load/3`).
pub struct Load<R> {
    query: RelatedQuery,
    _resource: PhantomData<fn() -> R>,
}

impl<R> Clone for Load<R> {
    fn clone(&self) -> Self {
        Self {
            query: self.query.clone(),
            _resource: PhantomData,
        }
    }
}

impl<R> std::fmt::Debug for Load<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Load").field("query", &self.query).finish()
    }
}

impl<R> Default for Load<R> {
    fn default() -> Self {
        Self::new()
    }
}

impl<R> Load<R> {
    pub fn new() -> Self {
        Self {
            query: RelatedQuery::default(),
            _resource: PhantomData,
        }
    }

    pub fn into_related_query(self) -> RelatedQuery {
        self.query
    }

    pub fn as_related_query(&self) -> &RelatedQuery {
        &self.query
    }
}

impl<R> From<Load<R>> for RelatedQuery {
    fn from(load: Load<R>) -> Self {
        load.query
    }
}

impl<R: Resource> Load<R> {
    /// Selects a named read action on `R` for this load (defaults to `R`'s primary/default read).
    pub fn action(mut self, name: impl Into<String>) -> Self {
        self.query.action = Some(name.into());
        self
    }

    /// Sets an action argument on this load.
    pub fn argument(mut self, name: impl Into<String>, value: impl Into<Value>) -> Self {
        self.query.arguments.insert(name.into(), value.into());
        self
    }

    /// Sets multiple action arguments on this load.
    pub fn arguments(mut self, args: FieldMap) -> Self {
        self.query.arguments.extend(args);
        self
    }

    /// Adds a filter predicate (ANDed with any previous filter on this load).
    pub fn filter(mut self, filter: impl Into<Filter>) -> Self {
        let filter = filter.into();
        self.query.filter = Some(match self.query.filter.take() {
            Some(existing) => Filter::and([existing, filter]),
            None => filter,
        });
        self
    }

    pub fn sort(self, field: impl FieldName<R>) -> Self {
        self.sort_by(field, false)
    }

    pub fn sort_desc(self, field: impl FieldName<R>) -> Self {
        self.sort_by(field, true)
    }

    pub fn sort_by(mut self, field: impl FieldName<R>, descending: bool) -> Self {
        self.query.sort.push(Sort {
            field: field.as_field().to_string(),
            descending,
            ..Default::default()
        });
        self
    }

    /// Caps the number of related records returned per parent record.
    pub fn limit(mut self, limit: usize) -> Self {
        self.query.limit = Some(limit);
        self
    }

    /// Skips the first `offset` related records per parent record.
    pub fn offset(mut self, offset: usize) -> Self {
        self.query.offset = Some(offset);
        self
    }

    pub fn calc(mut self, name: impl CalcName<R>) -> Self {
        let calc_name = name.as_calc().to_string();
        if !self.query.calculations.contains(&calc_name) {
            self.query.calculations.push(calc_name);
        }
        self
    }

    pub fn calc_with_args(mut self, name: impl CalcName<R>, args: FieldMap) -> Self {
        let calc_name = name.as_calc().to_string();
        self.query.calculation_args.insert(calc_name.clone(), args);
        if !self.query.calculations.contains(&calc_name) {
            self.query.calculations.push(calc_name);
        }
        self
    }

    pub fn aggregate(mut self, name: impl AggregateName<R>) -> Self {
        let agg_name = name.as_aggregate().to_string();
        if !self.query.aggregates.contains(&agg_name) {
            self.query.aggregates.push(agg_name);
        }
        self
    }

    pub fn load_aggregate(self, name: impl AggregateName<R>) -> Self {
        self.aggregate(name)
    }

    /// Loads a nested relationship with its default query.
    pub fn load_rel(mut self, name: impl RelName<R>) -> Self {
        push_load(
            &mut self.query.loads,
            name.as_rel().to_string(),
            RelatedQuery::default(),
        );
        self
    }

    /// Alias for [`Self::load_rel`].
    pub fn include(self, name: impl RelName<R>) -> Self {
        self.load_rel(name)
    }

    /// Loads a nested relationship shaped by a typed [`Load<Dest>`] builder.
    pub fn load_rel_with<Dest: Resource>(
        mut self,
        rel: Relation<R, Dest>,
        build: impl FnOnce(Load<Dest>) -> Load<Dest>,
    ) -> Self {
        let nested = build(Load::new()).into_related_query();
        push_load(&mut self.query.loads, rel.name().to_string(), nested);
        self
    }

    /// Alias for [`Self::load_rel_with`].
    pub fn include_with<Dest: Resource>(
        self,
        rel: Relation<R, Dest>,
        build: impl FnOnce(Load<Dest>) -> Load<Dest>,
    ) -> Self {
        self.load_rel_with(rel, build)
    }

    /// Merges another [`Load<R>`] plan into this one.
    pub fn merge(mut self, other: Load<R>) -> Self {
        self.query.merge(other.query);
        self
    }

    /// Executes this load plan on a batch of already-fetched records, matching `Ash.load/3`.
    pub async fn load_on<D: DataLayer>(&self, ctx: &Context<D>, records: Vec<R>) -> Result<Vec<R>> {
        load_on(ctx, records, self.clone()).await
    }

    /// Executes this load plan on a single already-fetched record, matching `Ash.load/3`.
    pub async fn load_one<D: DataLayer>(&self, ctx: &Context<D>, record: R) -> Result<R> {
        load_one_on(ctx, record, self.clone()).await
    }
}

/// Query shape bound to its context's immutable execution identity.
///
/// ```compile_fail
/// fn switch<R: ash_core::Resource, D: ash_core::DataLayer>(ctx: &ash_core::Context<D>) {
///     let _ = ash_core::query::<R, D>(ctx).tenant("another-tenant");
/// }
/// ```
///
/// ```compile_fail
/// fn clear<R: ash_core::Resource, D: ash_core::DataLayer>(ctx: &ash_core::Context<D>) {
///     let _ = ash_core::query::<R, D>(ctx).without_tenant();
/// }
/// ```
pub struct Query<'a, R, D> {
    ctx: &'a Context<D>,
    action: Option<String>,
    pub arguments: FieldMap,
    filter: Option<Filter>,
    sort: Vec<Sort>,
    calculations: Vec<String>,
    calculation_args: HashMap<String, FieldMap>,
    aggregates: Vec<String>,
    loads: Vec<(String, RelatedQuery)>,
    limit: Option<usize>,
    offset: Option<usize>,
    lock: Option<crate::ReadLock>,
    distinct_on: Option<crate::DistinctOn>,
    _resource: PhantomData<R>,
}

impl<'a, R, D> Clone for Query<'a, R, D> {
    fn clone(&self) -> Self {
        Self {
            ctx: self.ctx,
            action: self.action.clone(),
            arguments: self.arguments.clone(),
            filter: self.filter.clone(),
            sort: self.sort.clone(),
            calculations: self.calculations.clone(),
            calculation_args: self.calculation_args.clone(),
            aggregates: self.aggregates.clone(),
            loads: self.loads.clone(),
            limit: self.limit,
            offset: self.offset,
            lock: self.lock,
            distinct_on: self.distinct_on.clone(),
            _resource: PhantomData,
        }
    }
}

impl<'a, R: Resource, D: DataLayer> Query<'a, R, D> {
    pub fn action(mut self, name: impl Into<String>) -> Self {
        self.action = Some(name.into());
        self
    }

    /// Set an action argument on this query.
    pub fn argument(mut self, name: impl Into<String>, value: impl Into<Value>) -> Self {
        self.arguments.insert(name.into(), value.into());
        self
    }

    /// Set multiple action arguments on this query.
    pub fn arguments(mut self, args: FieldMap) -> Self {
        self.arguments.extend(args);
        self
    }

    /// Retrieve the current tenant on this query, if set.
    pub fn get_tenant(&self) -> Option<&str> {
        self.ctx.tenant()
    }

    pub fn filter(mut self, filter: impl Into<Filter>) -> Self {
        let filter = filter.into();
        self.filter = Some(match self.filter.take() {
            Some(existing) => Filter::and([existing, filter]),
            None => filter,
        });
        self
    }

    pub fn sort(self, field: impl FieldName<R>) -> Self {
        self.sort_by(field, false)
    }

    pub fn sort_desc(self, field: impl FieldName<R>) -> Self {
        self.sort_by(field, true)
    }

    pub fn sort_by(mut self, field: impl FieldName<R>, descending: bool) -> Self {
        self.sort.push(Sort {
            field: field.as_field().to_string(),
            descending,
            ..Default::default()
        });
        self
    }

    pub fn lock(mut self, lock: crate::ReadLock) -> Self {
        self.lock = Some(lock);
        self
    }

    pub fn for_update(self) -> Self {
        self.lock(crate::ReadLock::ForUpdate)
    }

    pub fn distinct_on(mut self, fields: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.distinct_on = Some(crate::DistinctOn {
            fields: fields.into_iter().map(Into::into).collect(),
            sort: Vec::new(),
        });
        self
    }

    pub fn limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }

    pub fn offset(mut self, offset: usize) -> Self {
        self.offset = Some(offset);
        self
    }

    pub fn calc(mut self, name: impl CalcName<R>) -> Self {
        let calc_name = name.as_calc().to_string();
        if !self.calculations.contains(&calc_name) {
            self.calculations.push(calc_name);
        }
        self
    }

    pub fn calc_with_args(mut self, name: impl CalcName<R>, args: FieldMap) -> Self {
        let calc_name = name.as_calc().to_string();
        self.calculation_args.insert(calc_name.clone(), args);
        if !self.calculations.contains(&calc_name) {
            self.calculations.push(calc_name);
        }
        self
    }

    pub fn aggregate(mut self, name: impl AggregateName<R>) -> Self {
        let agg_name = name.as_aggregate().to_string();
        if !self.aggregates.contains(&agg_name) {
            self.aggregates.push(agg_name);
        }
        self
    }

    pub fn load_aggregate(self, name: impl AggregateName<R>) -> Self {
        self.aggregate(name)
    }

    pub fn load_rel(mut self, name: impl RelName<R>) -> Self {
        push_load(
            &mut self.loads,
            name.as_rel().to_string(),
            RelatedQuery::default(),
        );
        self
    }

    pub fn include(self, name: impl RelName<R>) -> Self {
        self.load_rel(name)
    }

    /// Loads a relationship shaped by a typed [`Load<Dest>`] builder (supporting nested
    /// relationships, filters, sorts, per-parent limits/offsets, calculations, aggregates,
    /// and explicit destination read actions).
    pub fn load_rel_with<Dest: Resource>(
        mut self,
        rel: Relation<R, Dest>,
        build: impl FnOnce(Load<Dest>) -> Load<Dest>,
    ) -> Self {
        let nested = build(Load::new()).into_related_query();
        push_load(&mut self.loads, rel.name().to_string(), nested);
        self
    }

    /// Alias for [`Self::load_rel_with`].
    pub fn include_with<Dest: Resource>(
        self,
        rel: Relation<R, Dest>,
        build: impl FnOnce(Load<Dest>) -> Load<Dest>,
    ) -> Self {
        self.load_rel_with(rel, build)
    }

    /// Applies a reusable [`Load<R>`] plan onto this query.
    pub fn with_load(mut self, plan: Load<R>) -> Self {
        let query = plan.query;
        merge_action_and_args(
            &mut self.action,
            &mut self.arguments,
            query.action,
            query.arguments,
        );
        if let Some(filter) = query.filter {
            self = self.filter(filter);
        }
        merge_sorts(&mut self.sort, query.sort);
        if let Some(limit) = query.limit {
            self.limit = Some(limit);
        }
        if let Some(offset) = query.offset {
            self.offset = Some(offset);
        }
        for calc in query.calculations {
            if !self.calculations.contains(&calc) {
                self.calculations.push(calc);
            }
        }
        self.calculation_args.extend(query.calculation_args);
        for agg in query.aggregates {
            if !self.aggregates.contains(&agg) {
                self.aggregates.push(agg);
            }
        }
        for (name, nested) in query.loads {
            push_load(&mut self.loads, name, nested);
        }
        self
    }

    /// This query as its read action runs it; see [`scope_read`].
    fn scoped(
        &self,
        action: &crate::action::ActionDef,
        query: CompiledQuery,
    ) -> Result<CompiledQuery> {
        let tenant = self.ctx.tenant().map(str::to_owned);
        let mut query = query;
        query.lock = self.lock;
        query.distinct_on = self.distinct_on.clone();
        query.context = self.ctx.metadata().clone();
        scope_read(
            &R::DEF,
            action,
            self.ctx.authorization_actor(),
            &self.arguments,
            CompiledQuery { tenant, ..query },
        )
    }

    pub async fn load(self) -> Result<Vec<R>> {
        self.load_with_keysets(None)
            .await
            .map(|(records, _)| records)
    }

    async fn load_with_keysets(
        self,
        keyset_sort: Option<&[Sort]>,
    ) -> Result<(Vec<R>, Vec<String>)> {
        let action = read_action(&R::DEF, self.action.as_deref())?;
        let this = self;

        for name in &this.calculations {
            if R::DEF.calculation(name).is_none() {
                return Err(Error::Invalid(format!(
                    "unknown calculation `{name}` on {}",
                    R::DEF.name
                )));
            }
        }

        for name in &this.aggregates {
            if R::DEF.aggregate(name).is_none() {
                return Err(Error::Invalid(format!(
                    "unknown aggregate `{name}` on {}",
                    R::DEF.name
                )));
            }
        }

        for (rel_name, rel_query) in &this.loads {
            validate_related_query_rel(&R::DEF, rel_name, rel_query, 1)?;
        }

        // The calculations and aggregates the field policies check load too, so the
        // policies see them, and go once they've decided.
        let mut calculations = this.calculations.clone();
        let mut aggregates = this.aggregates.clone();
        let mut operands = Vec::new();
        for field in crate::policy::field_policy_fields(&R::DEF) {
            let list = if R::DEF.calculation(field).is_some() {
                &mut calculations
            } else if R::DEF.aggregate(field).is_some() {
                &mut aggregates
            } else {
                continue;
            };
            if !list.iter().any(|name| name == field) {
                list.push(field.to_string());
                operands.push(field);
            }
        }
        let query = this.scoped(
            action,
            CompiledQuery {
                filter: this.filter.clone(),
                sort: this.sort.clone(),
                // A typed record holds every attribute.
                select: None,
                actor: None,
                tenant: None,
                calculations,
                calculation_args: this.calculation_args.clone(),
                aggregates,
                limit: this.limit,
                offset: this.offset,
                lock: this.lock,
                distinct_on: this.distinct_on.clone(),
                context: this.ctx.metadata().clone(),
            },
        )?;
        let mut rows = this
            .ctx
            .raw_data()
            .run_query(&crate::QueryPlan::new(this.ctx, &R::DEF, &query))
            .await?;
        super::read::after_read(action, &this.arguments, &mut rows)?;

        let presenter = this.ctx.presenter(&R::DEF)?;
        let mut row_related: Vec<Vec<(String, Vec<LoadedRow>)>> = vec![Vec::new(); rows.len()];
        let mut precomputed_hidden: Option<Vec<HashSet<String>>> = None;
        if !this.loads.is_empty() && !rows.is_empty() {
            let check_rel_policies = this
                .loads
                .iter()
                .any(|(rel_name, _)| presenter.has_field_policy(rel_name));
            if check_rel_policies {
                let hidden = rows
                    .iter()
                    .map(|row| presenter.hidden_fields_for(row))
                    .collect::<Result<Vec<_>>>()?;
                precomputed_hidden = Some(hidden);
            }
            let rows_ref: &[FieldMap] = &rows;
            let hidden_ref: Option<&[HashSet<String>]> = precomputed_hidden.as_deref();
            let loaded_rels =
                try_join_all(this.loads.iter().map(|(rel_name, rel_query)| async move {
                    let sources: Vec<Option<&FieldMap>> = match hidden_ref {
                        None => rows_ref.iter().map(Some).collect(),
                        Some(hidden_rows) => rows_ref
                            .iter()
                            .zip(hidden_rows)
                            .map(|(row, hidden)| {
                                (!hidden.contains(rel_name.as_str())).then_some(row)
                            })
                            .collect(),
                    };
                    let groups = load_related_loaded_unchecked(
                        this.ctx,
                        &R::DEF,
                        rel_name,
                        &sources,
                        rel_query,
                    )
                    .await?;
                    Ok::<_, Error>((rel_name.clone(), groups))
                }))
                .await?;

            for (rel_name, groups) in loaded_rels {
                for (slot, children) in row_related.iter_mut().zip(groups) {
                    slot.push((rel_name.clone(), children));
                }
            }
        }
        let mut records = Vec::with_capacity(rows.len());
        let mut keysets = Vec::new();
        match precomputed_hidden {
            Some(hidden_rows) => {
                for ((row, related), hidden) in rows.into_iter().zip(row_related).zip(hidden_rows) {
                    if let Some(sort) = keyset_sort {
                        keysets.push(this.ctx.seal_keyset_with_distinct(
                            &R::DEF,
                            action.name,
                            sort,
                            query.distinct_on.as_ref(),
                            &row,
                        )?);
                    }
                    let mut fields = presenter.present_fields_with_hidden(row.into(), hidden)?;
                    for operand in &operands {
                        fields.remove(*operand);
                    }
                    records.push(R::from_loaded(LoadedRow { fields, related })?);
                }
            }
            None => {
                for (row, related) in rows.into_iter().zip(row_related) {
                    if let Some(sort) = keyset_sort {
                        keysets.push(this.ctx.seal_keyset_with_distinct(
                            &R::DEF,
                            action.name,
                            sort,
                            query.distinct_on.as_ref(),
                            &row,
                        )?);
                    }
                    let mut fields = presenter.present_fields(row.into())?;
                    for operand in &operands {
                        fields.remove(*operand);
                    }
                    records.push(R::from_loaded(LoadedRow { fields, related })?);
                }
            }
        }
        Ok((records, keysets))
    }

    pub async fn all(self) -> Result<Vec<R>> {
        self.load().await
    }

    pub async fn first(self) -> Result<Option<R>> {
        let mut rows = self.limit(1).load().await?;
        Ok(rows.pop())
    }

    pub async fn one(self) -> Result<R> {
        let mut rows = self.limit(2).load().await?;
        match rows.len() {
            0 => Err(Error::NotFound),
            1 => Ok(rows.remove(0)),
            n => Err(Error::TooMany(n)),
        }
    }

    pub async fn count(self) -> Result<usize> {
        let action = read_action(&R::DEF, self.action.as_deref())?;
        let mut query = self.scoped(
            action,
            CompiledQuery {
                filter: self.filter.clone(),
                sort: self.sort.clone(),
                calculation_args: self.calculation_args.clone(),
                ..CompiledQuery::default()
            },
        )?;
        // Count every matching record, whatever page the action would return.
        query.limit = None;
        query.offset = None;
        query.sort.clear();
        self.ctx
            .raw_data()
            .count(&crate::CountPlan::new(self.ctx, &R::DEF, &query))
            .await
    }

    pub async fn page_offset(
        mut self,
        limit: usize,
        offset: usize,
        count_total: bool,
    ) -> Result<Page<R>> {
        let count_query = count_total.then(|| {
            let mut count = self.clone();
            count.lock = None;
            count
        });

        self.limit = Some(limit + 1);
        self.offset = Some(offset);
        // The count is read alongside the page, as Ash reads a page's count. In a
        // transaction, its one connection takes them in turn.
        let counting = async {
            match count_query {
                Some(query) => query.count().await.map(Some),
                None => Ok(None),
            }
        };
        let (total_count, mut results) =
            futures_util::future::try_join(counting, self.load()).await?;
        let has_more = results.len() > limit;
        if has_more {
            results.truncate(limit);
        }

        let after = results.last().map(|r| r.pk().to_string());
        let before = results.first().map(|r| r.pk().to_string());

        Ok(Page {
            results,
            has_more,
            limit,
            offset: Some(offset),
            total_count,
            after,
            before,
        })
    }

    pub async fn page_keyset(
        mut self,
        limit: usize,
        after: Option<&str>,
        before: Option<&str>,
    ) -> Result<Page<R>> {
        let action = read_action(&R::DEF, self.action.as_deref())?;
        let scoped = self.scoped(
            action,
            CompiledQuery {
                sort: self.sort.clone(),
                ..Default::default()
            },
        )?;
        self.distinct_on = scoped.distinct_on;
        self.sort = keyset_sort(&R::DEF, scoped.sort);
        // Each record's keyset holds the values it sorts by: an aggregate or calculation
        // sorted by loads with it.
        for sort in &self.sort {
            if R::DEF.aggregate(&sort.field).is_some() && !self.aggregates.contains(&sort.field) {
                self.aggregates.push(sort.field.clone());
            } else if R::DEF.calculation(&sort.field).is_some()
                && !self.calculations.contains(&sort.field)
            {
                self.calculations.push(sort.field.clone());
            }
        }

        let is_before = before.is_some() && after.is_none();
        let target_cursor_str = if is_before { before } else { after };

        if let Some(token) = target_cursor_str {
            let filter = self.ctx.keyset_filter_with_distinct(
                &R::DEF,
                action.name,
                &self.sort,
                self.distinct_on.as_ref(),
                token,
                !is_before,
            )?;
            self = self.filter(filter);
        }

        let effective_sort = self.sort.clone();

        if is_before {
            for s in &mut self.sort {
                *s = s.reversed();
            }
        }

        self.limit = Some(limit + 1);
        let (mut results, mut keysets) = self.load_with_keysets(Some(&effective_sort)).await?;
        let has_more = results.len() > limit;
        results.truncate(limit);
        keysets.truncate(limit);
        if is_before {
            results.reverse();
            keysets.reverse();
        }
        let after_cursor = keysets.last().cloned();
        let before_cursor = keysets.first().cloned();

        Ok(Page {
            results,
            has_more,
            limit,
            offset: None,
            total_count: None,
            after: after_cursor,
            before: before_cursor,
        })
    }

    /// Batch destroys all records matching this query.
    pub async fn bulk_destroy(
        self,
        action: &'static str,
        opts: crate::bulk::BulkDestroyOptions,
    ) -> Result<crate::bulk::BulkResult<R>>
    where
        D: crate::data_layer::TransactionSupport + 'static,
    {
        let records = self.clone().load().await?;
        let ids: Vec<Value> = records.iter().map(Resource::pk).collect();
        crate::bulk::bulk_destroy::<R, D, Value>(self.ctx, action, &ids, opts).await
    }

    /// Chunked streaming over offset-based pagination for large datasets.
    pub async fn chunked<F, Fut>(self, chunk_size: usize, mut handler: F) -> Result<usize>
    where
        F: FnMut(Vec<R>) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        if chunk_size == 0 {
            return Err(Error::Invalid("chunk_size must be greater than 0".into()));
        }
        let mut offset = 0;
        let mut total = 0;

        loop {
            let page = self.clone().page_offset(chunk_size, offset, false).await?;

            let count = page.results.len();
            if count == 0 {
                break;
            }

            total += count;
            offset += count;
            let has_more = page.has_more;

            handler(page.results).await?;

            if !has_more {
                break;
            }
        }

        Ok(total)
    }

    /// Keyset-based chunking for high-performance iteration over ordered large datasets.
    pub async fn chunked_keyset<F, Fut>(self, chunk_size: usize, mut handler: F) -> Result<usize>
    where
        F: FnMut(Vec<R>) -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        if chunk_size == 0 {
            return Err(Error::Invalid("chunk_size must be greater than 0".into()));
        }
        let mut total = 0;
        let mut after_cursor: Option<String> = None;

        loop {
            let page = self
                .clone()
                .page_keyset(chunk_size, after_cursor.as_deref(), None)
                .await?;

            let count = page.results.len();
            if count == 0 {
                break;
            }

            total += count;
            after_cursor = page.after;
            let has_more = page.has_more;

            handler(page.results).await?;

            if !has_more || after_cursor.is_none() {
                break;
            }
        }

        Ok(total)
    }
}

pub fn query<R: Resource, D: DataLayer>(ctx: &Context<D>) -> Query<'_, R, D> {
    Query {
        ctx,
        action: None,
        arguments: FieldMap::new(),
        filter: None,
        sort: Vec::new(),
        calculations: Vec::new(),
        calculation_args: HashMap::new(),
        aggregates: Vec::new(),
        loads: Vec::new(),
        limit: None,
        offset: None,
        lock: None,
        distinct_on: None,
        _resource: PhantomData,
    }
}

/// Loads calculations, aggregates, and nested relationships onto already-fetched records,
/// matching Elixir Ash's `Ash.load/3`.
///
/// - Root `filter`, `sort`, `limit`, and `offset` clauses on `plan` are rejected with
///   [`Error::Invalid`]: apply query shaping to nested relationship loads or use
///   [`Query::with_load`].
/// - When `plan` only loads relationships (with no explicit root `action`/`arguments`,
///   and no field policy hiding a required source key or relationship field on `R`), no
///   root query is issued — only one batched query per relationship level.
/// - When `plan` loads calculations or aggregates on `R`, specifies a root `action` or
///   `arguments`, or must recover a field-policy hidden foreign key / evaluate a
///   relationship field policy, `R` is re-read once by primary key through `plan`'s read
///   action with `limit`, `offset`, and `sort` cleared (matching Ash's `reselect_and_load`),
///   applying read policies, filter preparations, `after_action` hooks, tenancy, and
///   field-policy redaction. Newly computed values are merged into the caller's records in
///   their original order, preserving already-loaded relationships.
/// - Records missing from the re-select (e.g., deleted between the initial read and
///   `load_on`, or excluded by the re-select action's read policies) are left untouched,
///   matching Ash's `reselect_and_load`, and no related rows are loaded for them.
pub async fn load_on<R: Resource, D: DataLayer>(
    ctx: &Context<D>,
    mut records: Vec<R>,
    plan: Load<R>,
) -> Result<Vec<R>> {
    let query = plan.into_related_query();
    if query.filter.is_some()
        || !query.sort.is_empty()
        || query.limit.is_some()
        || query.offset.is_some()
    {
        return Err(Error::Invalid(format!(
            "load_on on `{}` does not accept root filter, sort, limit, or offset; apply them to nested relationship loads or use `Query::with_load`",
            R::DEF.name
        )));
    }
    validate_related_query(&R::DEF, &query, 0)?;

    if records.is_empty()
        || (query.calculations.is_empty() && query.aggregates.is_empty() && query.loads.is_empty())
    {
        return Ok(records);
    }

    let need_derived = !query.calculations.is_empty() || !query.aggregates.is_empty();
    let need_reselect_for_rel = !query.loads.is_empty()
        && query.loads.iter().any(|(rel_name, _)| {
            let rel_policy = R::DEF
                .field_policies
                .iter()
                .any(|fp| fp.field == rel_name.as_str());
            let hidden_source_col = R::DEF.relationship(rel_name).is_some_and(|rel| {
                rel.source_columns().iter().any(|col| {
                    R::DEF.sensitive_attribute(col)
                        || R::DEF.field_policies.iter().any(|fp| fp.field == *col)
                })
            });
            rel_policy || hidden_source_col
        });
    let need_reselect = need_derived
        || need_reselect_for_rel
        || query.action.is_some()
        || !query.arguments.is_empty();

    let by_pk: BTreeMap<Vec<Value>, FieldMap>;
    let record_pks: Vec<Vec<Value>>;
    let direct_fields: Vec<FieldMap>;
    let present_in_reselect: Vec<bool>;
    let mut precomputed_hidden: Option<Vec<Option<HashSet<String>>>> = None;

    if need_reselect {
        let pk_cols: Vec<&'static str> = R::DEF
            .attributes
            .iter()
            .filter(|attr| attr.primary_key)
            .map(|attr| attr.name)
            .collect();
        if pk_cols.is_empty() {
            return Err(Error::NoPrimaryKey(R::DEF.name));
        }
        record_pks = records
            .iter()
            .map(|record| {
                if pk_cols.len() == 1 {
                    vec![record.pk()]
                } else {
                    let fields = record.to_fields();
                    pk_cols
                        .iter()
                        .map(|col| fields.get(*col).cloned().unwrap_or(Value::Null))
                        .collect()
                }
            })
            .collect();
        let unique_pks: Vec<Vec<Value>> = record_pks
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let pk_filter = if pk_cols.len() == 1 {
            Filter::in_list(
                pk_cols[0],
                unique_pks.into_iter().filter_map(|mut tuple| tuple.pop()),
            )
        } else {
            Filter::or(unique_pks.into_iter().map(|tuple| {
                Filter::and(
                    pk_cols
                        .iter()
                        .zip(tuple)
                        .map(|(col, val)| Filter::eq(*col, val)),
                )
            }))
        };

        let action = read_action(&R::DEF, query.action.as_deref())?;
        let arguments = &query.arguments;

        let mut calculations = query.calculations.clone();
        let mut aggregates = query.aggregates.clone();
        let mut operands = Vec::new();
        for field in crate::policy::field_policy_fields(&R::DEF) {
            let list = if R::DEF.calculation(field).is_some() {
                &mut calculations
            } else if R::DEF.aggregate(field).is_some() {
                &mut aggregates
            } else {
                continue;
            };
            if !list.iter().any(|name| name == field) {
                list.push(field.to_string());
                operands.push(field);
            }
        }

        let mut scoped = scope_read(
            &R::DEF,
            action,
            ctx.authorization_actor(),
            arguments,
            CompiledQuery {
                filter: Some(pk_filter),
                select: None,
                calculations,
                calculation_args: query.calculation_args.clone(),
                aggregates,
                tenant: ctx.tenant().map(str::to_owned),
                context: ctx.metadata().clone(),
                ..CompiledQuery::default()
            },
        )?;
        // Match Ash's `reselect_and_load`: PK re-select never drops records due to the
        // read action's default limit, offset, or sort preparations.
        scoped.limit = None;
        scoped.offset = None;
        scoped.sort.clear();

        let mut reloaded = ctx
            .raw_data()
            .run_query(&crate::QueryPlan::new(ctx, &R::DEF, &scoped))
            .await?;
        super::read::after_read(action, arguments, &mut reloaded)?;

        by_pk = reloaded
            .into_iter()
            .map(|row| {
                let key = pk_cols
                    .iter()
                    .map(|col| row.get(*col).cloned().unwrap_or(Value::Null))
                    .collect();
                (key, row)
            })
            .collect();
        direct_fields = Vec::new();

        let presenter = ctx.presenter(&R::DEF)?;
        let check_rel_policies = query
            .loads
            .iter()
            .any(|(rel_name, _)| presenter.has_field_policy(rel_name));
        let mut hidden_rows = check_rel_policies.then(|| Vec::with_capacity(records.len()));
        let mut present = Vec::with_capacity(records.len());

        for (record, pk) in records.iter_mut().zip(&record_pks) {
            if let Some(raw_row) = by_pk.get(pk) {
                present.push(true);
                let hidden = if check_rel_policies {
                    Some(presenter.hidden_fields_for(raw_row)?)
                } else {
                    None
                };
                if need_derived {
                    let mut presented = match &hidden {
                        Some(h) => presenter
                            .present_fields_with_hidden(raw_row.clone().into(), h.clone())?,
                        None => presenter.present_fields(raw_row.clone().into())?,
                    };
                    for operand in &operands {
                        presented.remove(*operand);
                    }
                    let mut derived = FieldMap::new();
                    for name in query.calculations.iter().chain(&query.aggregates) {
                        derived.insert(name.clone(), presented.remove(name).unwrap_or(Value::Null));
                    }
                    record.merge_loaded_fields(&derived)?;
                }
                if let Some(rows) = &mut hidden_rows {
                    rows.push(hidden);
                }
            } else {
                // Record was deleted or excluded by the re-select policy/filter:
                // leave existing fields and relationships untouched (matching Ash).
                present.push(false);
                if let Some(rows) = &mut hidden_rows {
                    rows.push(None);
                }
            }
        }
        present_in_reselect = present;
        precomputed_hidden = hidden_rows;
    } else {
        by_pk = BTreeMap::new();
        record_pks = Vec::new();
        direct_fields = records.iter().map(Resource::to_fields).collect();
        present_in_reselect = vec![true; records.len()];
    }

    if !query.loads.is_empty() {
        let base_sources: Vec<Option<&FieldMap>> = if need_reselect {
            record_pks.iter().map(|pk| by_pk.get(pk)).collect()
        } else {
            direct_fields.iter().map(Some).collect()
        };
        let base_ref: &[Option<&FieldMap>] = &base_sources;
        let hidden_ref: Option<&[Option<HashSet<String>>]> = precomputed_hidden.as_deref();
        let loaded_rels =
            try_join_all(query.loads.iter().map(|(rel_name, rel_query)| async move {
                let rel_sources: Vec<Option<&FieldMap>> = match hidden_ref {
                    None => base_ref.to_vec(),
                    Some(hidden_rows) => base_ref
                        .iter()
                        .zip(hidden_rows)
                        .map(|(&row, hidden)| {
                            let forbidden = hidden
                                .as_ref()
                                .is_some_and(|h| h.contains(rel_name.as_str()));
                            if forbidden { None } else { row }
                        })
                        .collect(),
                };
                let groups =
                    load_related_loaded_unchecked(ctx, &R::DEF, rel_name, &rel_sources, rel_query)
                        .await?;
                Ok::<_, Error>((rel_name.clone(), groups))
            }))
            .await?;

        for (rel_name, groups) in loaded_rels {
            for ((record, children), &present) in
                records.iter_mut().zip(groups).zip(&present_in_reselect)
            {
                if present {
                    record.attach(&rel_name, children)?;
                }
            }
        }
    }

    Ok(records)
}

/// Loads calculations, aggregates, and nested relationships onto a single already-fetched
/// record, matching `Ash.load/3` on a single struct.
pub async fn load_one_on<R: Resource, D: DataLayer>(
    ctx: &Context<D>,
    record: R,
    plan: Load<R>,
) -> Result<R> {
    let mut loaded = load_on(ctx, vec![record], plan).await?;
    Ok(loaded.remove(0))
}
