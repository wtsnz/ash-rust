mod trusted;

use ash_core::{
    AggregateDef, AggregateKind, AtomicCondition, AtomicUpdate, AttrType, BinaryOp, BuiltinFn,
    CalculationDef, CalculationSource, CompiledQuery, Error, Expr, ExprRef, ExprSource, FieldMap,
    Filter, IdentityDef, KeysetCursor, PlanNode, RelKind, ResourceDef, Result, Sort, TemplateEnv,
    UnaryOp, Value,
};

fn unwrap_cast(mut expr: &Expr) -> &Expr {
    while let Expr::Cast { expr: inner, .. } = expr {
        expr = inner;
    }
    expr
}

use crate::dialect::{AggregateStrategy, SqlDialect, TextMatch};
use crate::param::SqlParam;

/// Whether a compiled SQL expression appears in value position (SELECT/SET/argument)
/// or boolean predicate position (WHERE/AND/OR/CASE WHEN/FILTER).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SqlPosition {
    Value,
    Predicate,
}

/// A parameterized SQL statement and its bound parameter values.
#[derive(Clone, Debug, PartialEq)]
pub struct CompiledSql {
    pub sql: String,
    pub params: Vec<SqlParam>,
}

impl CompiledSql {
    pub fn new(sql: String, params: Vec<SqlParam>) -> Self {
        Self { sql, params }
    }

    pub fn sql(&self) -> &str {
        &self.sql
    }
}

/// Validates that an identifier contains only ASCII alphanumeric characters or underscores,
/// and returns it quoted according to the dialect.
pub fn ident<D: SqlDialect>(dialect: &D, name: &str) -> Result<String> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(Error::Invalid(format!("invalid identifier `{name}`")));
    }
    Ok(dialect.quote_identifier(name))
}

/// `dest_alias.dest_col = outer_alias.source_col`, AND-ed when the relationship is composite.
fn relationship_equalities<D: SqlDialect>(
    dialect: &D,
    dest_alias: &str,
    dest: &ResourceDef,
    outer_alias: &str,
    outer: &ResourceDef,
    rel: &ash_core::RelationshipDef,
) -> Result<String> {
    let source_cols = rel.source_columns();
    let dest_cols = rel.destination_columns();
    if source_cols.len() != dest_cols.len() {
        return Err(Error::Invalid(format!(
            "relationship `{}` has {} source columns and {} destination columns",
            rel.name,
            source_cols.len(),
            dest_cols.len()
        )));
    }
    let mut parts = Vec::new();
    for (source_col, dest_col) in source_cols.iter().zip(dest_cols.iter()) {
        let dest_sql = column(dialect, dest, dest_col)?;
        let outer_sql = column(dialect, outer, source_col)?;
        parts.push(format!(
            "{dest_alias}.{dest_sql} = {outer_alias}.{outer_sql}"
        ));
    }
    Ok(parts.join(" AND "))
}

/// Validates that a column exists on the resource and returns its quoted identifier.
pub fn column<D: SqlDialect>(dialect: &D, resource: &ResourceDef, field: &str) -> Result<String> {
    if resource.attribute(field).is_none()
        && resource.calculation(field).is_none()
        && resource.aggregate(field).is_none()
    {
        return Err(Error::Invalid(format!(
            "unknown field `{field}` on {}",
            resource.name
        )));
    }
    ident(dialect, field)
}

/// Query and expression compiler transforming Ash DSL queries into dialect-specific SQL.
pub struct QueryCompiler<'a, D: SqlDialect> {
    pub dialect: &'a D,
    param_counter: usize,
    /// Numbers subquery aliases. Kept apart from `param_counter` so Postgres
    /// placeholders stay consecutive.
    alias_counter: usize,
    pub params: Vec<SqlParam>,
    /// A bound value that cannot be sent, reported when the filter finishes compiling.
    invalid_param: Option<Error>,
    pub current_calc_args: Option<FieldMap>,
    /// Argument values for each calculation the query names, for wherever it appears.
    calc_args: std::collections::HashMap<String, FieldMap>,
    /// Resources whose primary-read filters are being compiled. A read filter that leads
    /// back to its own resource is not applied again inside itself, which would recurse.
    /// The query's tenant, which also limits the rows read through relationships.
    tenant: Option<String>,
    /// The query's actor, whose read policies limit the related rows aggregates count.
    actor: Option<ash_core::Actor>,
    /// The query's request context metadata (`^context(...)`).
    context: FieldMap,
    /// The alias a calculation's fields are qualified with, inside a subquery that names
    /// its table so.
    expr_scope: Option<String>,
    /// Ties a read to the key it's run for, inside a lateral join (see
    /// [`compile_select_per_key`](Self::compile_select_per_key)).
    per_key: Option<String>,
    project_values: bool,
    force_inline_aggregates: bool,
    calc_stack: Vec<&'static str>,
}

impl<'a, D: SqlDialect> QueryCompiler<'a, D> {
    pub fn new(dialect: &'a D) -> Self {
        Self {
            dialect,
            param_counter: 0,
            alias_counter: 0,
            params: Vec::new(),
            invalid_param: None,
            current_calc_args: None,
            calc_args: std::collections::HashMap::new(),
            tenant: None,
            actor: None,
            context: FieldMap::new(),
            expr_scope: None,
            per_key: None,
            project_values: false,
            force_inline_aggregates: false,
            calc_stack: Vec::new(),
        }
    }

    /// Compiles `calc` with the query's arguments for it, in a SELECT list or a filter.
    fn compile_calculation(
        &mut self,
        resource: &ResourceDef,
        calc: &CalculationDef,
    ) -> Result<String> {
        calc.validate_dependencies(resource)?;
        if self.calc_stack.contains(&calc.name) {
            return Err(Error::Invalid(format!(
                "cyclic calculation reference `{}` on {}",
                calc.name, resource.name
            )));
        }
        let src = match calc.source {
            CalculationSource::Expr(src) => src,
            CalculationSource::Custom(_) => {
                return Err(Error::Invalid(
                    "custom code calculations cannot be directly compiled into SQL".into(),
                ));
            }
        };
        let raw = src.get();
        ash_core::check_literal_null_eq(&raw.expr)?;
        let args = self.calc_args.get(calc.name).cloned();
        let mut env = TemplateEnv::empty()
            .with_actor(self.actor.as_ref())
            .with_tenant(self.tenant.as_deref())
            .with_context(&self.context)
            .with_argument_defs(calc.arguments);
        if let Some(ref args_map) = args {
            env = env.with_arguments(args_map);
        }
        let resolved = src.resolve(&env)?;
        let outer_args = std::mem::replace(&mut self.current_calc_args, args);
        self.calc_stack.push(calc.name);
        let scope = self.expr_scope.clone();
        let compiled = self.compile_expr_scoped(
            resource,
            &resolved,
            scope.as_deref(),
            Some(calc.ty),
            SqlPosition::Value,
        );
        self.calc_stack.pop();
        self.current_calc_args = outer_args;
        compiled
    }

    fn select_calculation(
        &mut self,
        resource: &ResourceDef,
        calc: &CalculationDef,
        query: &CompiledQuery,
    ) -> Result<String> {
        let outer = std::mem::replace(
            &mut self.project_values,
            !query.needs_trusted_value(calc.name),
        );
        let compiled = self.compile_operand(resource, calc.name);
        self.project_values = outer;
        compiled
    }

    /// The compiler with `tenant` set, for a write. Reads take the query's tenant.
    pub fn with_tenant(mut self, tenant: Option<&str>) -> Self {
        self.tenant = tenant.map(str::to_string);
        self
    }

    /// ` AND <tenant attribute> = <tenant>` for a write to a resource with attribute
    /// multitenancy, as Ash filters every update and destroy to the tenant's rows: a
    /// record from another tenant isn't there to write. `qualifier` names the table.
    fn tenant_condition(
        &mut self,
        resource: &ResourceDef,
        qualifier: Option<&str>,
    ) -> Result<String> {
        let Some(filter) = resource.tenant_filter(self.tenant.as_deref()) else {
            return Ok(String::new());
        };
        let condition = self.compile_filter_scoped(resource, &filter, qualifier)?;
        Ok(format!(" AND {condition}"))
    }

    /// `resource`'s table as this statement reaches it: in the tenant's schema for a
    /// context-tenant resource, as AshPostgres prefixes it, or unqualified. Every table a
    /// statement touches goes through here, subqueries included, so none reads the wrong
    /// tenant's rows.
    fn table(&self, resource: &ResourceDef) -> Result<String> {
        let table = ident(self.dialect, resource.table_name())?;
        let schema_tenant = match (resource.multitenancy, self.tenant.as_deref()) {
            (Some(mt), Some(tenant)) if mt.strategy == ash_core::MultitenancyStrategy::Context => {
                tenant
            }
            _ => return Ok(table),
        };
        let schema = ident(self.dialect, schema_tenant)?;
        self.dialect.qualify_table(&schema, &table).ok_or_else(|| {
            Error::Invalid(format!(
                "{} has no schemas to keep the tenants of `{}` apart; use attribute \
                 multitenancy",
                self.dialect.name(),
                resource.name
            ))
        })
    }

    /// Pushes a bound parameter and returns the dialect placeholder (e.g. `?` or `$1`).
    pub fn push_param(&mut self, val: Value) -> String {
        self.param_counter += 1;
        self.params.push(SqlParam::new(val));
        self.dialect.placeholder(self.param_counter)
    }

    fn bind_typed(&mut self, ty: AttrType, val: Value) -> String {
        self.param_counter += 1;
        let placeholder = self.dialect.placeholder(self.param_counter);
        // Stored values are canonical, so compare against the canonical spelling too.
        let val = match &val {
            Value::String(raw) => ash_core::canonical_text(ty, raw).map_or(val, Value::String),
            _ => val,
        };
        if ty == AttrType::Binary {
            if let Value::String(encoded) = &val
                && let Err(err) = ash_core::Binary::parse(encoded)
            {
                self.invalid_param.get_or_insert(err);
            }
            self.params.push(SqlParam::binary(val));
        } else {
            self.params.push(SqlParam::typed(val, ty));
        }
        self.dialect.cast_param(ty, &placeholder)
    }

    /// Pushes a bound list parameter and returns the dialect placeholder.
    pub fn push_list_param(&mut self, vals: Vec<Value>) -> String {
        self.param_counter += 1;
        self.params.push(SqlParam::list(vals));
        self.dialect.placeholder(self.param_counter)
    }

    pub fn compile_operand(&mut self, resource: &ResourceDef, field: &str) -> Result<String> {
        self.compile_operand_scoped(resource, field, None)
    }

    pub fn compile_operand_scoped(
        &mut self,
        resource: &ResourceDef,
        field: &str,
        scope_alias: Option<&str>,
    ) -> Result<String> {
        if let Some(calc) = resource.calculation(field) {
            self.project_operand_with(resource, field, scope_alias, |compiler| {
                // Its fields are the scoped table's, as a filter's are.
                let outer =
                    std::mem::replace(&mut compiler.expr_scope, scope_alias.map(str::to_string));
                let compiled = compiler.compile_calculation(resource, calc);
                compiler.expr_scope = outer;
                compiled
            })
        } else if let Some(agg) = resource.aggregate(field) {
            // An aggregate is its subquery wherever a filter, sort or keyset refers to it,
            // as AshPostgres writes it: there's no column of that name to refer to.
            let source = match scope_alias {
                Some(alias) => alias.to_string(),
                None => ident(self.dialect, resource.table_name())?,
            };
            self.project_operand_with(resource, field, scope_alias, |compiler| {
                compiler.compile_aggregate_from(resource, agg, &source)
            })
        } else {
            let col = column(self.dialect, resource, field)?;
            if let Some(alias) = scope_alias {
                Ok(format!("{alias}.{col}"))
            } else {
                Ok(col)
            }
        }
    }

    fn field_type(resource: &ResourceDef, field: &str) -> Option<AttrType> {
        resource
            .attribute(field)
            .map(|attr| attr.ty)
            .or_else(|| resource.aggregate(field).map(|agg| agg.ty))
            .or_else(|| resource.calculation(field).map(|calc| calc.ty))
    }

    fn lit_type(expr: &Expr) -> Option<AttrType> {
        match expr {
            Expr::Lit(Value::Int(_)) => Some(AttrType::Integer),
            Expr::Lit(Value::Float(_)) => Some(AttrType::Float),
            Expr::Lit(Value::Bool(_)) => Some(AttrType::Boolean),
            Expr::Lit(Value::String(_)) => Some(AttrType::String),
            Expr::Lit(Value::Uuid(_)) => Some(AttrType::Uuid),
            _ => None,
        }
    }

    fn unify_expr_list_type(&self, resource: &ResourceDef, args: &[Expr]) -> Option<AttrType> {
        let mut acc: Option<(&Expr, AttrType)> = None;
        for arg in args {
            let Some(t) = self.expr_type(resource, arg) else {
                continue;
            };
            acc = match acc {
                None => Some((arg, t)),
                Some((prev_e, prev_t)) => {
                    let unified = ash_core::unify_branch_types(
                        prev_e,
                        Some(prev_t),
                        arg,
                        Some(t),
                        "coalesce",
                    )
                    .ok()
                    .flatten()
                    .unwrap_or(prev_t);
                    let next_e = if unified == t && !matches!(arg, Expr::Lit(Value::String(_))) {
                        arg
                    } else {
                        prev_e
                    };
                    Some((next_e, unified))
                }
            };
        }
        acc.map(|(_, t)| t)
    }

