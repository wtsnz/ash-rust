//! Filters evaluated against a committed record snapshot, without querying relations.

use crate::expr::{EvalContext, Expr, PlanNode, eval_expr};
use crate::{Error, FieldMap, Filter, ResourceDef, Result, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterMatch {
    Match,
    NoMatch,
    NeedsData,
}

impl Filter {
    /// Missing dependencies are distinct from SQL null or a false comparison.
    pub fn snapshot_match(&self, resource: &ResourceDef, fields: &FieldMap) -> FilterMatch {
        if needs_data(self.as_expr(), resource, fields) {
            FilterMatch::NeedsData
        } else if eval_expr(self.as_expr(), &EvalContext::record(resource, fields)).ok()
            == Some(Value::Bool(true))
        {
            FilterMatch::Match
        } else {
            FilterMatch::NoMatch
        }
    }

    /// Notification snapshots contain stored attributes only. Relationship, aggregate
    /// and calculation predicates require an event-query implementation.
    pub fn validate_snapshot(&self, resource: &ResourceDef) -> Result<()> {
        validate_snapshot_expr(self.as_expr(), resource)
    }
}

fn validate_snapshot_expr(expr: &Expr, resource: &ResourceDef) -> Result<()> {
    match expr {
        Expr::Fragment(_) => Err(Error::Invalid(
            "subscription filters cannot execute trusted SQL or page boundaries".into(),
        )),
        Expr::Exists { .. } | Expr::Parent(_) => Err(Error::Invalid(
            "subscription filters cannot depend on relationships".into(),
        )),
        Expr::Plan(node) => match node.as_ref() {
            PlanNode::Keyset(_) => Err(Error::Invalid(
                "subscription filters cannot execute trusted SQL or page boundaries".into(),
            )),
            PlanNode::Traversal(_) => Err(Error::Invalid(
                "subscription filters cannot depend on relationships".into(),
            )),
            PlanNode::Client(_) => Err(Error::Invalid(
                "subscription filter requires read planning".into(),
            )),
            PlanNode::Projected(p) => validate_snapshot_expr(p.inner(), resource),
        },
        Expr::And(parts) | Expr::Or(parts) | Expr::Call { args: parts, .. } => parts
            .iter()
            .try_for_each(|part| validate_snapshot_expr(part, resource)),
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } => {
            validate_snapshot_expr(expr, resource)
        }
        Expr::Binary { left, right, .. } => {
            validate_snapshot_expr(left, resource)?;
            validate_snapshot_expr(right, resource)
        }
        Expr::If {
            cond,
            then_expr,
            else_expr,
        } => {
            validate_snapshot_expr(cond, resource)?;
            validate_snapshot_expr(then_expr, resource)?;
            validate_snapshot_expr(else_expr, resource)
        }
        Expr::Ref(r) => {
            if !r.path.is_empty() {
                return Err(Error::Invalid(
                    "subscription filters cannot depend on relationships".into(),
                ));
            }
            if resource.attribute(&r.field).is_none() {
                Err(Error::Invalid(
                    "subscription filters cannot depend on calculations or aggregates".into(),
                ))
            } else {
                Ok(())
            }
        }
        Expr::Lit(_) | Expr::Template(_) => Ok(()),
    }
}

fn needs_data(expr: &Expr, resource: &ResourceDef, fields: &FieldMap) -> bool {
    match expr {
        Expr::Fragment(_) | Expr::Parent(_) | Expr::Template(_) => true,
        Expr::Plan(node) => match node.as_ref() {
            PlanNode::Keyset(_) | PlanNode::Client(_) => true,
            PlanNode::Traversal(node) => {
                // A snapshot does not carry the join row needed to establish its scope.
                node.join_filter().is_some()
                    || related_needs_data(node.relationship(), node.filter(), resource, fields)
            }
            PlanNode::Projected(p) => needs_data(p.inner(), resource, fields),
        },
        Expr::Exists { path, predicate } => {
            if path.len() != 1 {
                true
            } else {
                related_needs_data(&path[0], predicate, resource, fields)
            }
        }
        Expr::And(parts) | Expr::Or(parts) | Expr::Call { args: parts, .. } => {
            parts.iter().any(|part| needs_data(part, resource, fields))
        }
        Expr::Unary { expr, .. } | Expr::Cast { expr, .. } => needs_data(expr, resource, fields),
        Expr::Binary { left, right, .. } => {
            needs_data(left, resource, fields) || needs_data(right, resource, fields)
        }
        Expr::If {
            cond,
            then_expr,
            else_expr,
        } => {
            needs_data(cond, resource, fields)
                || needs_data(then_expr, resource, fields)
                || needs_data(else_expr, resource, fields)
        }
        Expr::Ref(r) => !r.path.is_empty() || !fields.contains_key(&r.field),
        Expr::Lit(_) => false,
    }
}

fn related_needs_data(
    name: &str,
    predicate: &Expr,
    resource: &ResourceDef,
    fields: &FieldMap,
) -> bool {
    let Some(rel) = resource.relationship(name) else {
        return true;
    };
    let dest = (rel.destination)();
    match fields.get(name) {
        Some(Value::Null) => false,
        Some(Value::Map(row)) => needs_data(predicate, dest, row),
        Some(Value::Array(rows)) => rows.iter().any(|row| match row {
            Value::Map(row) => needs_data(predicate, dest, row),
            _ => true,
        }),
        _ => true,
    }
}
