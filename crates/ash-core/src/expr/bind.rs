use crate::error::{Error, Result};
use crate::resource::{AttrType, DataLayerKind, ResourceDef};
use crate::trusted_nodes::FragmentPart;
use crate::value::Value;

use super::ast::{BinaryOp, BuiltinFn, Expr, ExprRef, PlanNode, TrustLevel};
use super::typecheck::typecheck_expr;

/// Rejects literal `null` operands to `==` or `!=`, pointing callers to `is_nil(...)`
/// (per §10 decision #1). Run this before template filling so runtime/templated `null`s
/// (e.g. missing `^actor(key)` or omitted `^arg(x)`) still evaluate via strict 3VL.
pub fn check_literal_null_eq(expr: &Expr) -> Result<()> {
    match expr {
        Expr::Binary {
            op: BinaryOp::Eq | BinaryOp::Ne,
            left,
            right,
        } => {
            if matches!(left.as_ref(), Expr::Lit(Value::Null))
                || matches!(right.as_ref(), Expr::Lit(Value::Null))
            {
                return Err(Error::Invalid(
                    "cannot compare with literal null using `==` or `!=`; use `is_nil(...)` instead"
                        .into(),
                ));
            }
            check_literal_null_eq(left)?;
            check_literal_null_eq(right)?;
        }
        Expr::Binary { left, right, .. } => {
            check_literal_null_eq(left)?;
            check_literal_null_eq(right)?;
        }
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } | Expr::Parent(expr) => {
            check_literal_null_eq(expr)?;
        }
        Expr::And(parts) | Expr::Or(parts) | Expr::Call { args: parts, .. } => {
            for part in parts {
                check_literal_null_eq(part)?;
            }
        }
        Expr::If {
            cond,
            then_expr,
            else_expr,
        } => {
            check_literal_null_eq(cond)?;
            check_literal_null_eq(then_expr)?;
            check_literal_null_eq(else_expr)?;
        }
        Expr::Exists { predicate, .. } => check_literal_null_eq(predicate)?,
        Expr::Plan(node) => match node.as_ref() {
            PlanNode::Client(c) => check_literal_null_eq(&c.0)?,
            PlanNode::Projected(p) => check_literal_null_eq(p.inner())?,
            PlanNode::Keyset(k) => check_literal_null_eq(k.inner())?,
            PlanNode::Traversal(t) => {
                check_literal_null_eq(t.filter())?;
                if let Some(join) = t.join_filter() {
                    check_literal_null_eq(join)?;
                }
            }
        },
        Expr::Lit(_) | Expr::Ref(_) | Expr::Template(_) | Expr::Fragment(_) => {}
    }
    Ok(())
}

/// Name resolution, trust-level checking, arity validation, and literal-null `eq`/`ne` check.
pub fn bind_expr(expr: &Expr, resource: &ResourceDef, trust: TrustLevel) -> Result<()> {
    check_literal_null_eq(expr)?;
    bind_expr_inner(expr, resource, trust, resource.data_layer)
}

/// Name resolution, trust-level checking, and arity validation for an expression whose
/// literal-null check already ran prior to `fill_template`.
pub fn bind_filled_expr(expr: &Expr, resource: &ResourceDef, trust: TrustLevel) -> Result<()> {
    bind_expr_inner(expr, resource, trust, resource.data_layer)
}

/// Runs binding + bidirectional typechecking in one step.
pub fn bind_and_type(
    expr: &Expr,
    resource: &ResourceDef,
    trust: TrustLevel,
    expected: Option<AttrType>,
) -> Result<Option<AttrType>> {
    bind_expr(expr, resource, trust)?;
    typecheck_expr(resource, expr, expected)
}

/// Runs post-fill binding + bidirectional typechecking in one step.
pub fn bind_filled_and_type(
    expr: &Expr,
    resource: &ResourceDef,
    trust: TrustLevel,
    expected: Option<AttrType>,
) -> Result<Option<AttrType>> {
    bind_filled_expr(expr, resource, trust)?;
    typecheck_expr(resource, expr, expected)
}