    fn expr_type(&self, resource: &ResourceDef, expr: &Expr) -> Option<AttrType> {
        match expr {
            Expr::Ref(ExprRef { path, field }) if path.is_empty() => {
                Self::field_type(resource, field)
            }
            Expr::Cast { ty, .. } => Some(*ty),
            Expr::Call {
                func: BuiltinFn::StringLength | BuiltinFn::Length,
                ..
            } => Some(AttrType::Integer),
            Expr::Call {
                func: BuiltinFn::Lower | BuiltinFn::Upper | BuiltinFn::Trim,
                args,
            } => args
                .first()
                .and_then(|a| self.expr_type(resource, a))
                .map(|t| {
                    if t == AttrType::CiString {
                        AttrType::CiString
                    } else {
                        AttrType::String
                    }
                })
                .or(Some(AttrType::String)),
            Expr::Call {
                func: BuiltinFn::Concat | BuiltinFn::StringJoin,
                args,
            } => {
                if args
                    .iter()
                    .any(|a| self.expr_type(resource, a) == Some(AttrType::CiString))
                {
                    Some(AttrType::CiString)
                } else {
                    Some(AttrType::String)
                }
            }
            Expr::Call {
                func: BuiltinFn::Coalesce,
                args,
            } => self.unify_expr_list_type(resource, args),
            Expr::Call {
                func: BuiltinFn::Now,
                ..
            } => Some(AttrType::UTC_DATETIME_USEC),
            Expr::Call {
                func: BuiltinFn::Today,
                ..
            } => Some(AttrType::Date),
            Expr::Call {
                func:
                    BuiltinFn::Contains
                    | BuiltinFn::StartsWith
                    | BuiltinFn::EndsWith
                    | BuiltinFn::Like
                    | BuiltinFn::ILike,
                ..
            } => Some(AttrType::Boolean),
            Expr::Unary {
                op: UnaryOp::Neg,
                expr,
            } => self.expr_type(resource, expr),
            Expr::Unary {
                op: UnaryOp::Not | UnaryOp::IsNil,
                ..
            } => Some(AttrType::Boolean),
            Expr::Binary {
                op: BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div,
                left,
                right,
            } => ash_core::promote_numeric_types(
                self.expr_type(resource, left)
                    .or_else(|| Self::lit_type(left)),
                self.expr_type(resource, right)
                    .or_else(|| Self::lit_type(right)),
            ),
            Expr::Binary {
                op: BinaryOp::Rem, ..
            } => Some(AttrType::Integer),
            Expr::Binary {
                op: BinaryOp::Concat,
                left,
                right,
            } => {
                if self.expr_type(resource, left) == Some(AttrType::CiString)
                    || self.expr_type(resource, right) == Some(AttrType::CiString)
                {
                    Some(AttrType::CiString)
                } else {
                    Some(AttrType::String)
                }
            }
            Expr::Binary { .. } | Expr::And(_) | Expr::Or(_) | Expr::Exists { .. } => {
                Some(AttrType::Boolean)
            }
            Expr::If {
                then_expr,
                else_expr,
                ..
            } => {
                let tt = self.expr_type(resource, then_expr);
                let et = self.expr_type(resource, else_expr);
                ash_core::unify_branch_types(then_expr, tt, else_expr, et, "if")
                    .ok()
                    .flatten()
                    .or(tt)
                    .or(et)
            }
            Expr::Plan(node) => match node.as_ref() {
                PlanNode::Projected(p) => self.expr_type(resource, p.inner()),
                PlanNode::Keyset(_) | PlanNode::Traversal(_) => Some(AttrType::Boolean),
                PlanNode::Client(_) => None,
            },
            _ => None,
        }
    }

    pub fn compile_expr(&mut self, resource: &ResourceDef, expr: &Expr) -> Result<String> {
        let scope = self.expr_scope.clone();
        let sql =
            self.compile_expr_scoped(resource, expr, scope.as_deref(), None, SqlPosition::Value)?;
        match self.invalid_param.take() {
            Some(err) => Err(err),
            None => Ok(sql),
        }
    }

    pub fn compile_filter(&mut self, resource: &ResourceDef, filter: &Filter) -> Result<String> {
        self.compile_filter_scoped(resource, filter, None)
    }

    pub fn compile_filter_scoped(
        &mut self,
        resource: &ResourceDef,
        filter: &Filter,
        scope_alias: Option<&str>,
    ) -> Result<String> {
        let sql = self.compile_expr_scoped(
            resource,
            filter.as_expr(),
            scope_alias,
            None,
            SqlPosition::Predicate,
        )?;
        match self.invalid_param.take() {
            Some(err) => Err(err),
            None => Ok(sql),
        }
    }

