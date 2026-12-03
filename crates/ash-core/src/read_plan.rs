//! Expression provenance and resolved relationship reads shared by all data layers.

use crate::expr::{
    Expr, KeysetExpr, PlanNode, ProjectedExpr, TemplateEnv, Traversal, UnaryOp,
    check_literal_null_eq, fill_template,
};
use crate::{Actor, Error, FieldMap, Filter, ResourceDef, Result, Sort};

/// An expression supplied by a client. Hidden fields read as null.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientExpr<T>(pub(crate) T);

impl<T> ClientExpr<T> {
    pub fn new(value: T) -> Self {
        Self(value)
    }
}

impl ClientExpr<Filter> {
    /// Retain provenance until the scope-bound read planner resolves the expression.
    pub fn into_filter(self) -> Filter {
        Filter::client(self)
    }
}

impl ClientExpr<Expr> {
    pub fn into_expr(self) -> Expr {
        Expr::Plan(Box::new(PlanNode::Client(self)))
    }
}

/// Server expressions may use hidden values and explicitly tagged SQL nodes.
/// Client parsers never acquire a backend expression constructor.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum TrustedExpr {
    Expr(Expr),
    Filter(Filter),
    DataLayer(crate::BoundFragment),
}

/// Normalize trusted and client expressions through one planner. Backend compilers
/// consume `Traversal` conditions without adding their own read authorization.
pub fn plan_filter(
    resource: &ResourceDef,
    actor: Option<&Actor>,
    tenant: Option<&str>,
    expression: TrustedExpr,
) -> Result<Filter> {
    let env = TemplateEnv::empty().with_actor(actor).with_tenant(tenant);
    plan_filter_with_env(resource, &env, expression)
}

/// [`plan_filter`] using a full [`TemplateEnv`] (`actor`, `tenant`, `context`, `arguments`).
pub fn plan_filter_with_env(
    resource: &ResourceDef,
    env: &TemplateEnv<'_>,
    expression: TrustedExpr,
) -> Result<Filter> {
    plan_filter_with_filled(resource, env, expression, Vec::new())
}

/// Plans `raw` (checking literal-null comparisons before filling templates) combined with
/// `already_filled` filters (such as compiled policy filters whose raw AST was already
/// checked for literal nulls prior to template substitution).
pub(crate) fn plan_filter_with_filled(
    resource: &ResourceDef,
    env: &TemplateEnv<'_>,
    raw_expression: TrustedExpr,
    already_filled: Vec<Filter>,
) -> Result<Filter> {
    let raw = raw_expression.into_filter().into_expr();
    check_literal_null_eq(&raw)?;
    let filled_raw = if raw.has_templates() {
        fill_template(&raw, env)?.0
    } else {
        raw
    };
    let mut parts = vec![filled_raw];
    for extra in already_filled {
        let e = extra.into_expr();
        let e = if e.has_templates() {
            fill_template(&e, env)?.0
        } else {
            e
        };
        parts.push(e);
    }
    let expr = Expr::and(parts);
    let planned = Planner {
        actor: env.actor,
        tenant: env.tenant,
        context: env.context,
        applying: Vec::new(),
        reads: std::collections::HashMap::new(),
        depth: 0,
    }
    .expr(resource, expr)?;
    crate::typecheck_expr(resource, &planned, Some(crate::AttrType::Boolean))?;
    Ok(Filter::from_expr(planned))
}

/// Plans a filter whose raw components were already checked for literal-null comparisons
/// before template filling (e.g. keyset filters carrying compiled field-policy guards, or
/// pre-resolved `Exists` predicates from calculations).
pub fn plan_filled_filter(
    resource: &ResourceDef,
    env: &TemplateEnv<'_>,
    filled: Filter,
) -> Result<Filter> {
    plan_filter_with_filled(
        resource,
        env,
        TrustedExpr::Filter(Filter::true_()),
        vec![filled],
    )
}

/// The condition for a destination or join's default read, also used by aggregates.
pub fn related_read_filter(
    resource: &ResourceDef,
    actor: Option<&Actor>,
    tenant: Option<&str>,
) -> Result<Filter> {
    let empty = FieldMap::new();
    related_read_filter_with_context(resource, actor, tenant, &empty)
}

