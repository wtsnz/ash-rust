use std::sync::LazyLock;

use crate::action::ArgumentDef;
use crate::actor::Actor;
use crate::error::{Error, Result};
use crate::resource::AttrType;
use crate::trusted_nodes::BoundFragment;
use crate::types::UtcDateTimeUsec;
use crate::value::{FieldMap, Value};

use super::ast::{BuiltinFn, Expr, KeysetExpr, PlanNode, ProjectedExpr, Template, Traversal};

static EMPTY_FIELDS: LazyLock<FieldMap> = LazyLock::new(FieldMap::new);

/// Environment used to instantiate templates (`^actor`, `^arg`, `^context`, `^tenant`,
/// `^atomic_ref`, `now()`, `today()`, and unbound calculation fragments).
#[derive(Clone)]
pub struct TemplateEnv<'a> {
    pub actor: Option<&'a Actor>,
    pub tenant: Option<&'a str>,
    pub arguments: &'a FieldMap,
    /// Declared argument metadata (for typing null/missing arguments in SQL, e.g. `$1::bigint`).
    pub argument_defs: &'a [ArgumentDef],
    pub context: &'a FieldMap,
    /// Present only during atomic update planning (for `Template::AtomicRef`).
    pub atomic_update: Option<&'a crate::atomic::AtomicUpdate>,
    /// Anchored timestamp for `Now` / `Today` (computed lazily once per `fill_template` call).
    pub now: Option<UtcDateTimeUsec>,
}

impl Default for TemplateEnv<'static> {
    fn default() -> Self {
        Self::empty()
    }
}