    /// Single unified expression compiler for filters, calculations, aggregates, policies,
    /// and atomic updates.
    pub fn compile_expr_scoped(
        &mut self,
        resource: &ResourceDef,
        expr: &Expr,
        scope_alias: Option<&str>,
        expected_ty: Option<AttrType>,
        pos: SqlPosition,
    ) -> Result<String> {
        match expr {
            Expr::Lit(val) => match val {
                Value::Null => match expected_ty {
                    Some(ty) => Ok(self.bind_typed(ty, Value::Null)),
                    None => Ok("NULL".to_string()),
                },
                Value::Bool(b) => {
                    if pos == SqlPosition::Predicate {
                        Ok(if *b { "1=1" } else { "0=1" }.to_string())
                    } else if let Some(ty) = expected_ty {
                        Ok(self.bind_typed(ty, Value::Bool(*b)))
                    } else {
                        Ok(self.dialect.boolean_literal(*b).to_string())
                    }
                }
                other => match expected_ty {
                    Some(ty) => Ok(self.bind_typed(ty, other.clone())),
                    None => Ok(self.push_param(other.clone())),
                },
            },
            Expr::Ref(ExprRef { path, field }) => {
                if !path.is_empty() {
                    return Err(Error::UnsupportedPlanNode {
                        node: "relationship_path",
                        data_layer: self.data_layer_kind(),
                    });
                }
                self.compile_operand_scoped(resource, field, scope_alias)
            }
            Expr::Template(_) => Err(Error::Invalid(
                "unfilled expression template reached SQL compiler".into(),
            )),
            Expr::Fragment(bound) => {
                let mut params = self.current_calc_args.clone().unwrap_or_default();
                for (k, v) in bound.parameters() {
                    params.insert(k.clone(), v.clone());
                }
                self.compile_fragment(resource, bound.fragment(), &params, scope_alias)
            }
            Expr::Parent(_) => Err(Error::UnsupportedPlanNode {
                node: "parent_expr",
                data_layer: self.data_layer_kind(),
            }),
            Expr::Cast { expr, ty } => {
                if let Expr::Lit(val) = expr.as_ref() {
                    if val.is_null() {
                        return Ok(self.dialect.cast_expression(*ty, "NULL"));
                    }
                    return Ok(self.bind_typed(*ty, val.clone()));
                }
                let inner = self.compile_expr_scoped(
                    resource,
                    expr,
                    scope_alias,
                    None,
                    SqlPosition::Value,
                )?;
                Ok(self.dialect.cast_expression(*ty, &inner))
            }
            Expr::Unary { op, expr } => match op {
                UnaryOp::IsNil => {
                    let inner = self.compile_expr_scoped(
                        resource,
                        expr,
                        scope_alias,
                        None,
                        SqlPosition::Value,
                    )?;
                    if pos == SqlPosition::Predicate {
                        Ok(format!("{inner} IS NULL"))
                    } else {
                        Ok(format!("({inner} IS NULL)"))
                    }
                }
                UnaryOp::Not => {
                    let inner = self.compile_expr_scoped(
                        resource,
                        expr,
                        scope_alias,
                        None,
                        SqlPosition::Predicate,
                    )?;
                    Ok(format!("NOT ({inner})"))
                }
                UnaryOp::Neg => {
                    let ty = self.expr_type(resource, expr).or(expected_ty);
                    let inner = self.compile_expr_scoped(
                        resource,
                        expr,
                        scope_alias,
                        ty,
                        SqlPosition::Value,
                    )?;
                    Ok(format!("(-({inner}))"))
                }
            },
            Expr::And(parts) => {
                if parts.is_empty() {
                    return Ok(if pos == SqlPosition::Predicate {
                        "1=1".to_string()
                    } else {
                        self.dialect.boolean_literal(true).to_string()
                    });
                }
                let mut compiled = Vec::with_capacity(parts.len());
                for part in parts {
                    compiled.push(self.compile_expr_scoped(
                        resource,
                        part,
                        scope_alias,
                        None,
                        SqlPosition::Predicate,
                    )?);
                }
                Ok(format!("({})", compiled.join(" AND ")))
            }
            Expr::Or(parts) => {
                if parts.is_empty() {
                    return Ok(if pos == SqlPosition::Predicate {
                        "0=1".to_string()
                    } else {
                        self.dialect.boolean_literal(false).to_string()
                    });
                }
                let mut compiled = Vec::with_capacity(parts.len());
                for part in parts {
                    compiled.push(self.compile_expr_scoped(
                        resource,
                        part,
                        scope_alias,
                        None,
                        SqlPosition::Predicate,
                    )?);
                }
                Ok(format!("({})", compiled.join(" OR ")))
            }
            Expr::Binary { op, left, right } => {
                self.compile_binary_expr(resource, *op, left, right, scope_alias, expected_ty, pos)
            }
            Expr::Call { func, args } => {
                self.compile_call_expr(resource, *func, args, scope_alias, expected_ty)
            }
            Expr::If {
                cond,
                then_expr,
                else_expr,
            } => {
                let c = self.compile_expr_scoped(
                    resource,
                    cond,
                    scope_alias,
                    None,
                    SqlPosition::Predicate,
                )?;
                let tt = self.expr_type(resource, then_expr);
                let et = self.expr_type(resource, else_expr);
                let branch_ty = ash_core::unify_branch_types(then_expr, tt, else_expr, et, "if")
                    .ok()
                    .flatten()
                    .or(tt)
                    .or(et)
                    .or(expected_ty)
                    .or_else(|| Self::lit_type(then_expr))
                    .or_else(|| Self::lit_type(else_expr));
                let t = self.compile_expr_scoped(
                    resource,
                    then_expr,
                    scope_alias,
                    branch_ty,
                    SqlPosition::Value,
                )?;
                let e = self.compile_expr_scoped(
                    resource,
                    else_expr,
                    scope_alias,
                    branch_ty,
                    SqlPosition::Value,
                )?;
                let sql = if c.starts_with('(') {
                    format!("(CASE WHEN {c} THEN {t} ELSE {e} END)")
                } else {
                    format!("(CASE WHEN ({c}) THEN {t} ELSE {e} END)")
                };
                if branch_ty == Some(AttrType::CiString) {
                    Ok(self.dialect.collate_ci(&sql))
                } else {
                    Ok(sql)
                }
            }
            Expr::Exists { path, predicate } => {
                if self.project_values {
                    return Err(Error::Invalid(
                        "unplanned `exists` cannot be compiled in a client-projected expression"
                            .into(),
                    ));
                }
                if path.is_empty() {
                    return Err(Error::Invalid(
                        "exists requires a non-empty relationship path".into(),
                    ));
                }
                if path.len() > 1 {
                    return Err(Error::UnsupportedPlanNode {
                        node: "multi_hop_exists",
                        data_layer: self.data_layer_kind(),
                    });
                }
                let filter = Filter::related(&path[0], Filter::from_expr((**predicate).clone()));
                let planned = ash_core::plan_filter(
                    resource,
                    self.actor.as_ref(),
                    self.tenant.as_deref(),
                    ash_core::TrustedExpr::Filter(filter),
                )?;
                self.compile_filter_scoped(resource, &planned, scope_alias)
            }
            Expr::Plan(node) => match node.as_ref() {
                PlanNode::Client(_) => Err(Error::Invalid(
                    "client expression requires read planning".into(),
                )),
                PlanNode::Keyset(inner) => self.compile_expr_scoped(
                    resource,
                    inner.inner(),
                    scope_alias,
                    None,
                    SqlPosition::Predicate,
                ),
                PlanNode::Projected(inner) => {
                    let outer = std::mem::replace(&mut self.project_values, true);
                    let result = self.compile_expr_scoped(
                        resource,
                        inner.inner(),
                        scope_alias,
                        expected_ty,
                        pos,
                    );
                    self.project_values = outer;
                    result
                }
                PlanNode::Traversal(node) => self.compile_traversal(resource, node, scope_alias),
            },
            _ => Err(Error::Invalid(format!(
                "unsupported expression node in SQL compiler: {expr:?}"
            ))),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn compile_binary_expr(
        &mut self,
        resource: &ResourceDef,
        op: BinaryOp,
        left: &Expr,
        right: &Expr,
        scope_alias: Option<&str>,
        expected_ty: Option<AttrType>,
        pos: SqlPosition,
    ) -> Result<String> {
        match op {
            BinaryOp::Eq
            | BinaryOp::Ne
            | BinaryOp::Lt
            | BinaryOp::Lte
            | BinaryOp::Gt
            | BinaryOp::Gte => {
                let (l, r) =
                    self.compile_comparison_operands(resource, left, right, scope_alias)?;
                let sym = match op {
                    BinaryOp::Eq => "=",
                    BinaryOp::Ne => "<>",
                    BinaryOp::Lt => "<",
                    BinaryOp::Lte => "<=",
                    BinaryOp::Gt => ">",
                    BinaryOp::Gte => ">=",
                    _ => unreachable!(),
                };
                if pos == SqlPosition::Predicate {
                    Ok(format!("{l} {sym} {r}"))
                } else {
                    Ok(format!("({l} {sym} {r})"))
                }
            }
            BinaryOp::IsDistinctFrom | BinaryOp::IsNotDistinctFrom => {
                let (l, r) =
                    self.compile_comparison_operands(resource, left, right, scope_alias)?;
                if op == BinaryOp::IsDistinctFrom {
                    Ok(self.dialect.render_distinct_from(&l, &r))
                } else {
                    Ok(self.dialect.render_not_distinct_from(&l, &r))
                }
            }
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem => {
                let l_ty = self.expr_type(resource, left);
                let r_ty = self.expr_type(resource, right);
                for operand_ty in [l_ty, r_ty].into_iter().flatten() {
                    if matches!(operand_ty, AttrType::String | AttrType::CiString) {
                        return Err(Error::TypeMismatch {
                            field: "arithmetic".into(),
                            expected: "numeric".into(),
                            got: format!("{operand_ty:?}"),
                        });
                    }
                }
                let ty = ash_core::promote_numeric_types(
                    l_ty.or_else(|| Self::lit_type(left)),
                    r_ty.or_else(|| Self::lit_type(right)),
                )
                .or(expected_ty);
                let l =
                    self.compile_expr_scoped(resource, left, scope_alias, ty, SqlPosition::Value)?;
                let r =
                    self.compile_expr_scoped(resource, right, scope_alias, ty, SqlPosition::Value)?;
                match op {
                    BinaryOp::Add => Ok(format!("({l} + {r})")),
                    BinaryOp::Sub => Ok(format!("({l} - {r})")),
                    BinaryOp::Mul => Ok(format!("({l} * {r})")),
                    BinaryOp::Div => Ok(format!("({l} / NULLIF({r}, 0))")),
                    BinaryOp::Rem => Ok(format!("({l} % NULLIF({r}, 0))")),
                    _ => unreachable!(),
                }
            }
            BinaryOp::Concat => {
                let is_ci = self.expr_type(resource, left) == Some(AttrType::CiString)
                    || self.expr_type(resource, right) == Some(AttrType::CiString);
                let l = self.compile_expr_scoped(
                    resource,
                    left,
                    scope_alias,
                    Some(AttrType::String),
                    SqlPosition::Value,
                )?;
                let r = self.compile_expr_scoped(
                    resource,
                    right,
                    scope_alias,
                    Some(AttrType::String),
                    SqlPosition::Value,
                )?;
                let sql = format!("({l} || {r})");
                if is_ci {
                    Ok(self.dialect.collate_ci(&sql))
                } else {
                    Ok(sql)
                }
            }
            BinaryOp::In => self.compile_in_expr(resource, left, right, scope_alias, pos),
            BinaryOp::Has => {
                if matches!(unwrap_cast(right), Expr::Lit(Value::Null)) {
                    return Ok("NULL".to_string());
                }
                let op_sql = self.compile_expr_scoped(
                    resource,
                    left,
                    scope_alias,
                    None,
                    SqlPosition::Value,
                )?;
                match unwrap_cast(right) {
                    Expr::Lit(val) => {
                        let p = self.push_param(self.dialect.has_param(val.clone()));
                        Ok(self.dialect.render_has(&op_sql, &p))
                    }
                    _ => {
                        let r_sql = self.compile_expr_scoped(
                            resource,
                            right,
                            scope_alias,
                            None,
                            SqlPosition::Value,
                        )?;
                        if self.dialect.name() == "postgres" {
                            Ok(format!(
                                "(SELECT CASE WHEN __a IS NULL OR __b IS NULL THEN NULL ELSE (__a @> jsonb_build_array(__b)) END FROM (SELECT ({op_sql}) AS __a, ({r_sql}) AS __b) AS __t)"
                            ))
                        } else {
                            Ok(format!(
                                "(SELECT CASE WHEN __a IS NULL OR __b IS NULL THEN NULL ELSE EXISTS (SELECT 1 FROM json_each(__a) WHERE json_each.value = __b) END FROM (SELECT ({op_sql}) AS __a, ({r_sql}) AS __b))"
                            ))
                        }
                    }
                }
            }
        }
    }

    fn compile_comparison_operands(
        &mut self,
        resource: &ResourceDef,
        left: &Expr,
        right: &Expr,
        scope_alias: Option<&str>,
    ) -> Result<(String, String)> {
        let l_ty = self.expr_type(resource, left);
        let r_ty = self.expr_type(resource, right);
        let mixed_utc = match (l_ty, r_ty) {
            (
                Some(AttrType::UtcDatetime { precision: lp }),
                Some(AttrType::UtcDatetime { precision: rp }),
            ) if lp != rp => true,
            (Some(AttrType::UtcDatetime { precision }), None)
                if precision != ash_core::TimePrecision::Microsecond
                    && matches!(unwrap_cast(right), Expr::Lit(Value::String(s)) if s.contains('.')) =>
            {
                true
            }
            (None, Some(AttrType::UtcDatetime { precision }))
                if precision != ash_core::TimePrecision::Microsecond
                    && matches!(unwrap_cast(left), Expr::Lit(Value::String(s)) if s.contains('.')) =>
            {
                true
            }
            _ => false,
        };
        let ty = if mixed_utc {
            Some(AttrType::UTC_DATETIME_USEC)
        } else {
            ash_core::unify_branch_types(left, l_ty, right, r_ty, "cmp")
                .ok()
                .flatten()
                .or(l_ty)
                .or(r_ty)
        };
        let mut l =
            self.compile_expr_scoped(resource, left, scope_alias, ty, SqlPosition::Value)?;
        let mut r =
            self.compile_expr_scoped(resource, right, scope_alias, ty, SqlPosition::Value)?;
        if mixed_utc {
            if !matches!(
                l_ty,
                Some(AttrType::UtcDatetime {
                    precision: ash_core::TimePrecision::Microsecond
                })
            ) && !matches!(left, Expr::Lit(_))
            {
                l = self.dialect.normalize_utc_datetime(&l);
            }
            if !matches!(
                r_ty,
                Some(AttrType::UtcDatetime {
                    precision: ash_core::TimePrecision::Microsecond
                })
            ) && !matches!(right, Expr::Lit(_))
            {
                r = self.dialect.normalize_utc_datetime(&r);
            }
        }
        Ok((l, r))
    }

    fn compile_in_expr(
        &mut self,
        resource: &ResourceDef,
        left: &Expr,
        right: &Expr,
        scope_alias: Option<&str>,
        pos: SqlPosition,
    ) -> Result<String> {
        let unwrapped_right = unwrap_cast(right);
        if matches!(unwrapped_right, Expr::Lit(Value::Null)) {
            return Ok("NULL".to_string());
        }
        let ty = self.expr_type(resource, left).or_else(|| {
            if let Some(AttrType::Array { of }) = self.expr_type(resource, right) {
                Some(*of)
            } else {
                None
            }
        });
        let Expr::Lit(Value::Array(vals)) = unwrapped_right else {
            // Dynamic array-column or array-expression RHS (e.g. `title in tags`).
            let op_sql =
                self.compile_expr_scoped(resource, left, scope_alias, ty, SqlPosition::Value)?;
            let arr_sql =
                self.compile_expr_scoped(resource, right, scope_alias, None, SqlPosition::Value)?;
            return Ok(self.dialect.render_in_array_expr(&op_sql, &arr_sql, ty));
        };
        if vals.is_empty() {
            return Ok(if pos == SqlPosition::Predicate {
                "0=1".to_string()
            } else {
                self.dialect.boolean_literal(false).to_string()
            });
        }
        let op_sql =
            self.compile_expr_scoped(resource, left, scope_alias, ty, SqlPosition::Value)?;
        let has_null = vals.iter().any(Value::is_null);

        if ty == Some(AttrType::Binary) {
            let mut rendered = Vec::with_capacity(vals.len());
            for val in vals {
                if val.is_null() {
                    rendered.push("NULL".to_string());
                } else {
                    rendered.push(self.bind_typed(AttrType::Binary, val.clone()));
                }
            }
            return if pos == SqlPosition::Predicate {
                Ok(format!("{op_sql} IN ({})", rendered.join(", ")))
            } else {
                Ok(format!("({op_sql} IN ({}))", rendered.join(", ")))
            };
        }

        if !has_null {
            let normalized: Vec<Value> = match ty {
                Some(ty) => vals
                    .iter()
                    .map(|val| match val {
                        Value::String(raw) => ash_core::canonical_text(ty, raw)
                            .map_or_else(|| val.clone(), Value::String),
                        _ => val.clone(),
                    })
                    .collect(),
                None => vals.clone(),
            };
            let param = self.push_list_param(normalized);
            let param = match ty {
                Some(ty) => self.dialect.cast_list_param(ty, &param),
                None => param,
            };
            return Ok(self.dialect.render_in_list(&op_sql, &param));
        }

        // List with NULL elements: emit explicit SQL `IN (a, b, ...)`
        // so 3VL semantics (e.g. `2 IN (1, NULL) -> NULL`, `NOT (2 IN (1, NULL)) -> NULL`)
        // match across Postgres, SQLite, and Memory.
        let mut rendered = Vec::with_capacity(vals.len());
        for val in vals {
            if val.is_null() {
                rendered.push("NULL".to_string());
            } else {
                let p = match ty {
                    Some(ty) => self.bind_typed(ty, val.clone()),
                    None => self.push_param(val.clone()),
                };
                rendered.push(p);
            }
        }
        if pos == SqlPosition::Predicate {
            Ok(format!("{op_sql} IN ({})", rendered.join(", ")))
        } else {
            Ok(format!("({op_sql} IN ({}))", rendered.join(", ")))
        }
    }

    fn compile_call_expr(
        &mut self,
        resource: &ResourceDef,
        func: BuiltinFn,
        args: &[Expr],
        scope_alias: Option<&str>,
        expected_ty: Option<AttrType>,
    ) -> Result<String> {
        let expect_arity = |min: usize, max: usize| -> Result<()> {
            if args.len() < min || args.len() > max {
                return Err(Error::Invalid(format!(
                    "{func:?} expects {min}..={max} argument(s), got {}",
                    args.len()
                )));
            }
            Ok(())
        };
        match func {
            BuiltinFn::Lower => {
                expect_arity(1, 1)?;
                let is_ci = self.expr_type(resource, &args[0]) == Some(AttrType::CiString);
                let e = self.compile_expr_scoped(
                    resource,
                    &args[0],
                    scope_alias,
                    Some(AttrType::String),
                    SqlPosition::Value,
                )?;
                let sql = format!("lower({e})");
                Ok(if is_ci {
                    self.dialect.collate_ci(&sql)
                } else {
                    sql
                })
            }
            BuiltinFn::Upper => {
                expect_arity(1, 1)?;
                let is_ci = self.expr_type(resource, &args[0]) == Some(AttrType::CiString);
                let e = self.compile_expr_scoped(
                    resource,
                    &args[0],
                    scope_alias,
                    Some(AttrType::String),
                    SqlPosition::Value,
                )?;
                let sql = format!("upper({e})");
                Ok(if is_ci {
                    self.dialect.collate_ci(&sql)
                } else {
                    sql
                })
            }
            BuiltinFn::Trim => {
                expect_arity(1, 1)?;
                let is_ci = self.expr_type(resource, &args[0]) == Some(AttrType::CiString);
                let e = self.compile_expr_scoped(
                    resource,
                    &args[0],
                    scope_alias,
                    Some(AttrType::String),
                    SqlPosition::Value,
                )?;
                let sql = self.dialect.render_trim(&e);
                Ok(if is_ci {
                    self.dialect.collate_ci(&sql)
                } else {
                    sql
                })
            }
            BuiltinFn::StringLength => {
                expect_arity(1, 1)?;
                let e = self.compile_expr_scoped(
                    resource,
                    &args[0],
                    scope_alias,
                    Some(AttrType::String),
                    SqlPosition::Value,
                )?;
                Ok(self.dialect.render_string_length(&e))
            }
            BuiltinFn::Length => {
                expect_arity(1, 1)?;
                let is_array = matches!(
                    self.expr_type(resource, &args[0]),
                    Some(AttrType::Array { .. })
                );
                let e = self.compile_expr_scoped(
                    resource,
                    &args[0],
                    scope_alias,
                    if is_array {
                        None
                    } else {
                        Some(AttrType::String)
                    },
                    SqlPosition::Value,
                )?;
                if is_array {
                    Ok(self.dialect.render_array_length(&e))
                } else {
                    Ok(self.dialect.render_string_length(&e))
                }
            }
            BuiltinFn::Concat => {
                expect_arity(1, usize::MAX)?;
                let is_ci = args
                    .iter()
                    .any(|a| self.expr_type(resource, a) == Some(AttrType::CiString));
                let mut compiled = Vec::with_capacity(args.len());
                for part in args {
                    compiled.push(self.compile_expr_scoped(
                        resource,
                        part,
                        scope_alias,
                        Some(AttrType::String),
                        SqlPosition::Value,
                    )?);
                }
                let sql = format!("({})", compiled.join(" || "));
                Ok(if is_ci {
                    self.dialect.collate_ci(&sql)
                } else {
                    sql
                })
            }
            BuiltinFn::StringJoin => {
                expect_arity(1, usize::MAX)?;
                let is_ci = args
                    .iter()
                    .any(|a| self.expr_type(resource, a) == Some(AttrType::CiString));
                let sep = self.compile_expr_scoped(
                    resource,
                    &args[0],
                    scope_alias,
                    Some(AttrType::String),
                    SqlPosition::Value,
                )?;
                let mut items = Vec::with_capacity(args.len().saturating_sub(1));
                for item in &args[1..] {
                    items.push(self.compile_expr_scoped(
                        resource,
                        item,
                        scope_alias,
                        Some(AttrType::String),
                        SqlPosition::Value,
                    )?);
                }
                let sql = self.dialect.render_string_join(&sep, &items);
                Ok(if is_ci {
                    self.dialect.collate_ci(&sql)
                } else {
                    sql
                })
            }
            BuiltinFn::Coalesce => {
                expect_arity(1, usize::MAX)?;
                let ty = self
                    .unify_expr_list_type(resource, args)
                    .or(expected_ty)
                    .or_else(|| args.iter().find_map(Self::lit_type));
                let mut compiled = Vec::with_capacity(args.len());
                for part in args {
                    compiled.push(self.compile_expr_scoped(
                        resource,
                        part,
                        scope_alias,
                        ty,
                        SqlPosition::Value,
                    )?);
                }
                let sql = format!("COALESCE({})", compiled.join(", "));
                Ok(if ty == Some(AttrType::CiString) {
                    self.dialect.collate_ci(&sql)
                } else {
                    sql
                })
            }
            BuiltinFn::Contains
            | BuiltinFn::StartsWith
            | BuiltinFn::EndsWith
            | BuiltinFn::Like
            | BuiltinFn::ILike => {
                expect_arity(2, 2)?;
                let ty = self.expr_type(resource, &args[0]);
                let case_insensitive = match ty {
                    Some(AttrType::CiString) => true,
                    Some(AttrType::String | AttrType::Atom { .. }) | None => false,
                    Some(other) => {
                        return Err(Error::Invalid(format!(
                            "text filters need a string field, but operand on {} is {other:?}",
                            resource.name
                        )));
                    }
                };
                let case_insensitive = case_insensitive || matches!(func, BuiltinFn::ILike);
                let kind = match func {
                    BuiltinFn::Contains => TextMatch::Contains,
                    BuiltinFn::StartsWith => TextMatch::StartsWith,
                    BuiltinFn::EndsWith => TextMatch::EndsWith,
                    BuiltinFn::Like | BuiltinFn::ILike => TextMatch::Like,
                    _ => unreachable!(),
                };
                let unwrapped_needle = unwrap_cast(&args[1]);
                if matches!(unwrapped_needle, Expr::Lit(Value::Null)) {
                    return Ok("NULL".to_string());
                }
                if !matches!(unwrapped_needle, Expr::Lit(Value::String(_)))
                    && kind == TextMatch::Like
                    && !case_insensitive
                    && self.data_layer_kind() == ash_core::DataLayerKind::Sqlite
                {
                    return Err(Error::UnsupportedPlanNode {
                        node: "dynamic_like",
                        data_layer: ash_core::DataLayerKind::Sqlite,
                    });
                }
                let op = self.compile_expr_scoped(
                    resource,
                    &args[0],
                    scope_alias,
                    ty.or(Some(AttrType::String)),
                    SqlPosition::Value,
                )?;
                if let Expr::Lit(Value::String(needle)) = unwrapped_needle {
                    let pattern = self.dialect.text_pattern(kind, needle, case_insensitive);
                    let p = match ty {
                        Some(ty) => self.bind_typed(ty, Value::String(pattern)),
                        None => self.push_param(Value::String(pattern)),
                    };
                    Ok(self.dialect.render_text_match(&op, &p, case_insensitive))
                } else {
                    let needle_sql = self.compile_expr_scoped(
                        resource,
                        &args[1],
                        scope_alias,
                        Some(AttrType::String),
                        SqlPosition::Value,
                    )?;
                    Ok(self.dialect.render_dynamic_text_match(
                        &op,
                        &needle_sql,
                        kind,
                        case_insensitive,
                    ))
                }
            }
            BuiltinFn::Now | BuiltinFn::Today => Err(Error::Invalid(format!(
                "unfilled `{}` call: run `fill_template` before compilation",
                func.name()
            ))),
            _ => Err(Error::Invalid(format!(
                "unsupported builtin function in SQL compiler: {func:?}"
            ))),
        }
    }

    fn compile_traversal(
        &mut self,
        resource: &ResourceDef,
        node: &ash_core::Traversal,
        scope_alias: Option<&str>,
    ) -> Result<String> {
        let relationship = node.relationship();
        let filter = node.filter();
        let rel = resource.relationship(relationship).ok_or_else(|| {
            Error::Invalid(format!(
                "unknown relationship `{relationship}` on {}",
                resource.name
            ))
        })?;
        let dest_res = (rel.destination)();
        self.alias_counter += 1;
        let dest_alias = format!("rel_{}_{}", dest_res.table_name(), self.alias_counter);
        let dest_table = self.table(dest_res)?;
        let outer_scope = scope_alias
            .map(|s| s.to_string())
            .unwrap_or_else(|| ident(self.dialect, resource.table_name()).unwrap());
        let join_sql = relationship_equalities(
            self.dialect,
            &dest_alias,
            dest_res,
            &outer_scope,
            resource,
            rel,
        )?;
        let mut inner_sql = self.compile_expr_scoped(
            dest_res,
            filter,
            Some(&dest_alias),
            None,
            SqlPosition::Predicate,
        )?;

        match rel.kind {
            RelKind::ManyToMany => {
                let through_fn = rel.through.ok_or_else(|| {
                    Error::Invalid(format!(
                        "many_to_many relationship `{}` on `{}` requires through join resource",
                        rel.name, resource.name
                    ))
                })?;
                let through_res = through_fn();
                self.alias_counter += 1;
                let join_alias = format!(
                    "rel_join_{}_{}",
                    through_res.table_name(),
                    self.alias_counter
                );
                let through_table = self.table(through_res)?;
                let outer_col = column(self.dialect, resource, rel.source_attribute)?;
                let dest_col = column(self.dialect, dest_res, rel.destination_attribute)?;
                let source_on_join = column(
                    self.dialect,
                    through_res,
                    rel.source_attribute_on_join_resource
                        .unwrap_or(rel.source_attribute),
                )?;
                let dest_on_join = column(
                    self.dialect,
                    through_res,
                    rel.destination_attribute_on_join_resource
                        .unwrap_or(rel.destination_attribute),
                )?;
                if let Some(join) = node.join_filter() {
                    let join_sql = self.compile_expr_scoped(
                        through_res,
                        join,
                        Some(&join_alias),
                        None,
                        SqlPosition::Predicate,
                    )?;
                    inner_sql = format!("{inner_sql} AND {join_sql}");
                }
                Ok(format!(
                    "EXISTS (SELECT 1 FROM {dest_table} AS {dest_alias} INNER JOIN {through_table} AS {join_alias} ON {dest_alias}.{dest_col} = {join_alias}.{dest_on_join} WHERE {join_alias}.{source_on_join} = {outer_scope}.{outer_col} AND {inner_sql})"
                ))
            }
            RelKind::BelongsTo | RelKind::HasMany | RelKind::HasOne => Ok(format!(
                "EXISTS (SELECT 1 FROM {dest_table} AS {dest_alias} WHERE {join_sql} AND {inner_sql})"
            )),
        }
    }

    fn compile_agg_filter_expr(
        &mut self,
        dest: &ResourceDef,
        target_alias: &str,
        filter: Option<ExprSource>,
    ) -> Result<Option<String>> {
        let Some(src) = filter else {
            return Ok(None);
        };
        let raw = src.get();
        ash_core::check_literal_null_eq(&raw.expr)?;
        let env = TemplateEnv::empty()
            .with_actor(self.actor.as_ref())
            .with_tenant(self.tenant.as_deref())
            .with_context(&self.context);
        let resolved = src.resolve(&env)?;
        let compiled = self.compile_expr_scoped(
            dest,
            &resolved,
            Some(target_alias),
            None,
            SqlPosition::Predicate,
        )?;
        Ok(Some(compiled))
    }

    /// The aggregate's own filter plus the primary-read filters of the destination and,
    /// for many_to_many, the join resource, each prefixed with ` AND `.
    fn aggregate_conditions(
        &mut self,
        dest: &'static ResourceDef,
        dest_alias: &str,
        agg: &AggregateDef,
        join: Option<(&'static ResourceDef, &str)>,
    ) -> Result<String> {
        let mut sql = match self.compile_agg_filter_expr(dest, dest_alias, agg.filter)? {
            Some(cond) => format!(" AND {cond}"),
            None => String::new(),
        };
        if let Some(compiled) = self.compile_related_read_filter(dest, dest_alias)? {
            sql.push_str(&format!(" AND {compiled}"));
        }
        if let Some((through, join_alias)) = join
            && let Some(compiled) = self.compile_related_read_filter(through, join_alias)?
        {
            sql.push_str(&format!(" AND {compiled}"));
        }
        Ok(sql)
    }

    /// The rows of `resource` an aggregate counts, as a condition on `alias`'s rows: those
    /// its primary read returns to the query's actor, its policies included, as Ash
    /// authorizes an aggregate's query by default. No policy letting the actor read any
    /// means none.
    fn compile_related_read_filter(
        &mut self,
        resource: &'static ResourceDef,
        alias: &str,
    ) -> Result<Option<String>> {
        let filter = ash_core::related_read_filter_with_context(
            resource,
            self.actor.as_ref(),
            self.tenant.as_deref(),
            &self.context,
        )?;
        if filter.is_true() {
            return Ok(None);
        }
        let outer = std::mem::replace(&mut self.project_values, false);
        let compiled = self
            .compile_filter_scoped(resource, &filter, Some(alias))
            .map(Some);
        self.project_values = outer;
        compiled
    }

    fn project_operand_with(
        &mut self,
        resource: &ResourceDef,
        field: &str,
        alias: Option<&str>,
        build_value: impl FnOnce(&mut Self) -> Result<String>,
    ) -> Result<String> {
        let env = TemplateEnv::empty()
            .with_actor(self.actor.as_ref())
            .with_tenant(self.tenant.as_deref())
            .with_context(&self.context);
        if self.project_values
            && let Some(condition) = ash_core::field_read_condition_with_env(resource, field, &env)?
        {
            // Policy conditions inspect intact operands, not projected references,
            // and compile BEFORE `build_value` so positional (`?`) parameters match SQL order.
            let outer = std::mem::replace(&mut self.project_values, false);
            let condition = self.compile_filter_scoped(resource, &condition, alias);
            self.project_values = outer;
            let condition = condition?;
            let value = build_value(self)?;
            return Ok(format!("CASE WHEN {condition} THEN {value} END"));
        }
        build_value(self)
    }

    fn projected_source(
        &mut self,
        resource: &ResourceDef,
        field: &str,
        alias: &str,
    ) -> Result<String> {
        let outer = std::mem::replace(&mut self.project_values, true);
        let result = if resource.attribute(field).is_some() {
            self.project_operand_with(resource, field, Some(alias), |compiler| {
                compiler.compile_operand_scoped(resource, field, Some(alias))
            })
        } else {
            self.compile_operand_scoped(resource, field, Some(alias))
        };
        self.project_values = outer;
        result
    }

    fn projected_aggregate(
        &mut self,
        resource: &ResourceDef,
        agg: &AggregateDef,
    ) -> Result<String> {
        let outer = std::mem::replace(&mut self.project_values, true);
        let result = self.compile_operand(resource, agg.name);
        self.project_values = outer;
        result
    }

    pub fn compile_aggregate(
        &mut self,
        resource: &ResourceDef,
        agg: &AggregateDef,
    ) -> Result<String> {
        let source_table = ident(self.dialect, resource.table_name())?;
        self.compile_aggregate_from(resource, agg, &source_table)
    }

    /// [`compile_aggregate`](Self::compile_aggregate) of the record `source_table` names:
    /// the table, or the alias a subquery gives it.
    fn compile_aggregate_from(
        &mut self,
        resource: &ResourceDef,
        agg: &AggregateDef,
        source_table: &str,
    ) -> Result<String> {
        let rel = resource.relationship(agg.relationship).ok_or_else(|| {
            Error::Invalid(format!("unknown relationship `{}`", agg.relationship))
        })?;
        let dest = (rel.destination)();
        let dest_table = self.table(dest)?;
        let dest_alias = ident(self.dialect, &format!("_ash_sub_{}", agg.name))?;
        let join_sql =
            relationship_equalities(self.dialect, &dest_alias, dest, source_table, resource, rel)?;
        let source_attr = ident(self.dialect, rel.source_attribute)?;
        let dest_attr = ident(self.dialect, rel.destination_attribute)?;

        match rel.kind {
            RelKind::HasMany | RelKind::BelongsTo | RelKind::HasOne => match &agg.kind {
                AggregateKind::Count => {
                    let mut s = format!(
                        "(SELECT COUNT(*) FROM {dest_table} AS {dest_alias} WHERE {join_sql}"
                    );
                    s.push_str(&self.aggregate_conditions(dest, &dest_alias, agg, None)?);
                    s.push(')');
                    Ok(s)
                }
                AggregateKind::Exists => {
                    let mut s = format!(
                        "(EXISTS (SELECT 1 FROM {dest_table} AS {dest_alias} WHERE {join_sql}"
                    );
                    s.push_str(&self.aggregate_conditions(dest, &dest_alias, agg, None)?);
                    s.push_str("))");
                    Ok(s)
                }
                AggregateKind::First { field } => {
                    let f = if self.project_values {
                        self.projected_source(dest, field, &dest_alias)?
                    } else {
                        format!("{dest_alias}.{}", column(self.dialect, dest, field)?)
                    };
                    let mut s =
                        format!("(SELECT {f} FROM {dest_table} AS {dest_alias} WHERE {join_sql}");
                    s.push_str(&self.aggregate_conditions(dest, &dest_alias, agg, None)?);
                    if let Some(pk) = dest.primary_key() {
                        s.push_str(&format!(
                            " ORDER BY {dest_alias}.{} ASC",
                            column(self.dialect, dest, pk.name)?
                        ));
                    }
                    s.push_str(" LIMIT 1)");
                    Ok(s)
                }
                AggregateKind::Sum { field } => {
                    let f = if self.project_values {
                        self.projected_source(dest, field, &dest_alias)?
                    } else {
                        format!("{dest_alias}.{}", column(self.dialect, dest, field)?)
                    };
                    let mut s = format!(
                        "(SELECT SUM({f}) FROM {dest_table} AS {dest_alias} WHERE {join_sql}"
                    );
                    s.push_str(&self.aggregate_conditions(dest, &dest_alias, agg, None)?);
                    s.push(')');
                    // SUM's result type can differ from the column's, so it is cast to the
                    // aggregate's declared type.
                    Ok(self.dialect.cast_expression(agg.ty, &s))
                }
            },
            RelKind::ManyToMany => {
                let through_fn = rel.through.ok_or_else(|| {
                    Error::Invalid(format!(
                        "many_to_many relationship `{}` must specify a join resource",
                        rel.name
                    ))
                })?;
                let through_def = through_fn();
                let join_table = self.table(through_def)?;
                let join_alias = ident(self.dialect, &format!("_ash_join_{}", agg.name))?;
                let join = Some((through_def, join_alias.as_str()));
                let source_on_join = ident(
                    self.dialect,
                    rel.source_attribute_on_join_resource
                        .unwrap_or(rel.source_attribute),
                )?;
                let dest_on_join = ident(
                    self.dialect,
                    rel.destination_attribute_on_join_resource
                        .unwrap_or(rel.destination_attribute),
                )?;

                match &agg.kind {
                    AggregateKind::Count => {
                        let mut s = format!(
                            "(SELECT COUNT(*) FROM {dest_table} AS {dest_alias} JOIN {join_table} AS {join_alias} ON {dest_alias}.{dest_attr} = {join_alias}.{dest_on_join} WHERE {join_alias}.{source_on_join} = {source_table}.{source_attr}"
                        );
                        s.push_str(&self.aggregate_conditions(dest, &dest_alias, agg, join)?);
                        s.push(')');
                        Ok(s)
                    }
                    AggregateKind::Exists => {
                        let mut s = format!(
                            "(EXISTS (SELECT 1 FROM {dest_table} AS {dest_alias} JOIN {join_table} AS {join_alias} ON {dest_alias}.{dest_attr} = {join_alias}.{dest_on_join} WHERE {join_alias}.{source_on_join} = {source_table}.{source_attr}"
                        );
                        s.push_str(&self.aggregate_conditions(dest, &dest_alias, agg, join)?);
                        s.push_str("))");
                        Ok(s)
                    }
                    AggregateKind::First { field } => {
                        let f = if self.project_values {
                            self.projected_source(dest, field, &dest_alias)?
                        } else {
                            format!("{dest_alias}.{}", column(self.dialect, dest, field)?)
                        };
                        let mut s = format!(
                            "(SELECT {f} FROM {dest_table} AS {dest_alias} JOIN {join_table} AS {join_alias} ON {dest_alias}.{dest_attr} = {join_alias}.{dest_on_join} WHERE {join_alias}.{source_on_join} = {source_table}.{source_attr}"
                        );
                        s.push_str(&self.aggregate_conditions(dest, &dest_alias, agg, join)?);
                        if let Some(pk) = dest.primary_key() {
                            s.push_str(&format!(
                                " ORDER BY {dest_alias}.{} ASC",
                                column(self.dialect, dest, pk.name)?
                            ));
                        }
                        s.push_str(" LIMIT 1)");
                        Ok(s)
                    }
                    AggregateKind::Sum { field } => {
                        let f = if self.project_values {
                            self.projected_source(dest, field, &dest_alias)?
                        } else {
                            format!("{dest_alias}.{}", column(self.dialect, dest, field)?)
                        };
                        let mut s = format!(
                            "(SELECT SUM({f}) FROM {dest_table} AS {dest_alias} JOIN {join_table} AS {join_alias} ON {dest_alias}.{dest_attr} = {join_alias}.{dest_on_join} WHERE {join_alias}.{source_on_join} = {source_table}.{source_attr}"
                        );
                        s.push_str(&self.aggregate_conditions(dest, &dest_alias, agg, join)?);
                        s.push(')');
                        // SUM's result type can differ from the column's, so it is cast to the
                        // aggregate's declared type.
                        Ok(self.dialect.cast_expression(agg.ty, &s))
                    }
                }
            }
        }
    }

    /// Where `sort` puts nulls: where it says, or as Ash does by default, which the
    /// dialect may need to spell out.
    fn null_order(&self, sort: &Sort) -> &'static str {
        match sort.nulls_first {
            Some(true) => " NULLS FIRST",
            Some(false) => " NULLS LAST",
            None => self.dialect.null_order(sort.descending),
        }
    }

    /// What `sort` orders by: its field, or null where its guard doesn't hold.
    fn sort_operand(&mut self, resource: &ResourceDef, sort: &Sort) -> Result<String> {
        let condition = match &sort.guard {
            None => None,
            Some(guard) => Some(self.compile_filter(resource, guard)?),
        };
        let outer = std::mem::replace(&mut self.project_values, sort.projected);
        let compiled = self.compile_operand(resource, &sort.field);
        self.project_values = outer;
        let col = compiled?;
        match condition {
            None => Ok(col),
            Some(condition) => Ok(format!("CASE WHEN {condition} THEN {col} END")),
        }
    }

    pub fn compile_sort(&mut self, resource: &ResourceDef, sorts: &[Sort]) -> Result<String> {
        if sorts.is_empty() {
            return Ok(String::new());
        }
        let mut clauses = Vec::new();
        for sort in sorts {
            let col = self.sort_operand(resource, sort)?;
            let dir = if sort.descending { "DESC" } else { "ASC" };
            clauses.push(format!("{col} {dir}{}", self.null_order(sort)));
        }
        Ok(format!(" ORDER BY {}", clauses.join(", ")))
    }

    pub fn compile_keyset_cursor(
        &mut self,
        resource: &ResourceDef,
        cursor: &KeysetCursor,
        sorts: &[Sort],
    ) -> Result<String> {
        // This API accepts an unsealed, caller-built cursor. Its effective sort has
        // client field visibility, unlike the Runtime's authenticated cursor path.
        let sorts = ash_core::keyset_sort(
            resource,
            ash_core::plan_client_sort(
                resource,
                self.actor.as_ref(),
                ash_core::ClientExpr::new(sorts.to_vec()),
            )?,
        );
        let values = ash_core::keyset_values(resource, cursor, &sorts);
        let filter = ash_core::build_keyset_filter(resource, &sorts, &values, true)
            .ok_or_else(|| Error::Invalid("keyset cursor requires an effective sort".into()))?;
        let filter = ash_core::plan_filter(
            resource,
            self.actor.as_ref(),
            self.tenant.as_deref(),
            ash_core::TrustedExpr::Filter(filter),
        )?;
        self.compile_filter(resource, &filter)
    }

    pub fn compile_select(
        &mut self,
        resource: &ResourceDef,
        query: &CompiledQuery,
    ) -> Result<CompiledSql> {
        if query.distinct_on.is_some() {
            self.compile_distinct(resource, query)
        } else {
            self.compile_select_internal(resource, query, None)
        }
    }

    pub fn compile_select_with_cursor(
        &mut self,
        resource: &ResourceDef,
        query: &CompiledQuery,
        cursor: Option<&KeysetCursor>,
    ) -> Result<CompiledSql> {
        let mut query = query.clone();
        if cursor.is_some() {
            query.sort = ash_core::keyset_sort(
                resource,
                ash_core::plan_client_sort(
                    resource,
                    query.actor.as_ref(),
                    ash_core::ClientExpr::new(query.sort),
                )?,
            );
        }
        if query.distinct_on.is_some() && cursor.is_some() {
            return Err(Error::Invalid(
                "distinct_on requires Runtime-sealed cursors".into(),
            ));
        }
        if query.distinct_on.is_some() {
            return self.compile_distinct(resource, &query);
        }
        self.compile_select_internal(resource, &query, cursor)
    }

    fn compile_select_internal(
        &mut self,
        resource: &ResourceDef,
        query: &CompiledQuery,
        cursor: Option<&KeysetCursor>,
    ) -> Result<CompiledSql> {
        query.validate_data_layer(resource, self.data_layer_kind())?;
        query.validate_calculations(resource)?;
        self.calc_args = query.calculation_args.clone();
        self.tenant = query.tenant.clone();
        self.actor = query.actor.clone();
        self.context = query.context.clone();

        // The aggregates over each relationship, together: those that can share a subquery.
        let mut groups: Vec<(&ash_core::RelationshipDef, Vec<&AggregateDef>)> = Vec::new();
        let mut inline: Vec<&AggregateDef> = Vec::new();
        for agg_name in &query.aggregates {
            let agg = resource.aggregate(agg_name).ok_or_else(|| {
                Error::Invalid(format!(
                    "unknown aggregate `{agg_name}` on {}",
                    resource.name
                ))
            })?;
            let rel = resource.relationship(agg.relationship).ok_or_else(|| {
                Error::Invalid(format!("unknown relationship `{}`", agg.relationship))
            })?;
            let agg_env = TemplateEnv::empty()
                .with_actor(self.actor.as_ref())
                .with_tenant(self.tenant.as_deref())
                .with_context(&self.context);
            if self.force_inline_aggregates
                || matches!(agg.kind, AggregateKind::First { .. })
                || ash_core::field_read_condition_with_env(resource, agg.name, &agg_env)?.is_some()
            {
                inline.push(agg);
            } else {
                match groups.iter_mut().find(|(r, _)| r.name == rel.name) {
                    Some((_, aggs)) => aggs.push(agg),
                    None => groups.push((rel, vec![agg])),
                }
            }
        }
        if !groups.is_empty() {
            return self
                .compile_select_with_aggregate_groups(resource, query, cursor, &groups, &inline);
        }

        let mut sql = String::from("SELECT ");
        let mut select_items = Vec::new();

        for attr in resource
            .attributes
            .iter()
            .filter(|attr| query.reads(resource, attr))
        {
            select_items.push(ident(self.dialect, attr.name)?);
        }

        for calc_name in &query.calculations {
            let calc = resource.calculation(calc_name).ok_or_else(|| {
                Error::Invalid(format!(
                    "unknown calculation `{calc_name}` on {}",
                    resource.name
                ))
            })?;
            // Only Rust computes this, from the record once it's read.
            if calc.is_custom() {
                continue;
            }
            let expr_sql = self.select_calculation(resource, calc, query)?;
            let alias = ident(self.dialect, calc.name)?;
            select_items.push(format!("{expr_sql} AS {alias}"));
        }

        for agg_name in &query.aggregates {
            let agg = resource.aggregate(agg_name).ok_or_else(|| {
                Error::Invalid(format!(
                    "unknown aggregate `{agg_name}` on {}",
                    resource.name
                ))
            })?;
            let agg_sql = if query.needs_trusted_value(agg.name) {
                self.compile_aggregate(resource, agg)?
            } else {
                self.projected_aggregate(resource, agg)?
            };
            let alias = ident(self.dialect, agg.name)?;
            select_items.push(format!("{agg_sql} AS {alias}"));
            if matches!(
                agg.kind,
                AggregateKind::First { .. } | AggregateKind::Sum { .. }
            ) {
                let projected = self.projected_aggregate(resource, agg)?;
                let alias = ident(
                    self.dialect,
                    &ash_core::derived::projected_column(resource, agg.name),
                )?;
                select_items.push(format!("{projected} AS {alias}"));
            }
        }

        if self.per_key.is_some() && !self.force_inline_aggregates {
            // Each key's rows in the read's order, through the lateral join.
            let order = self.compile_sort(resource, &query.sort)?;
            select_items.push(format!(
                "row_number() OVER ({}) AS \"__ash_row\"",
                order.trim()
            ));
        }

        sql.push_str(&select_items.join(", "));
        sql.push_str(" FROM ");
        sql.push_str(&self.table(resource)?);

        let mut where_clauses = Vec::new();

        if let Some(filter) = &query.filter {
            where_clauses.push(self.compile_filter(resource, filter)?);
        }

        if let Some(c) = cursor {
            where_clauses.push(self.compile_keyset_cursor(resource, c, &query.sort)?);
        }

        if let Some(per_key) = self.per_key.take() {
            where_clauses.push(per_key);
        }

        if !where_clauses.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&where_clauses.join(" AND "));
        }

        let all_sorts = query.sort.clone();
        sql.push_str(&self.compile_sort(resource, &all_sorts)?);

        if let Some(limit) = query.limit {
            sql.push_str(" LIMIT ");
            let p = self.push_param(Value::Int(limit as i64));
            sql.push_str(&p);
        }

        if let Some(offset) = query.offset {
            sql.push_str(" OFFSET ");
            let p = self.push_param(Value::Int(offset as i64));
            sql.push_str(&p);
        }

        self.append_lock(query, &mut sql)?;
        Ok(CompiledSql::new(sql, self.params.clone()))
    }