fn bind_expr_inner(
    expr: &Expr,
    resource: &ResourceDef,
    trust: TrustLevel,
    data_layer: DataLayerKind,
) -> Result<()> {
    match expr {
        Expr::Lit(_) => Ok(()),
        Expr::Template(_) => Err(Error::Invalid("unfilled expression template".into())),
        Expr::Ref(ExprRef { path, field }) => {
            if !path.is_empty() {
                return Err(Error::UnsupportedPlanNode {
                    node: "relationship_path",
                    data_layer,
                });
            }
            let exists = resource.attribute(field).is_some()
                || resource.calculation(field).is_some()
                || resource.aggregate(field).is_some();
            if !exists {
                return Err(Error::Invalid(format!(
                    "unknown field `{field}` on {}",
                    resource.name
                )));
            }
            if trust == TrustLevel::Client && !resource.is_public_field(field) {
                return Err(Error::Invalid(format!(
                    "field `{field}` on {} is not public",
                    resource.name
                )));
            }
            Ok(())
        }
        Expr::Exists { path, predicate } => {
            if path.is_empty() {
                return Err(Error::Invalid(
                    "exists requires a non-empty relationship path".into(),
                ));
            }
            if path.len() > 1 {
                return Err(Error::UnsupportedPlanNode {
                    node: "multi_hop_exists",
                    data_layer,
                });
            }
            let rel = resource.relationship(&path[0]).ok_or_else(|| {
                Error::Invalid(format!(
                    "unknown relationship `{}` on {}",
                    path[0], resource.name
                ))
            })?;
            bind_expr_inner(predicate, (rel.destination)(), trust, data_layer)
        }
        Expr::Parent(_) => Err(Error::UnsupportedPlanNode {
            node: "parent_expr",
            data_layer,
        }),
        Expr::Fragment(bf) => {
            if trust == TrustLevel::Client {
                return Err(Error::Invalid(
                    "client expressions cannot contain trusted SQL fragments".into(),
                ));
            }
            for part in bf.fragment().parts {
                if let FragmentPart::Field(field) = part
                    && resource.attribute(field).is_none()
                {
                    return Err(Error::Invalid(format!(
                        "fragment field `{field}` must be a stored attribute on {}",
                        resource.name
                    )));
                }
            }
            Ok(())
        }
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } => {
            bind_expr_inner(expr, resource, trust, data_layer)
        }
        Expr::Binary { left, right, .. } => {
            bind_expr_inner(left, resource, trust, data_layer)?;
            bind_expr_inner(right, resource, trust, data_layer)
        }
        Expr::And(parts) | Expr::Or(parts) => {
            for part in parts {
                bind_expr_inner(part, resource, trust, data_layer)?;
            }
            Ok(())
        }
        Expr::Call { func, args } => {
            check_arity(*func, args.len())?;
            for arg in args {
                bind_expr_inner(arg, resource, trust, data_layer)?;
            }
            Ok(())
        }
        Expr::If {
            cond,
            then_expr,
            else_expr,
        } => {
            bind_expr_inner(cond, resource, trust, data_layer)?;
            bind_expr_inner(then_expr, resource, trust, data_layer)?;
            bind_expr_inner(else_expr, resource, trust, data_layer)
        }
        Expr::Plan(node) => match node.as_ref() {
            PlanNode::Client(c) => bind_expr_inner(&c.0, resource, TrustLevel::Client, data_layer),
            PlanNode::Projected(p) => bind_expr_inner(p.inner(), resource, trust, data_layer),
            PlanNode::Keyset(k) => {
                if trust == TrustLevel::Client {
                    return Err(Error::Invalid(
                        "client expressions cannot contain keyset nodes".into(),
                    ));
                }
                bind_expr_inner(k.inner(), resource, trust, data_layer)
            }
            PlanNode::Traversal(t) => {
                if trust == TrustLevel::Client {
                    return Err(Error::Invalid(
                        "client expressions cannot contain traversal nodes".into(),
                    ));
                }
                let rel = resource.relationship(t.relationship()).ok_or_else(|| {
                    Error::Invalid(format!(
                        "unknown relationship `{}` on {}",
                        t.relationship(),
                        resource.name
                    ))
                })?;
                bind_expr_inner(t.filter(), (rel.destination)(), trust, data_layer)?;
                if let Some(join) = t.join_filter()
                    && let Some(through) = rel.through
                {
                    bind_expr_inner(join, through(), trust, data_layer)?;
                }
                Ok(())
            }
        },
    }
}

fn check_arity(func: BuiltinFn, got: usize) -> Result<()> {
    let valid = match func {
        BuiltinFn::Now | BuiltinFn::Today => got == 0,
        BuiltinFn::Lower
        | BuiltinFn::Upper
        | BuiltinFn::Trim
        | BuiltinFn::StringLength
        | BuiltinFn::Length => got == 1,
        BuiltinFn::Contains
        | BuiltinFn::StartsWith
        | BuiltinFn::EndsWith
        | BuiltinFn::Like
        | BuiltinFn::ILike => got == 2,
        BuiltinFn::Coalesce | BuiltinFn::Concat | BuiltinFn::StringJoin => got >= 1,
    };
    if !valid {
        return Err(Error::Invalid(format!(
            "wrong number of arguments for `{}`: got {got}",
            func.name()
        )));
    }
    Ok(())
}