/// [`related_read_filter`] with request context metadata (`^context(...)`).
pub fn related_read_filter_with_context(
    resource: &ResourceDef,
    actor: Option<&Actor>,
    tenant: Option<&str>,
    context: &FieldMap,
) -> Result<Filter> {
    let expr = Planner {
        actor,
        tenant,
        context,
        applying: Vec::new(),
        reads: std::collections::HashMap::new(),
        depth: 0,
    }
    .read(resource, Origin::Client)?;
    Ok(Filter::from_expr(expr))
}

pub fn plan_client_sort(
    resource: &ResourceDef,
    actor: Option<&Actor>,
    sorts: ClientExpr<Vec<Sort>>,
) -> Result<Vec<Sort>> {
    let env = TemplateEnv::empty().with_actor(actor);
    plan_client_sort_with_env(resource, &env, sorts)
}

/// [`plan_client_sort`] with full [`TemplateEnv`] (`actor`, `tenant`, `context`).
pub fn plan_client_sort_with_env(
    resource: &ResourceDef,
    env: &TemplateEnv<'_>,
    sorts: ClientExpr<Vec<Sort>>,
) -> Result<Vec<Sort>> {
    crate::policy::guard_input_sort_with_env(resource, env, sorts.0)
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Origin {
    Client,
    Trusted,
}

struct Planner<'a> {
    actor: Option<&'a Actor>,
    tenant: Option<&'a str>,
    context: &'a FieldMap,
    applying: Vec<&'static str>,
    reads: std::collections::HashMap<(usize, usize, Origin), Expr>,
    depth: usize,
}