    /// The read with each relationship's aggregates computed once, together, as ash_sql
    /// loads them: the records the query selects, sorted and paged, as a subquery, with one
    /// subquery per relationship joined to it, laterally or grouped by the dialect's
    /// [`AggregateStrategy`]. The rows come back in the query's order.
    ///
    /// ```sql
    /// SELECT "__ash_s".*, "__ash_aggs_trips"."trips_completed", …
    /// FROM (SELECT …, <sort> AS "__ash_sort_0" FROM cabs WHERE … ORDER BY "__ash_sort_0" LIMIT n) AS "__ash_s"
    /// LEFT JOIN LATERAL (SELECT COUNT(*) FILTER (WHERE d.status = $1) AS "trips_completed", …
    ///                    FROM trips AS d WHERE d.cab_id = "__ash_s".id) AS "__ash_aggs_trips" ON TRUE
    /// ORDER BY "__ash_s"."__ash_sort_0"
    /// ```
    fn compile_select_with_aggregate_groups(
        &mut self,
        resource: &ResourceDef,
        query: &CompiledQuery,
        cursor: Option<&KeysetCursor>,
        groups: &[(&ash_core::RelationshipDef, Vec<&AggregateDef>)],
        inline: &[&AggregateDef],
    ) -> Result<CompiledSql> {
        let source = ident(self.dialect, "__ash_s")?;

        // The records: what's selected, the keys the aggregates join on, the sort.
        let mut items = Vec::new();
        for attr in resource.attributes {
            let joins_on = groups
                .iter()
                .any(|(rel, _)| rel.source_columns().contains(&attr.name));
            if query.reads(resource, attr) || joins_on {
                items.push(ident(self.dialect, attr.name)?);
            }
        }
        for calc_name in &query.calculations {
            let calc = resource.calculation(calc_name).ok_or_else(|| {
                Error::Invalid(format!(
                    "unknown calculation `{calc_name}` on {}",
                    resource.name
                ))
            })?;
            // Only Rust computes this, from the record once it's read.
            if calc.is_custom() {
                continue;
            }
            let expr_sql = self.select_calculation(resource, calc, query)?;
            items.push(format!("{expr_sql} AS {}", ident(self.dialect, calc.name)?));
        }
        for agg in inline {
            let agg_sql = if query.needs_trusted_value(agg.name) {
                self.compile_aggregate(resource, agg)?
            } else {
                self.projected_aggregate(resource, agg)?
            };
            items.push(format!("{agg_sql} AS {}", ident(self.dialect, agg.name)?));
            if matches!(
                agg.kind,
                AggregateKind::First { .. } | AggregateKind::Sum { .. }
            ) {
                let projected = self.projected_aggregate(resource, agg)?;
                let alias = ident(
                    self.dialect,
                    &ash_core::derived::projected_column(resource, agg.name),
                )?;
                items.push(format!("{projected} AS {alias}"));
            }
        }
        let sorts = query.sort.clone();
        let mut order = Vec::new();
        for (i, sort) in sorts.iter().enumerate() {
            let alias = ident(self.dialect, &format!("__ash_sort_{i}"))?;
            items.push(format!("{} AS {alias}", self.sort_operand(resource, sort)?));
            let dir = if sort.descending { "DESC" } else { "ASC" };
            order.push((alias, format!("{dir}{}", self.null_order(sort))));
        }

        let mut inner = format!("SELECT {} FROM {}", items.join(", "), self.table(resource)?);
        let mut where_clauses = Vec::new();
        if let Some(filter) = &query.filter {
            where_clauses.push(self.compile_filter(resource, filter)?);
        }
        if let Some(c) = cursor {
            where_clauses.push(self.compile_keyset_cursor(resource, c, &query.sort)?);
        }
        let per_key = self.per_key.take();
        if let Some(per_key) = &per_key {
            where_clauses.push(per_key.clone());
        }
        if !where_clauses.is_empty() {
            inner.push_str(" WHERE ");
            inner.push_str(&where_clauses.join(" AND "));
        }
        if !order.is_empty() {
            let by: Vec<String> = order
                .iter()
                .map(|(alias, dir)| format!("{alias} {dir}"))
                .collect();
            inner.push_str(&format!(" ORDER BY {}", by.join(", ")));
        }
        if let Some(limit) = query.limit {
            let p = self.push_param(Value::Int(limit as i64));
            inner.push_str(&format!(" LIMIT {p}"));
        }
        if let Some(offset) = query.offset {
            let p = self.push_param(Value::Int(offset as i64));
            inner.push_str(&format!(" OFFSET {p}"));
        }

        // Each relationship's aggregates, joined.
        let mut columns = vec![format!("{source}.*")];
        if per_key.is_some() {
            let by: Vec<String> = order
                .iter()
                .map(|(alias, dir)| format!("{source}.{alias} {dir}"))
                .collect();
            let over = if by.is_empty() {
                String::new()
            } else {
                format!("ORDER BY {}", by.join(", "))
            };
            columns.push(format!("row_number() OVER ({over}) AS \"__ash_row\""));
        }
        let mut joins = Vec::new();
        for (rel, aggs) in groups {
            let (join, values) =
                self.compile_aggregate_group(resource, query, rel, aggs, &source)?;
            joins.push(join);
            columns.extend(values);
        }

        self.append_lock(query, &mut inner)?;
        let mut sql = format!(
            "SELECT {} FROM ({inner}) AS {source} {}",
            columns.join(", "),
            joins.join(" ")
        );
        if !order.is_empty() {
            let by: Vec<String> = order
                .iter()
                .map(|(alias, dir)| format!("{source}.{alias} {dir}"))
                .collect();
            sql.push_str(&format!(" ORDER BY {}", by.join(", ")));
        }
        if let Some(err) = self.invalid_param.take() {
            return Err(err);
        }
        Ok(CompiledSql::new(sql, self.params.clone()))
    }