impl<'a> TemplateEnv<'a> {
    pub fn empty() -> TemplateEnv<'static> {
        TemplateEnv {
            actor: None,
            tenant: None,
            arguments: &EMPTY_FIELDS,
            argument_defs: &[],
            context: &EMPTY_FIELDS,
            atomic_update: None,
            now: None,
        }
    }

    /// Constructs a request-scoped environment carrying `actor`, `tenant`, and `context`.
    pub fn from_parts(
        actor: Option<&'a Actor>,
        tenant: Option<&'a str>,
        context: &'a FieldMap,
    ) -> Self {
        TemplateEnv {
            actor,
            tenant,
            arguments: &EMPTY_FIELDS,
            argument_defs: &[],
            context,
            atomic_update: None,
            now: None,
        }
    }

    pub fn with_actor(mut self, actor: Option<&'a Actor>) -> Self {
        self.actor = actor;
        self
    }

    pub fn with_tenant(mut self, tenant: Option<&'a str>) -> Self {
        self.tenant = tenant;
        self
    }

    pub fn with_arguments(mut self, arguments: &'a FieldMap) -> Self {
        self.arguments = arguments;
        self
    }

    pub fn with_argument_defs(mut self, argument_defs: &'a [ArgumentDef]) -> Self {
        self.argument_defs = argument_defs;
        self
    }

    pub fn with_context(mut self, context: &'a FieldMap) -> Self {
        self.context = context;
        self
    }

    pub fn with_atomic_update(mut self, update: &'a crate::atomic::AtomicUpdate) -> Self {
        self.atomic_update = Some(update);
        self
    }

    pub fn with_now(mut self, now: UtcDateTimeUsec) -> Self {
        self.now = Some(now);
        self
    }

    /// Anchors `now` to the current UTC timestamp if not already set, so every expression
    /// filled with this environment observes the same `now()` / `today()`.
    pub fn anchor_now(mut self) -> Self {
        self.now.get_or_insert_with(UtcDateTimeUsec::now);
        self
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FillReport {
    pub referenced_actor: bool,
    pub missing_actor: bool,
    pub missing_actor_attr: bool,
}

/// Fills all templates (`^actor`, `^arg`, `^context`, `^tenant`, `^atomic_ref`), anchors
/// `now()`/`today()`, and binds unbound calculation fragments from `env`.
pub fn fill_template(expr: &Expr, env: &TemplateEnv<'_>) -> Result<(Expr, FillReport)> {
    let mut report = FillReport::default();
    let mut anchored_now = env.now.clone();
    let filled = fill_inner(expr, env, &mut report, &mut anchored_now)?;
    Ok((filled, report))
}

fn resolve_now(anchored_now: &mut Option<UtcDateTimeUsec>) -> &UtcDateTimeUsec {
    anchored_now.get_or_insert_with(UtcDateTimeUsec::now)
}

fn walk_map_path(mut current: Option<&Value>, path: &[String]) -> Option<Value> {
    for key in path {
        match current {
            Some(Value::Map(map)) => current = map.get(key),
            _ => return None,
        }
    }
    current.cloned()
}

fn fill_inner(
    expr: &Expr,
    env: &TemplateEnv<'_>,
    report: &mut FillReport,
    anchored_now: &mut Option<UtcDateTimeUsec>,
) -> Result<Expr> {
    Ok(match expr {
        Expr::Lit(_) | Expr::Ref(_) => expr.clone(),
        Expr::Template(template) => match template {
            Template::Actor(path) => {
                if path.is_empty() {
                    return Err(Error::Invalid(
                        "actor template requires a field path".into(),
                    ));
                }
                report.referenced_actor = true;
                match env.actor {
                    None => {
                        report.missing_actor = true;
                        Expr::Lit(Value::Null)
                    }
                    Some(actor) => {
                        if path.len() == 1 && path[0] == "id" {
                            Expr::Lit(actor.id.to_value())
                        } else {
                            let head = actor.attr(&path[0]);
                            match walk_map_path(head, &path[1..]) {
                                Some(val) => Expr::Lit(val),
                                None => {
                                    report.missing_actor_attr = true;
                                    Expr::Lit(Value::Null)
                                }
                            }
                        }
                    }
                }
            }
            Template::Arg(name) => {
                let value = env.arguments.get(name).cloned().unwrap_or(Value::Null);
                let declared_ty = env
                    .argument_defs
                    .iter()
                    .find(|arg| arg.name == name)
                    .map(|arg| arg.ty);
                match declared_ty {
                    Some(ty) if value.is_null() => Expr::Cast {
                        expr: Box::new(Expr::Lit(Value::Null)),
                        ty,
                    },
                    Some(ty) => Expr::Cast {
                        expr: Box::new(Expr::Lit(value)),
                        ty,
                    },
                    None => Expr::Lit(value),
                }
            }
            Template::Context(path) => {
                if path.is_empty() {
                    return Err(Error::Invalid(
                        "context template requires a key path".into(),
                    ));
                }
                let head = env.context.get(&path[0]);
                let value = walk_map_path(head, &path[1..]).unwrap_or(Value::Null);
                Expr::Lit(value)
            }
            Template::Tenant => match env.tenant {
                Some(t) => Expr::Lit(Value::String(t.to_owned())),
                None => Expr::Lit(Value::Null),
            },
            Template::AtomicRef(field) => match env.atomic_update {
                Some(update) => update.value_of(field),
                None => {
                    return Err(Error::Invalid(
                        "`atomic_ref` is only valid inside atomic updates".into(),
                    ));
                }
            },
        },
        Expr::Call {
            func: BuiltinFn::Now,
            args,
        } => {
            if !args.is_empty() {
                return Err(Error::Invalid("`now()` takes no arguments".into()));
            }
            let ts = resolve_now(anchored_now).as_str().to_string();
            Expr::Cast {
                expr: Box::new(Expr::Lit(Value::String(ts))),
                ty: AttrType::UTC_DATETIME_USEC,
            }
        }
        Expr::Call {
            func: BuiltinFn::Today,
            args,
        } => {
            if !args.is_empty() {
                return Err(Error::Invalid("`today()` takes no arguments".into()));
            }
            let ts = resolve_now(anchored_now).as_str();
            let date = ts.get(..10).unwrap_or(ts).to_string();
            Expr::Cast {
                expr: Box::new(Expr::Lit(Value::String(date))),
                ty: AttrType::Date,
            }
        }
        Expr::Fragment(bf) => {
            if bf.has_unbound_parameters() {
                bf.fragment().validate_parameters(env.arguments)?;
                Expr::Fragment(Box::new(BoundFragment::from_parts(
                    *bf.fragment(),
                    env.arguments.clone(),
                )))
            } else {
                expr.clone()
            }
        }
        Expr::Unary { op, expr } => Expr::Unary {
            op: *op,
            expr: Box::new(fill_inner(expr, env, report, anchored_now)?),
        },
        Expr::Binary { op, left, right } => Expr::Binary {
            op: *op,
            left: Box::new(fill_inner(left, env, report, anchored_now)?),
            right: Box::new(fill_inner(right, env, report, anchored_now)?),
        },
        Expr::And(parts) => Expr::And(
            parts
                .iter()
                .map(|p| fill_inner(p, env, report, anchored_now))
                .collect::<Result<Vec<_>>>()?,
        ),
        Expr::Or(parts) => Expr::Or(
            parts
                .iter()
                .map(|p| fill_inner(p, env, report, anchored_now))
                .collect::<Result<Vec<_>>>()?,
        ),
        Expr::Call { func, args } => Expr::Call {
            func: *func,
            args: args
                .iter()
                .map(|a| fill_inner(a, env, report, anchored_now))
                .collect::<Result<Vec<_>>>()?,
        },
        Expr::If {
            cond,
            then_expr,
            else_expr,
        } => Expr::If {
            cond: Box::new(fill_inner(cond, env, report, anchored_now)?),
            then_expr: Box::new(fill_inner(then_expr, env, report, anchored_now)?),
            else_expr: Box::new(fill_inner(else_expr, env, report, anchored_now)?),
        },
        Expr::Cast { expr, ty } => Expr::Cast {
            expr: Box::new(fill_inner(expr, env, report, anchored_now)?),
            ty: *ty,
        },
        Expr::Exists { path, predicate } => Expr::Exists {
            path: path.clone(),
            predicate: Box::new(fill_inner(predicate, env, report, anchored_now)?),
        },
        Expr::Parent(inner) => {
            Expr::Parent(Box::new(fill_inner(inner, env, report, anchored_now)?))
        }
        Expr::Plan(node) => Expr::Plan(Box::new(match node.as_ref() {
            PlanNode::Client(c) => {
                if c.0.has_templates() {
                    return Err(Error::Invalid(
                        "client expressions cannot contain templates".into(),
                    ));
                }
                PlanNode::Client(c.clone())
            }
            PlanNode::Projected(p) => PlanNode::Projected(ProjectedExpr::new(fill_inner(
                p.inner(),
                env,
                report,
                anchored_now,
            )?)),
            PlanNode::Keyset(k) => PlanNode::Keyset(KeysetExpr::new(fill_inner(
                k.inner(),
                env,
                report,
                anchored_now,
            )?)),
            PlanNode::Traversal(t) => PlanNode::Traversal(Traversal::new(
                t.relationship().to_string(),
                fill_inner(t.filter(), env, report, anchored_now)?,
                t.join_filter()
                    .map(|j| fill_inner(j, env, report, anchored_now))
                    .transpose()?,
                t.actor().cloned(),
            )),
        })),
    })
}