impl Planner<'_> {
    fn read(&mut self, resource: &ResourceDef, origin: Origin) -> Result<Expr> {
        // Actor and tenant are fixed for this planner. Cache complete default reads,
        // but never a preparation whose recursion guard depends on an outer read.
        let key = (
            resource as *const ResourceDef as usize,
            resource.default_read() as *const crate::ActionDef as usize,
            origin,
        );
        let cacheable = self.applying.is_empty();
        if cacheable && let Some(expr) = self.reads.get(&key) {
            return Ok(expr.clone());
        }
        let expr = self.read_scope(resource, origin)?;
        if cacheable {
            self.reads.insert(key, expr.clone());
        }
        Ok(expr)
    }

    fn read_scope(&mut self, resource: &ResourceDef, origin: Origin) -> Result<Expr> {
        let mut parts = Vec::new();
        let (tenant, _) =
            crate::pipeline::apply_tenant_scope(resource, None, self.tenant.map(str::to_owned))?;
        parts.extend(tenant.map(Filter::into_expr));
        let env = TemplateEnv::from_parts(self.actor, self.tenant, self.context);
        if origin == Origin::Client {
            match crate::policy::compile_read_filter_with_env(
                resource,
                resource.default_read(),
                &env,
            ) {
                Ok(policy) => parts.extend(policy.map(Filter::into_expr)),
                Err(Error::Forbidden) => return Ok(Expr::false_()),
                Err(error) => return Err(error),
            }
        }
        // A preparation leading back to its own resource applies only once.
        if !self.applying.contains(&resource.name) {
            self.applying.push(resource.name);
            let prepared = resource
                .primary_read_filter()
                .map(|filter| {
                    let raw = filter.into_expr();
                    check_literal_null_eq(&raw)?;
                    let filled = if raw.has_templates() {
                        fill_template(&raw, &env)?.0
                    } else {
                        raw
                    };
                    self.expr(resource, filled)
                })
                .transpose();
            self.applying.pop();
            parts.extend(prepared?);
        }
        Ok(Expr::and(parts))
    }

    fn expr(&mut self, resource: &ResourceDef, expr: Expr) -> Result<Expr> {
        self.expr_at(resource, expr, true, Origin::Trusted)
    }

    fn expr_at(
        &mut self,
        resource: &ResourceDef,
        expr: Expr,
        positive: bool,
        origin: Origin,
    ) -> Result<Expr> {
        if self.depth >= 64 {
            return Err(Error::Invalid(
                "recursive read plan exceeds 64 expression levels".into(),
            ));
        }
        self.depth += 1;
        let result = self.expr_inner(resource, expr, positive, origin);
        self.depth -= 1;
        result
    }

    fn expr_inner(
        &mut self,
        resource: &ResourceDef,
        expr: Expr,
        positive: bool,
        origin: Origin,
    ) -> Result<Expr> {
        Ok(match expr {
            Expr::Plan(node) => match *node {
                PlanNode::Client(input) => {
                    let env = TemplateEnv::from_parts(self.actor, self.tenant, self.context);
                    let guarded =
                        crate::policy::guard_client_expr(resource, &env, input.0, positive)?;
                    self.expr_at(resource, guarded, positive, Origin::Client)?
                }
                PlanNode::Projected(p) => Expr::Plan(Box::new(PlanNode::Projected(
                    ProjectedExpr::new(self.expr_at(resource, p.0, positive, origin)?),
                ))),
                PlanNode::Keyset(k) => Expr::Plan(Box::new(PlanNode::Keyset(KeysetExpr::new(
                    self.expr_at(resource, k.0, positive, origin)?,
                )))),
                PlanNode::Traversal(t) => Expr::Plan(Box::new(PlanNode::Traversal(t))),
            },
            Expr::And(parts) => Expr::and(
                parts
                    .into_iter()
                    .map(|part| self.expr_at(resource, part, positive, origin))
                    .collect::<Result<Vec<_>>>()?,
            ),
            Expr::Or(parts) => Expr::or(
                parts
                    .into_iter()
                    .map(|part| self.expr_at(resource, part, positive, origin))
                    .collect::<Result<Vec<_>>>()?,
            ),
            Expr::Unary {
                op: UnaryOp::Not,
                expr,
            } => !self.expr_at(resource, *expr, !positive, origin)?,
            Expr::Unary { op, expr } => Expr::Unary {
                op,
                expr: Box::new(self.expr_at(resource, *expr, true, origin)?),
            },
            Expr::Binary { op, left, right } => Expr::Binary {
                op,
                left: Box::new(self.expr_at(resource, *left, true, origin)?),
                right: Box::new(self.expr_at(resource, *right, true, origin)?),
            },
            Expr::Call { func, args } => Expr::Call {
                func,
                args: args
                    .into_iter()
                    .map(|arg| self.expr_at(resource, arg, true, origin))
                    .collect::<Result<Vec<_>>>()?,
            },
            Expr::If {
                cond,
                then_expr,
                else_expr,
            } => Expr::If {
                cond: Box::new(self.expr_at(resource, *cond, true, origin)?),
                then_expr: Box::new(self.expr_at(resource, *then_expr, true, origin)?),
                else_expr: Box::new(self.expr_at(resource, *else_expr, true, origin)?),
            },
            Expr::Cast { expr, ty } => Expr::Cast {
                expr: Box::new(self.expr_at(resource, *expr, true, origin)?),
                ty,
            },
            Expr::Exists { path, predicate } => {
                if path.is_empty() {
                    return Err(Error::Invalid(
                        "exists requires a non-empty relationship path".into(),
                    ));
                }
                if path.len() > 1 {
                    return Err(Error::UnsupportedPlanNode {
                        node: "multi_hop_exists",
                        data_layer: resource.data_layer,
                    });
                }
                let relationship = path.into_iter().next().unwrap();
                let rel = resource.relationship(&relationship).ok_or_else(|| {
                    Error::Invalid(format!(
                        "unknown relationship `{relationship}` on {}",
                        resource.name
                    ))
                })?;
                let dest = (rel.destination)();
                let inner = self.expr_at(dest, *predicate, true, origin)?;
                let scoped = self.read(dest, origin)?;
                let join = rel
                    .through
                    .map(|through| self.read(through(), origin))
                    .transpose()?;
                Expr::Plan(Box::new(PlanNode::Traversal(Traversal::new(
                    relationship,
                    Expr::and([scoped, inner]),
                    join,
                    self.actor.cloned(),
                ))))
            }
            Expr::Parent(inner) => {
                Expr::Parent(Box::new(self.expr_at(resource, *inner, true, origin)?))
            }
            leaf @ (Expr::Lit(_) | Expr::Ref(_) | Expr::Template(_) | Expr::Fragment(_)) => leaf,
        })
    }
}

/// Client action arguments that name attributes are equality comparisons, not trusted
/// preparation predicates. `FilterWithArgs` remains trusted application code.
pub(crate) fn argument_filter(resource: &ResourceDef, arguments: &FieldMap) -> Filter {
    ClientExpr::new(Filter::and(
        arguments
            .iter()
            .filter(|(name, _)| resource.attribute(name).is_some())
            .map(|(name, value)| {
                if value.is_null() {
                    Filter::is_nil(name)
                } else {
                    Filter::eq(name, value.clone())
                }
            }),
    ))
    .into_filter()
}