    /// The join computing `aggs`, all over `rel`, for the records `source` names, and
    /// the columns that read each from it, as the aggregate's name.
    fn compile_aggregate_group(
        &mut self,
        resource: &ResourceDef,
        query: &CompiledQuery,
        rel: &ash_core::RelationshipDef,
        aggs: &[&AggregateDef],
        source: &str,
    ) -> Result<(String, Vec<String>)> {
        let strategy = self.dialect.aggregate_strategy();
        let dest = (rel.destination)();
        let dest_alias = ident(self.dialect, &format!("__ash_agg_{}", rel.name))?;
        let group_alias = ident(self.dialect, &format!("__ash_aggs_{}", rel.name))?;

        // What each aggregate computes, over the relationship's rows.
        let mut computed = Vec::new();
        for agg in aggs {
            let value = match &agg.kind {
                AggregateKind::Count => {
                    let filter =
                        match self.compile_agg_filter_expr(dest, &dest_alias, agg.filter)? {
                            Some(condition) => format!(" FILTER (WHERE {condition})"),
                            None => String::new(),
                        };
                    format!("COUNT(*){filter}")
                }
                AggregateKind::Exists => {
                    let filter =
                        match self.compile_agg_filter_expr(dest, &dest_alias, agg.filter)? {
                            Some(condition) => format!(" FILTER (WHERE {condition})"),
                            None => String::new(),
                        };
                    format!("COUNT(*){filter} > 0")
                }
                AggregateKind::Sum { field } => {
                    let operand = if query.needs_trusted_value(agg.name) {
                        format!("{dest_alias}.{}", column(self.dialect, dest, field)?)
                    } else {
                        self.projected_source(dest, field, &dest_alias)?
                    };
                    let filter =
                        match self.compile_agg_filter_expr(dest, &dest_alias, agg.filter)? {
                            Some(condition) => format!(" FILTER (WHERE {condition})"),
                            None => String::new(),
                        };
                    format!("SUM({operand}){filter}")
                }
                AggregateKind::First { .. } => {
                    return Err(Error::Invalid(format!(
                        "aggregate `{}` can't be grouped",
                        agg.name
                    )));
                }
            };
            computed.push(format!("{value} AS {}", ident(self.dialect, agg.name)?));
            if let AggregateKind::Sum { field } = agg.kind {
                let operand = self.projected_source(dest, field, &dest_alias)?;
                let filter = match self.compile_agg_filter_expr(dest, &dest_alias, agg.filter)? {
                    Some(condition) => format!(" FILTER (WHERE {condition})"),
                    None => String::new(),
                };
                let alias = ident(
                    self.dialect,
                    &ash_core::derived::projected_column(resource, agg.name),
                )?;
                computed.push(format!("SUM({operand}){filter} AS {alias}"));
            }
        }

        // The relationship's rows: the destination, through the join resource for a
        // many_to_many, as the destination's primary read (and the join's) returns them to
        // the query's actor.
        let dest_table = self.table(dest)?;
        let mut from = format!("{dest_table} AS {dest_alias}");
        let mut conditions = Vec::new();
        // The record's key and the related rows' key it matches, column by column.
        let mut keys: Vec<(String, String)> = Vec::new();
        match rel.kind {
            RelKind::ManyToMany => {
                let through = rel.through.ok_or_else(|| {
                    Error::Invalid(format!(
                        "many_to_many relationship `{}` must specify a join resource",
                        rel.name
                    ))
                })?();
                let join_alias = ident(self.dialect, &format!("__ash_agg_join_{}", rel.name))?;
                let source_on_join = ident(
                    self.dialect,
                    rel.source_attribute_on_join_resource
                        .unwrap_or(rel.source_attribute),
                )?;
                let dest_on_join = ident(
                    self.dialect,
                    rel.destination_attribute_on_join_resource
                        .unwrap_or(rel.destination_attribute),
                )?;
                let dest_attr = ident(self.dialect, rel.destination_attribute)?;
                from.push_str(&format!(
                    " JOIN {} AS {join_alias} ON {dest_alias}.{dest_attr} = {join_alias}.{dest_on_join}",
                    self.table(through)?
                ));
                if let Some(compiled) = self.compile_related_read_filter(through, &join_alias)? {
                    conditions.push(compiled);
                }
                keys.push((
                    ident(self.dialect, rel.source_attribute)?,
                    format!("{join_alias}.{source_on_join}"),
                ));
            }
            _ => {
                for (source_col, dest_col) in
                    rel.source_columns().iter().zip(rel.destination_columns())
                {
                    keys.push((
                        ident(self.dialect, source_col)?,
                        format!("{dest_alias}.{}", column(self.dialect, dest, dest_col)?),
                    ));
                }
            }
        }
        if let Some(compiled) = self.compile_related_read_filter(dest, &dest_alias)? {
            conditions.push(compiled);
        }

        let join = match strategy {
            AggregateStrategy::Lateral => {
                for (source_col, related) in &keys {
                    conditions.push(format!("{related} = {source}.{source_col}"));
                }
                format!(
                    "LEFT JOIN LATERAL (SELECT {} FROM {from} WHERE {}) AS {group_alias} ON TRUE",
                    computed.join(", "),
                    conditions.join(" AND ")
                )
            }
            AggregateStrategy::Grouped => {
                let mut select = Vec::new();
                let mut on = Vec::new();
                for (i, (source_col, related)) in keys.iter().enumerate() {
                    let key = ident(self.dialect, &format!("__ash_key_{i}"))?;
                    select.push(format!("{related} AS {key}"));
                    on.push(format!("{group_alias}.{key} = {source}.{source_col}"));
                }
                select.extend(computed);
                let related: Vec<&str> = keys.iter().map(|(_, related)| related.as_str()).collect();
                let mut subquery = format!("SELECT {} FROM {from}", select.join(", "));
                if !conditions.is_empty() {
                    subquery.push_str(&format!(" WHERE {}", conditions.join(" AND ")));
                }
                subquery.push_str(&format!(" GROUP BY {}", related.join(", ")));
                format!(
                    "LEFT JOIN ({subquery}) AS {group_alias} ON {}",
                    on.join(" AND ")
                )
            }
        };

        // A grouped join finds no group for a record with no related rows: none counted.
        let mut values = Vec::new();
        for agg in aggs {
            let name = ident(self.dialect, agg.name)?;
            let value = format!("{group_alias}.{name}");
            let value = match (&agg.kind, strategy) {
                (AggregateKind::Count, AggregateStrategy::Grouped) => {
                    format!("COALESCE({value}, 0)")
                }
                (AggregateKind::Exists, AggregateStrategy::Grouped) => {
                    format!("COALESCE({value}, {})", self.dialect.boolean_literal(false))
                }
                (AggregateKind::Sum { .. }, _) => self.dialect.cast_expression(agg.ty, &value),
                _ => value,
            };
            values.push(format!("{value} AS {name}"));
            if matches!(agg.kind, AggregateKind::Sum { .. }) {
                let alias = ident(
                    self.dialect,
                    &ash_core::derived::projected_column(resource, agg.name),
                )?;
                let value = self
                    .dialect
                    .cast_expression(agg.ty, &format!("{group_alias}.{alias}"));
                values.push(format!("{value} AS {alias}"));
            }
        }
        Ok((join, values))
    }

