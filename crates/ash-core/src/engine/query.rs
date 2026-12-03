use std::future::Future;
use std::marker::PhantomData;

use crate::context::Context;
use crate::data_layer::{CompiledQuery, DataLayer, Sort};
use crate::error::{Error, Result};
use crate::filter::Filter;
use crate::keys::{AggregateName, CalcName, FieldName, RelName};
use crate::pipeline::read_action;
use crate::resource::Resource;
use crate::value::{FieldMap, Value};

use super::pagination::{Page, keyset_sort};
use super::read::scope_read;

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
    action: Option<&'static str>,
    pub arguments: FieldMap,
    filter: Option<Filter>,
    sort: Vec<Sort>,
    calculations: Vec<String>,
    calculation_args: std::collections::HashMap<String, FieldMap>,
    aggregates: Vec<String>,
    loads: Vec<String>,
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
            action: self.action,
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
    pub fn action(mut self, name: &'static str) -> Self {
        self.action = Some(name);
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
        self.calculations.push(name.as_calc().to_string());
        self
    }

    pub fn calc_with_args(mut self, name: impl CalcName<R>, args: FieldMap) -> Self {
        let calc_name = name.as_calc().to_string();
        self.calculation_args.insert(calc_name.clone(), args);
        self.calculations.push(calc_name);
        self
    }

    pub fn aggregate(mut self, name: impl AggregateName<R>) -> Self {
        self.aggregates.push(name.as_aggregate().to_string());
        self
    }

    pub fn load_aggregate(self, name: impl AggregateName<R>) -> Self {
        self.aggregate(name)
    }

    pub fn load_rel(mut self, name: impl RelName<R>) -> Self {
        self.loads.push(name.as_rel().to_string());
        self
    }

    pub fn include(self, name: impl RelName<R>) -> Self {
        self.load_rel(name)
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
        let action = read_action(&R::DEF, self.action)?;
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

        for name in &this.loads {
            let rel = R::DEF
                .relationship(name)
                .ok_or_else(|| Error::Invalid(format!("unknown relationship `{name}`")))?;
            let groups = super::relations::load_related_raw(
                this.ctx,
                &R::DEF,
                name,
                &rows,
                &super::relations::RelatedQuery::default(),
            )
            .await?;
            for (row, related) in rows.iter_mut().zip(groups) {
                let values: Vec<Value> = related.into_iter().map(Value::Map).collect();
                let value =
                    if matches!(rel.kind, crate::RelKind::BelongsTo | crate::RelKind::HasOne) {
                        values.into_iter().next().unwrap_or(Value::Null)
                    } else {
                        Value::Array(values)
                    };
                row.insert(name.clone(), value);
            }
        }
        let presenter = this.ctx.presenter(&R::DEF)?;
        let mut records = Vec::with_capacity(rows.len());
        let mut keysets = Vec::new();
        for row in rows {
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
            let mut record = R::from_fields(&fields)?;
            for name in &this.loads {
                let related = match fields.get(name) {
                    Some(Value::Map(fields)) => vec![fields.clone()],
                    Some(Value::Array(values)) => {
                        values.iter().filter_map(Value::as_map).cloned().collect()
                    }
                    _ => Vec::new(),
                };
                record.attach(name, related)?;
            }
            records.push(record);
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
        let action = read_action(&R::DEF, self.action)?;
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
        let action = read_action(&R::DEF, self.action)?;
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
        calculation_args: std::collections::HashMap::new(),
        aggregates: Vec::new(),
        loads: Vec::new(),
        limit: None,
        offset: None,
        lock: None,
        distinct_on: None,
        _resource: PhantomData,
    }
}