    /// `query` run once for each of `keys`, in one statement, as AshPostgres loads a
    /// relationship with a lateral join: each key's rows filtered, sorted, limited and
    /// offset on their own. Each row carries its key's place in `keys`, from 1, as
    /// `"__ash_ord"`, and the rows come back key by key, each key's in the read's order.
    ///
    /// ```sql
    /// SELECT "__ash_k"."ord" AS "__ash_ord", "__ash_d".*
    /// FROM unnest($1) WITH ORDINALITY AS "__ash_k"("key", "ord")
    /// CROSS JOIN LATERAL (SELECT …, row_number() OVER (ORDER BY …) AS "__ash_row" FROM trips
    ///                     WHERE … AND "cab_id" = "__ash_k"."key" ORDER BY … LIMIT 3) AS "__ash_d"
    /// ORDER BY "__ash_k"."ord", "__ash_d"."__ash_row"
    /// ```
    pub fn compile_select_per_key(
        &mut self,
        resource: &ResourceDef,
        query: &CompiledQuery,
        by: &ash_core::PerKey<'_>,
        keys: Vec<Value>,
    ) -> Result<CompiledSql> {
        // The join resource's filter compiles before the read does, as the same actor.
        self.tenant = query.tenant.clone();
        self.actor = query.actor.clone();
        self.context = query.context.clone();
        let key_ty = match by {
            ash_core::PerKey::Attribute(field) => resource.attribute(field).map(|attr| attr.ty),
            ash_core::PerKey::Through {
                resource: through,
                source,
                ..
            } => through.attribute(source).map(|attr| attr.ty),
        };
        let param = self.push_list_param(keys);
        let param = match key_ty {
            Some(ty) => self.dialect.cast_list_param(ty, &param),
            None => param,
        };
        let key = "\"__ash_k\".\"key\"";
        // A binary key is bound as base64 text, as a binary value is, and decoded to compare.
        let key = match key_ty {
            Some(ty @ AttrType::Binary) => self.dialect.cast_param(ty, key),
            _ => key.to_string(),
        };
        let condition = match by {
            ash_core::PerKey::Attribute(field) => {
                format!("{} = {key}", column(self.dialect, resource, field)?)
            }
            ash_core::PerKey::Through {
                resource: through,
                filter,
                source,
                destination,
                attribute,
            } => {
                let join = ident(self.dialect, "__ash_j")?;
                let mut links = format!(
                    "SELECT {join}.{} FROM {} AS {join} WHERE {join}.{} = {key}",
                    column(self.dialect, through, destination)?,
                    self.table(through)?,
                    column(self.dialect, through, source)?,
                );
                if let Some(filter) = filter {
                    links.push_str(&format!(
                        " AND {}",
                        self.compile_filter_scoped(through, filter, Some(&join))?
                    ));
                }
                format!(
                    "{} IN ({links})",
                    column(self.dialect, resource, attribute)?
                )
            }
        };
        self.per_key = Some(condition);
        let inner = self.compile_select(resource, query);
        self.per_key = None;
        let inner = inner?.sql;
        let sql = format!(
            "SELECT \"__ash_k\".\"ord\" AS \"__ash_ord\", \"__ash_d\".* FROM unnest({param}) WITH ORDINALITY AS \"__ash_k\"(\"key\", \"ord\") \
             CROSS JOIN LATERAL ({inner}) AS \"__ash_d\" ORDER BY \"__ash_k\".\"ord\", \"__ash_d\".\"__ash_row\""
        );
        if let Some(err) = self.invalid_param.take() {
            return Err(err);
        }
        Ok(CompiledSql::new(sql, self.params.clone()))
    }

    /// `SELECT COUNT(*)` of the records `query` would return: its filter, and its limit
    /// and offset if it has them. Sort, calculations and aggregates don't change how many.
    pub fn compile_count(
        &mut self,
        resource: &ResourceDef,
        query: &CompiledQuery,
    ) -> Result<CompiledSql> {
        if query.lock.is_some() {
            return Err(Error::Invalid(
                "row locks require a record read, not a count".into(),
            ));
        }
        query.validate_data_layer(resource, self.data_layer_kind())?;
        query.validate_calculations(resource)?;
        self.calc_args = query.calculation_args.clone();
        self.tenant = query.tenant.clone();
        self.actor = query.actor.clone();
        self.context = query.context.clone();
        if query.distinct_on.is_some() {
            let mut counted = query.clone();
            counted.lock = None;
            let compiled = self.compile_distinct(resource, &counted)?;
            return Ok(CompiledSql::new(
                format!("SELECT COUNT(*) FROM ({}) AS counted", compiled.sql),
                compiled.params,
            ));
        }
        let mut from = self.table(resource)?;
        if let Some(filter) = &query.filter {
            from.push_str(" WHERE ");
            from.push_str(&self.compile_filter(resource, filter)?);
        }
        let sql = if query.limit.is_none() && query.offset.is_none() {
            format!("SELECT COUNT(*) FROM {from}")
        } else {
            let mut page = format!("SELECT 1 FROM {from}");
            if let Some(limit) = query.limit {
                let p = self.push_param(Value::Int(limit as i64));
                page.push_str(&format!(" LIMIT {p}"));
            }
            if let Some(offset) = query.offset {
                if query.limit.is_none() {
                    // SQLite takes an offset only after a limit; -1 is no limit.
                    let p = self.push_param(Value::Int(-1));
                    page.push_str(&format!(" LIMIT {p}"));
                }
                let p = self.push_param(Value::Int(offset as i64));
                page.push_str(&format!(" OFFSET {p}"));
            }
            format!("SELECT COUNT(*) FROM ({page}) AS counted")
        };
        Ok(CompiledSql::new(sql, self.params.clone()))
    }

    /// An update as one statement, as AshPostgres runs an atomic update:
    ///
    /// ```sql
    /// UPDATE t SET a = s.new_a, ...
    /// FROM (SELECT pk, <new a> AS new_a, ...,
    ///         CASE WHEN <condition> THEN ash_raise_error(<which, and the row>) ... END AS check
    ///       FROM t WHERE <query> LIMIT n FOR UPDATE) AS s
    /// WHERE t.pk = s.pk AND s.check IS NULL
    /// RETURNING t.*
    /// ```
    ///
    /// The subquery locks each record and computes everything from it as it is then, so
    /// no write slips in between; a condition that holds raises its error from the
    /// statement, through the database's `ash_raise_error` function.
    pub fn compile_atomic_update(
        &mut self,
        resource: &ResourceDef,
        query: &CompiledQuery,
        update: &AtomicUpdate,
    ) -> Result<CompiledSql> {
        self.tenant = query.tenant.clone();
        self.actor = query.actor.clone();
        self.context = query.context.clone();
        let pk = resource
            .primary_key()
            .ok_or(Error::NoPrimaryKey(resource.name))?;
        let pk_col = ident(self.dialect, pk.name)?;
        let table = self.table(resource)?;

        let mut items = vec![pk_col.clone()];
        let mut sets = Vec::new();
        for (i, (field, expr)) in update.set.iter().enumerate() {
            let attr = resource.attribute(field).ok_or_else(|| {
                Error::Invalid(format!("unknown attribute `{field}` on {}", resource.name))
            })?;
            let value =
                self.compile_expr_scoped(resource, expr, None, Some(attr.ty), SqlPosition::Value)?;
            items.push(format!(
                "{} AS \"__ash_set_{i}\"",
                self.dialect.cast_expression(attr.ty, &value)
            ));
            sets.push(format!(
                "{} = __ash_s.\"__ash_set_{i}\"",
                ident(self.dialect, field)?
            ));
        }
        if sets.is_empty() {
            return Err(Error::Invalid(format!(
                "an atomic update of {} sets nothing",
                resource.name
            )));
        }
        items.extend(self.atomic_check(resource, &update.conditions)?);
        let subquery = self.atomic_subquery(resource, query, &table, &items)?;

        let mut sql = format!(
            "UPDATE {table} AS __ash_t SET {} FROM ({subquery}) AS __ash_s WHERE __ash_t.{pk_col} = __ash_s.{pk_col}",
            sets.join(", ")
        );
        if !update.conditions.is_empty() {
            sql.push_str(" AND __ash_s.\"__ash_check\" IS NULL");
        }
        sql.push_str(" RETURNING ");
        sql.push_str(self.dialect.returning_updated());
        if let Some(err) = self.invalid_param.take() {
            return Err(err);
        }
        Ok(CompiledSql::new(sql, self.params.clone()))
    }

    /// A destroy as one statement, as AshPostgres runs `destroy_query`: like
    /// [`compile_atomic_update`](Self::compile_atomic_update), the records `query` selects
    /// locked and checked against `conditions` in a subquery, then deleted, returning
    /// what they held.
    ///
    /// ```sql
    /// DELETE FROM t AS __ash_t
    /// USING (SELECT pk, CASE WHEN <fails> THEN ash_raise_error(..) ELSE NULL END AS "__ash_check"
    ///        FROM t WHERE <filter> LIMIT n FOR UPDATE) AS __ash_s
    /// WHERE __ash_t.pk = __ash_s.pk AND __ash_s."__ash_check" IS NULL
    /// RETURNING __ash_t.*
    /// ```
    pub fn compile_atomic_destroy(
        &mut self,
        resource: &ResourceDef,
        query: &CompiledQuery,
        conditions: &[AtomicCondition],
    ) -> Result<CompiledSql> {
        self.tenant = query.tenant.clone();
        self.actor = query.actor.clone();
        self.context = query.context.clone();
        let pk = resource
            .primary_key()
            .ok_or(Error::NoPrimaryKey(resource.name))?;
        let pk_col = ident(self.dialect, pk.name)?;
        let table = self.table(resource)?;

        let mut items = vec![pk_col.clone()];
        items.extend(self.atomic_check(resource, conditions)?);
        let subquery = self.atomic_subquery(resource, query, &table, &items)?;

        let checked = if conditions.is_empty() {
            ""
        } else {
            " AND __ash_s.\"__ash_check\" IS NULL"
        };
        let sql = if self.dialect.deletes_using() {
            format!(
                "DELETE FROM {table} AS __ash_t USING ({subquery}) AS __ash_s WHERE __ash_t.{pk_col} = __ash_s.{pk_col}{checked} RETURNING __ash_t.*"
            )
        } else {
            let checked = checked.trim_start_matches(" AND ");
            let checked = if checked.is_empty() {
                String::new()
            } else {
                format!(" WHERE {checked}")
            };
            format!(
                "DELETE FROM {table} WHERE {pk_col} IN (SELECT __ash_s.{pk_col} FROM ({subquery}) AS __ash_s{checked}) RETURNING *"
            )
        };
        if let Some(err) = self.invalid_param.take() {
            return Err(err);
        }
        Ok(CompiledSql::new(sql, self.params.clone()))
    }

    /// The `"__ash_check"` column of an atomic statement's subquery: null when no condition
    /// holds, else raised through `ash_raise_error` with the first that does, by index,
    /// and the record's values it reports. `None` without conditions.
    fn atomic_check(
        &mut self,
        resource: &ResourceDef,
        conditions: &[AtomicCondition],
    ) -> Result<Option<String>> {
        if conditions.is_empty() {
            return Ok(None);
        }
        let mut check = String::from("CASE");
        for (i, condition) in conditions.iter().enumerate() {
            let when = self.compile_expr_scoped(
                resource,
                &condition.fails_when,
                None,
                None,
                SqlPosition::Predicate,
            )?;
            let mut row = Vec::new();
            for name in &condition.reports {
                let key = self.push_param(Value::String(name.clone()));
                row.push(format!("{key}::text, {}", ident(self.dialect, name)?));
            }
            check.push_str(&format!(
                " WHEN {when} THEN ash_raise_error(jsonb_build_object('condition', {i}, 'row', jsonb_build_object({})))",
                row.join(", ")
            ));
        }
        check.push_str(" ELSE NULL END");
        Ok(Some(format!("{check} AS \"__ash_check\"")))
    }

    /// The subquery an atomic statement runs over: `items` from the records `query`
    /// selects, locked.
    fn atomic_subquery(
        &mut self,
        resource: &ResourceDef,
        query: &CompiledQuery,
        table: &str,
        items: &[String],
    ) -> Result<String> {
        let mut subquery = format!("SELECT {} FROM {table}", items.join(", "));
        if let Some(filter) = &query.filter {
            subquery.push_str(" WHERE ");
            subquery.push_str(&self.compile_filter(resource, filter)?);
        }
        if let Some(limit) = query.limit {
            let p = self.push_param(Value::Int(limit as i64));
            subquery.push_str(&format!(" LIMIT {p}"));
        }
        subquery.push_str(self.dialect.lock_clause());
        Ok(subquery)
    }

    pub fn compile_insert(
        &mut self,
        resource: &ResourceDef,
        fields: &FieldMap,
    ) -> Result<CompiledSql> {
        let table = self.table(resource)?;
        let mut col_names = Vec::new();
        let mut placeholders = Vec::new();

        for attr in resource.attributes {
            if let Some(val) = fields.get(attr.name) {
                // A key the database assigns is left out, for it to assign.
                if attr.primary_key && val.is_null() {
                    continue;
                }
                col_names.push(ident(self.dialect, attr.name)?);
                placeholders.push(self.bind_typed(attr.ty, val.clone()));
            }
        }

        // Nothing given, as for a record of only a key the database assigns: every
        // column its default.
        let mut sql = if col_names.is_empty() {
            format!("INSERT INTO {table} DEFAULT VALUES")
        } else {
            format!(
                "INSERT INTO {table} ({}) VALUES ({})",
                col_names.join(", "),
                placeholders.join(", ")
            )
        };

        if self.dialect.supports_returning() {
            sql.push_str(" RETURNING *");
        }

        Ok(CompiledSql::new(sql, self.params.clone()))
    }

    pub fn compile_bulk_insert(
        &mut self,
        resource: &ResourceDef,
        rows: &[(Value, FieldMap)],
    ) -> Result<CompiledSql> {
        if rows.is_empty() {
            return Ok(CompiledSql::new(String::new(), Vec::new()));
        }
        let table = self.table(resource)?;

        // A key the database assigns is left out, for it to assign.
        let assigned = rows.iter().all(|(id, fields)| {
            id.is_null()
                && resource
                    .primary_key()
                    .is_none_or(|pk| fields.get(pk.name).is_none_or(Value::is_null))
        });
        let mut col_names = Vec::new();
        let mut attrs = Vec::new();
        for attr in resource.attributes {
            if attr.primary_key && assigned {
                continue;
            }
            col_names.push(ident(self.dialect, attr.name)?);
            attrs.push(attr);
        }

        let mut row_placeholders = Vec::with_capacity(rows.len());
        for (id, fields) in rows {
            let mut placeholders = Vec::with_capacity(attrs.len());
            for attr in &attrs {
                let val = if attr.primary_key {
                    fields
                        .get(attr.name)
                        .filter(|v| !v.is_null())
                        .cloned()
                        .unwrap_or_else(|| id.clone())
                } else {
                    fields.get(attr.name).cloned().unwrap_or(Value::Null)
                };
                // A row whose key the database assigns, among rows given theirs.
                if attr.assigned_on_insert() && val.is_null() {
                    placeholders.push(self.dialect.assigned_key_value().to_string());
                    continue;
                }
                placeholders.push(self.bind_typed(attr.ty, val));
            }
            row_placeholders.push(format!("({})", placeholders.join(", ")));
        }

        let mut sql = format!(
            "INSERT INTO {table} ({}) VALUES {}",
            col_names.join(", "),
            row_placeholders.join(", ")
        );

        if self.dialect.supports_returning() {
            sql.push_str(" RETURNING *");
        }

        Ok(CompiledSql::new(sql, self.params.clone()))
    }

    pub fn compile_update(
        &mut self,
        resource: &ResourceDef,
        id: Value,
        fields: &FieldMap,
    ) -> Result<CompiledSql> {
        let pk = resource
            .primary_key()
            .ok_or(Error::NoPrimaryKey(resource.name))?;
        let table = self.table(resource)?;

        let protected = ash_core::CredentialVersionRule::update(resource, fields);
        let mut set_clauses = Vec::new();
        for attr in resource.attributes {
            if attr.primary_key {
                continue;
            }
            if let Some((_, expr)) = protected.set.iter().find(|(name, _)| name == attr.name) {
                let col = ident(self.dialect, attr.name)?;
                let value = self.compile_expr_scoped(
                    resource,
                    expr,
                    None,
                    Some(attr.ty),
                    SqlPosition::Value,
                )?;
                set_clauses.push(format!("{col} = {value}"));
            }
        }

        if set_clauses.is_empty() {
            let pk_col = ident(self.dialect, pk.name)?;
            set_clauses.push(format!("{pk_col} = {pk_col}"));
        }

        let pk_col = ident(self.dialect, pk.name)?;
        let pk_param = self.bind_typed(pk.ty, id);

        let mut sql = format!(
            "UPDATE {table} SET {} WHERE {pk_col} = {pk_param}",
            set_clauses.join(", ")
        );
        sql.push_str(&self.tenant_condition(resource, None)?);

        if self.dialect.supports_returning() {
            sql.push_str(" RETURNING *");
        }

        Ok(CompiledSql::new(sql, self.params.clone()))
    }

    /// Updates `rows` in one statement, each row writing only the `columns` it sets:
    /// `UPDATE t SET c = v.c, d = CASE WHEN v.set_d THEN v.d ELSE t.d END, … FROM (VALUES …)
    /// AS v(…) WHERE t.pk = v.pk RETURNING t.*`. A column every row sets is written
    /// outright; one only some rows set carries a flag per row, so a row that doesn't set
    /// it keeps what's stored, whatever was written there since it was read. For dialects
    /// with `VALUES` column aliases and `RETURNING` (Postgres).
    pub fn compile_bulk_update(
        &mut self,
        resource: &ResourceDef,
        columns: &[&str],
        rows: &[(Value, &FieldMap)],
    ) -> Result<CompiledSql> {
        let pk = resource
            .primary_key()
            .ok_or(Error::NoPrimaryKey(resource.name))?;
        let table = self.table(resource)?;
        let pk_col = ident(self.dialect, pk.name)?;
        let mut aliases = vec![pk_col.clone()];
        let mut set_clauses = Vec::with_capacity(columns.len());
        // Each column's attribute, and whether only some rows set it.
        let mut types = Vec::with_capacity(columns.len());
        for (i, column) in columns.iter().enumerate() {
            let attr = resource.attribute(column).ok_or_else(|| {
                Error::Invalid(format!("{} has no attribute {column}", resource.name))
            })?;
            let col = ident(self.dialect, attr.name)?;
            let partial = rows
                .iter()
                .any(|(_, fields)| !fields.contains_key(attr.name));
            if partial {
                let flag = ident(self.dialect, &format!("__ash_set_{i}"))?;
                set_clauses.push(format!(
                    "{col} = CASE WHEN \"v\".{flag} THEN \"v\".{col} ELSE {table}.{col} END"
                ));
                aliases.push(flag);
            } else {
                set_clauses.push(format!("{col} = \"v\".{col}"));
            }
            aliases.push(col);
            types.push((attr.name, attr.ty, partial));
        }
        let mut values = Vec::with_capacity(rows.len());
        for (id, fields) in rows {
            let mut tuple = vec![self.bind_typed(pk.ty, id.clone())];
            for (name, ty, partial) in &types {
                if *partial {
                    tuple.push(
                        if fields.contains_key(*name) {
                            "TRUE"
                        } else {
                            "FALSE"
                        }
                        .to_string(),
                    );
                }
                let value = fields.get(*name).cloned().unwrap_or(Value::Null);
                tuple.push(self.bind_typed(*ty, value));
            }
            values.push(format!("({})", tuple.join(", ")));
        }
        let tenant = self.tenant_condition(resource, Some(&table))?;
        let sql = format!(
            "UPDATE {table} SET {} FROM (VALUES {}) AS \"v\" ({}) WHERE {table}.{pk_col} = \"v\".{pk_col}{tenant} RETURNING {table}.*",
            set_clauses.join(", "),
            values.join(", "),
            aliases.join(", "),
        );
        Ok(CompiledSql::new(sql, self.params.clone()))
    }

    pub fn compile_delete(&mut self, resource: &ResourceDef, id: Value) -> Result<CompiledSql> {
        let pk = resource
            .primary_key()
            .ok_or(Error::NoPrimaryKey(resource.name))?;
        let table = self.table(resource)?;
        let pk_col = ident(self.dialect, pk.name)?;
        let p = self.bind_typed(pk.ty, id);
        let tenant = self.tenant_condition(resource, None)?;

        let sql = format!("DELETE FROM {table} WHERE {pk_col} = {p}{tenant}");
        Ok(CompiledSql::new(sql, self.params.clone()))
    }

    pub fn compile_bulk_delete(
        &mut self,
        resource: &ResourceDef,
        ids: &[Value],
    ) -> Result<CompiledSql> {
        let pk = resource
            .primary_key()
            .ok_or(Error::NoPrimaryKey(resource.name))?;
        let table = self.table(resource)?;
        let pk_col = ident(self.dialect, pk.name)?;

        if ids.is_empty() {
            return Ok(CompiledSql::new(
                format!("DELETE FROM {table} WHERE 0=1"),
                Vec::new(),
            ));
        }

        let vals: Vec<Value> = ids.to_vec();
        let param = self.push_list_param(vals);
        let condition = self.dialect.render_in_list(&pk_col, &param);
        let tenant = self.tenant_condition(resource, None)?;

        let sql = format!("DELETE FROM {table} WHERE {condition}{tenant}");
        Ok(CompiledSql::new(sql, self.params.clone()))
    }

    /// Compile only the authority selected by core. The compiler's prior tenant is
    /// replaced by the plan's namespace, and the conflict predicate tests the stored row.
    pub fn compile_upsert(&mut self, plan: &ash_core::UpsertPlan<'_>) -> Result<CompiledSql> {
        self.tenant = plan.tenant().map(str::to_owned);
        self.compile_upsert_parts(
            plan.resource(),
            plan.fields(),
            plan.identity(),
            plan.updates(),
            Some(plan.conflict_filter()),
        )
    }

    fn compile_upsert_parts(
        &mut self,
        resource: &ResourceDef,
        fields: &FieldMap,
        identity: &IdentityDef,
        updates: &FieldMap,
        guard: Option<&Filter>,
    ) -> Result<CompiledSql> {
        let mut compiled = self.compile_insert(resource, fields)?;
        if compiled.sql.ends_with(" RETURNING *") {
            compiled
                .sql
                .truncate(compiled.sql.len() - " RETURNING *".len());
        }
        let table = ident(self.dialect, resource.table_name())?;
        let mut assignments = Vec::new();
        // Resource order keeps SQL and bind order stable.
        for attr in resource.attributes {
            if let Some(value) = updates.get(attr.name) {
                let col = ident(self.dialect, attr.name)?;
                let value = if fields.get(attr.name) == Some(value) {
                    format!("EXCLUDED.{col}")
                } else {
                    self.bind_typed(attr.ty, value.clone())
                };
                assignments.push(format!("{col} = {value}"));
            }
        }
        if let Some(rule) = ash_core::CredentialVersionRule::for_resource(resource)
            && updates.contains_key(rule.hash_field)
        {
            let version = ident(self.dialect, rule.version_field)?;
            let hash = ident(self.dialect, rule.hash_field)?;
            assignments.push(format!("{version} = CASE WHEN {table}.{hash} IS DISTINCT FROM EXCLUDED.{hash} THEN {table}.{version} + 1 ELSE {table}.{version} END"));
        }
        if assignments.is_empty() {
            let pk = resource
                .primary_key()
                .ok_or(Error::NoPrimaryKey(resource.name))?;
            let col = ident(self.dialect, pk.name)?;
            assignments.push(format!("{col} = {table}.{col}"));
        }
        compiled.sql.push(' ');
        compiled.sql.push_str(&self.dialect.upsert_clause(
            identity,
            &identity.columns(resource.multitenancy),
            &assignments.join(", "),
        ));
        if let Some(guard) = guard {
            let predicate = self.compile_filter_scoped(resource, guard, Some(&table))?;
            compiled.sql.push_str(&format!(" WHERE {predicate}"));
        }
        // Both supported dialects return the affected row. An empty result is final;
        // there is no identity reselect that could expose a rejected conflict.
        compiled.sql.push_str(" RETURNING *");
        compiled.params = self.params.clone();
        Ok(compiled)
    }

    pub fn compile_create_table(&self, resource: &ResourceDef) -> Result<String> {
        Ok(crate::generator::emit_create_table(
            self.dialect,
            &crate::snapshot::TableSnapshot::from_resource(resource, self.dialect),
        ))
    }

    pub fn compile_create_indexes(&self, resource: &ResourceDef) -> Result<Vec<String>> {
        let mut stmts = Vec::new();
        let table = ident(self.dialect, resource.table_name())?;
        let if_not_exists = if self.dialect.create_table_if_not_exists() {
            "IF NOT EXISTS "
        } else {
            ""
        };

        for identity in resource.identities {
            let idx_name = ident(
                self.dialect,
                &format!("idx_{}_{}", resource.table_name(), identity.name),
            )?;
            let mut key_cols = Vec::new();
            for key in identity.columns(resource.multitenancy) {
                key_cols.push(ident(self.dialect, key)?);
            }
            stmts.push(crate::generator::format_create_index(
                true,
                !if_not_exists.is_empty(),
                &idx_name,
                &table,
                &key_cols.join(", "),
                identity.predicate,
                self.dialect.name(),
                identity.nils_distinct,
                None,
                "",
            ));
        }

        for index in resource.indexes {
            let idx_name = ident(
                self.dialect,
                &format!("idx_{}_{}", resource.table_name(), index.name),
            )?;
            let mut key_cols = Vec::new();
            for key in index.columns(resource.multitenancy) {
                key_cols.push(ident(self.dialect, key)?);
            }
            let mut include_cols = Vec::new();
            for column in index.include {
                include_cols.push(ident(self.dialect, column)?);
            }
            stmts.push(crate::generator::format_create_index(
                false,
                !if_not_exists.is_empty(),
                &idx_name,
                &table,
                &key_cols.join(", "),
                index.predicate,
                self.dialect.name(),
                true,
                index.method,
                &include_cols.join(", "),
            ));
        }

        Ok(stmts)
    }
}
