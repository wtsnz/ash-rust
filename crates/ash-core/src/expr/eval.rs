use std::cmp::Ordering;

use crate::error::{Error, Result};
use crate::filter::{like_matches, text_matches};
use crate::resource::{AttrType, DataLayerKind, ResourceDef};
use crate::types::{compare_decimal, compare_typed};
use crate::value::{FieldMap, Value};

use super::ast::{BinaryOp, BuiltinFn, Expr, ExprRef, PlanNode, Traversal, UnaryOp};
use super::typecheck::{field_type, promote_numeric_types, unify_branch_types};

/// Backend host hooks for evaluating expressions that touch related records or
/// unmaterialized derived fields.
pub trait EvalHost {
    /// Evaluate a planned relationship traversal against the backend's data.
    /// `Ok(None)` signals missing data (used by `FilterMatch::NeedsData` on snapshots).
    fn eval_traversal(
        &self,
        _resource: &ResourceDef,
        _traversal: &Traversal,
        _row: &FieldMap,
    ) -> Result<Option<bool>> {
        Ok(None)
    }

    /// Evaluate an unplanned `Expr::Exists` hop against the backend's data.
    fn eval_exists(
        &self,
        _resource: &ResourceDef,
        _path: &[String],
        _predicate: &Expr,
        _row: &FieldMap,
    ) -> Result<Option<bool>> {
        Ok(None)
    }

    /// Materialize a calculation or aggregate on demand if absent from `row`.
    fn resolve_derived(
        &self,
        _resource: &ResourceDef,
        _field: &str,
        _row: &FieldMap,
        _projected: bool,
    ) -> Result<Option<Value>> {
        Ok(None)
    }
}

/// Default single-record evaluator host (`Filter::matches`, `authorize_write`,
/// `hidden_fields`, `AtomicUpdate::apply`, calculations).
/// Evaluates `Exists` / `Traversal` against pre-loaded maps/arrays in `row` when present.
pub struct RecordHost;

impl EvalHost for RecordHost {
    fn eval_traversal(
        &self,
        resource: &ResourceDef,
        traversal: &Traversal,
        row: &FieldMap,
    ) -> Result<Option<bool>> {
        eval_embedded_relation(
            Some(resource),
            traversal.relationship(),
            traversal.filter(),
            row,
            self,
        )
    }

    fn eval_exists(
        &self,
        resource: &ResourceDef,
        path: &[String],
        predicate: &Expr,
        row: &FieldMap,
    ) -> Result<Option<bool>> {
        if path.len() != 1 {
            return Err(Error::UnsupportedPlanNode {
                node: "multi_hop_exists",
                data_layer: DataLayerKind::Memory,
            });
        }
        eval_embedded_relation(Some(resource), &path[0], predicate, row, self)
    }
}

/// Snapshot host that returns `Ok(None)` for any relationship traversal.
pub struct SnapshotHost;

impl EvalHost for SnapshotHost {}

pub struct EvalContext<'a> {
    pub resource: Option<&'a ResourceDef>,
    pub row: &'a FieldMap,
    pub host: &'a dyn EvalHost,
    pub projected: bool,
    /// Stack of outer rows for `Expr::Parent` (empty in 1.1; populated in PR 1.2).
    pub parent_rows: &'a [(&'a ResourceDef, &'a FieldMap)],
}

impl<'a> EvalContext<'a> {
    pub fn new(resource: &'a ResourceDef, row: &'a FieldMap, host: &'a dyn EvalHost) -> Self {
        Self {
            resource: Some(resource),
            row,
            host,
            projected: false,
            parent_rows: &[],
        }
    }

    pub fn record(resource: &'a ResourceDef, row: &'a FieldMap) -> Self {
        Self {
            resource: Some(resource),
            row,
            host: &RecordHost,
            projected: false,
            parent_rows: &[],
        }
    }

    pub fn untyped(row: &'a FieldMap) -> Self {
        Self {
            resource: None,
            row,
            host: &RecordHost,
            projected: false,
            parent_rows: &[],
        }
    }
}

impl Expr {
    /// Convenience evaluator for a local expression against one record.
    pub fn eval_local(&self, resource: &ResourceDef, row: &FieldMap) -> Result<Value> {
        eval_expr(self, &EvalContext::record(resource, row))
    }

    /// Evaluates a predicate expression to a SQL three-valued truth result.
    pub fn eval_truth(&self, ctx: &EvalContext<'_>) -> Result<Option<bool>> {
        match eval_expr(self, ctx)? {
            Value::Bool(b) => Ok(Some(b)),
            Value::Null => Ok(None),
            other => Err(Error::TypeMismatch {
                field: "predicate".into(),
                expected: "boolean".into(),
                got: other.type_name().into(),
            }),
        }
    }
}

/// Evaluates a bound, template-filled `Expr` to a `Value` following the §4 truth table.
pub fn eval_expr(expr: &Expr, ctx: &EvalContext<'_>) -> Result<Value> {
    match expr {
        Expr::Lit(v) => Ok(v.clone()),
        Expr::Template(_) => Err(Error::Invalid("unfilled expression template".into())),
        Expr::Fragment(_) => Err(Error::UnsupportedPlanNode {
            node: "sql_fragment",
            data_layer: DataLayerKind::Memory,
        }),
        Expr::Parent(_) => Err(Error::UnsupportedPlanNode {
            node: "parent_expr",
            data_layer: DataLayerKind::Memory,
        }),
        Expr::Ref(ExprRef { path, field }) => {
            if !path.is_empty() {
                return Err(Error::UnsupportedPlanNode {
                    node: "relationship_path",
                    data_layer: DataLayerKind::Memory,
                });
            }
            resolve_field(ctx, field)
        }
        Expr::Unary { op, expr } => {
            let val = eval_expr(expr, ctx)?;
            match op {
                UnaryOp::IsNil => Ok(Value::Bool(val.is_null())),
                UnaryOp::Not => match val {
                    Value::Bool(b) => Ok(Value::Bool(!b)),
                    Value::Null => Ok(Value::Null),
                    other => Err(Error::TypeMismatch {
                        field: "not".into(),
                        expected: "boolean".into(),
                        got: other.type_name().into(),
                    }),
                },
                UnaryOp::Neg => {
                    let ty = infer_numeric_operand_type(ctx.resource, expr);
                    eval_neg(val, ty)
                }
            }
        }
        Expr::And(parts) => {
            let mut has_null = false;
            for part in parts {
                match eval_expr(part, ctx)? {
                    Value::Bool(false) => return Ok(Value::Bool(false)),
                    Value::Bool(true) => {}
                    Value::Null => has_null = true,
                    other => {
                        return Err(Error::TypeMismatch {
                            field: "and".into(),
                            expected: "boolean".into(),
                            got: other.type_name().into(),
                        });
                    }
                }
            }
            Ok(if has_null {
                Value::Null
            } else {
                Value::Bool(true)
            })
        }
        Expr::Or(parts) => {
            let mut has_null = false;
            for part in parts {
                match eval_expr(part, ctx)? {
                    Value::Bool(true) => return Ok(Value::Bool(true)),
                    Value::Bool(false) => {}
                    Value::Null => has_null = true,
                    other => {
                        return Err(Error::TypeMismatch {
                            field: "or".into(),
                            expected: "boolean".into(),
                            got: other.type_name().into(),
                        });
                    }
                }
            }
            Ok(if has_null {
                Value::Null
            } else {
                Value::Bool(false)
            })
        }
        Expr::Binary { op, left, right } => eval_binary(*op, left, right, ctx),
        Expr::Call { func, args } => eval_call(*func, args, ctx),
        Expr::If {
            cond,
            then_expr,
            else_expr,
        } => match eval_expr(cond, ctx)? {
            Value::Bool(true) => eval_expr(then_expr, ctx),
            Value::Bool(false) | Value::Null => eval_expr(else_expr, ctx),
            other => Err(Error::TypeMismatch {
                field: "if".into(),
                expected: "boolean".into(),
                got: other.type_name().into(),
            }),
        },
        Expr::Cast { expr, ty } => {
            let val = eval_expr(expr, ctx)?;
            if val.is_null() {
                return Ok(Value::Null);
            }
            eval_cast(val, *ty)
        }
        Expr::Exists { path, predicate } => {
            if ctx.projected {
                return Err(Error::Invalid(
                    "unplanned `exists` cannot be evaluated in a client-projected expression"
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
                    data_layer: DataLayerKind::Memory,
                });
            }
            let result = match ctx.resource {
                Some(resource) => ctx.host.eval_exists(resource, path, predicate, ctx.row)?,
                None => eval_embedded_relation(None, &path[0], predicate, ctx.row, ctx.host)?,
            };
            Ok(result.map_or(Value::Null, Value::Bool))
        }
        Expr::Plan(node) => match node.as_ref() {
            PlanNode::Client(_) => Err(Error::Invalid(
                "client expression requires read planning".into(),
            )),
            PlanNode::Keyset(k) => eval_expr(k.inner(), ctx),
            PlanNode::Projected(p) => {
                let projected_ctx = EvalContext {
                    projected: true,
                    ..*ctx
                };
                eval_expr(p.inner(), &projected_ctx)
            }
            PlanNode::Traversal(t) => {
                let result = match ctx.resource {
                    Some(resource) => ctx.host.eval_traversal(resource, t, ctx.row)?,
                    None => eval_embedded_relation(
                        None,
                        t.relationship(),
                        t.filter(),
                        ctx.row,
                        ctx.host,
                    )?,
                };
                Ok(result.map_or(Value::Null, Value::Bool))
            }
        },
    }
}

fn resolve_field(ctx: &EvalContext<'_>, field: &str) -> Result<Value> {
    if ctx.projected {
        let proj_key = crate::derived::projected_name(field);
        if let Some(val) = ctx.row.get(&proj_key) {
            return Ok(val.clone());
        }
    }
    if let Some(val) = ctx.row.get(field) {
        return Ok(val.clone());
    }
    if let Some(resource) = ctx.resource
        && let Some(val) = ctx
            .host
            .resolve_derived(resource, field, ctx.row, ctx.projected)?
    {
        return Ok(val);
    }
    Ok(Value::Null)
}

fn eval_embedded_relation(
    resource: Option<&ResourceDef>,
    relationship: &str,
    predicate: &Expr,
    row: &FieldMap,
    host: &dyn EvalHost,
) -> Result<Option<bool>> {
    let dest = resource
        .and_then(|res| res.relationship(relationship))
        .map(|rel| (rel.destination)());
    let eval_child = |child: &FieldMap| -> Result<bool> {
        let child_ctx = EvalContext {
            resource: dest,
            row: child,
            host,
            projected: false,
            parent_rows: &[],
        };
        Ok(eval_expr(predicate, &child_ctx)? == Value::Bool(true))
    };
    match row.get(relationship) {
        Some(Value::Map(m)) => Ok(Some(eval_child(m)?)),
        Some(Value::Array(arr)) => {
            for item in arr {
                if let Value::Map(m) = item
                    && eval_child(m)?
                {
                    return Ok(Some(true));
                }
            }
            Ok(Some(false))
        }
        Some(Value::Null) => Ok(Some(false)),
        _ => Ok(None),
    }
}

fn infer_numeric_operand_type(resource: Option<&ResourceDef>, expr: &Expr) -> Option<AttrType> {
    infer_operand_type(resource, expr).or(match expr {
        Expr::Lit(Value::Int(_)) => Some(AttrType::Integer),
        Expr::Lit(Value::Float(_)) => Some(AttrType::Float),
        _ => None,
    })
}

fn infer_operand_type(resource: Option<&ResourceDef>, expr: &Expr) -> Option<AttrType> {
    match expr {
        Expr::Ref(r) if r.path.is_empty() => resource.and_then(|res| field_type(res, &r.field)),
        Expr::Cast { ty, .. } => Some(*ty),
        Expr::Unary {
            op: UnaryOp::Neg,
            expr,
        } => infer_numeric_operand_type(resource, expr),
        Expr::Binary {
            op: BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div,
            left,
            right,
        } => promote_numeric_types(
            infer_numeric_operand_type(resource, left),
            infer_numeric_operand_type(resource, right),
        ),
        Expr::Binary {
            op: BinaryOp::Rem, ..
        } => Some(AttrType::Integer),
        Expr::Call {
            func: BuiltinFn::Lower | BuiltinFn::Upper | BuiltinFn::Trim,
            args,
        } => args
            .first()
            .and_then(|a| infer_operand_type(resource, a))
            .map(|t| {
                if t == AttrType::CiString {
                    AttrType::CiString
                } else {
                    AttrType::String
                }
            }),
        Expr::Call {
            func: BuiltinFn::Concat | BuiltinFn::StringJoin,
            args,
        } => {
            if args
                .iter()
                .any(|a| infer_operand_type(resource, a) == Some(AttrType::CiString))
            {
                Some(AttrType::CiString)
            } else {
                Some(AttrType::String)
            }
        }
        Expr::Binary {
            op: BinaryOp::Concat,
            left,
            right,
        } => {
            if infer_operand_type(resource, left) == Some(AttrType::CiString)
                || infer_operand_type(resource, right) == Some(AttrType::CiString)
            {
                Some(AttrType::CiString)
            } else {
                Some(AttrType::String)
            }
        }
        Expr::Call {
            func: BuiltinFn::Coalesce,
            args,
        } => {
            let mut acc: Option<(&Expr, AttrType)> = None;
            for arg in args {
                let Some(t) = infer_operand_type(resource, arg) else {
                    continue;
                };
                acc = match acc {
                    None => Some((arg, t)),
                    Some((prev_e, prev_t)) => {
                        let unified =
                            unify_branch_types(prev_e, Some(prev_t), arg, Some(t), "coalesce")
                                .ok()
                                .flatten()
                                .unwrap_or(prev_t);
                        let next_e = if unified == t && !matches!(arg, Expr::Lit(Value::String(_)))
                        {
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
        Expr::If {
            then_expr,
            else_expr,
            ..
        } => {
            let tt = infer_operand_type(resource, then_expr);
            let et = infer_operand_type(resource, else_expr);
            unify_branch_types(then_expr, tt, else_expr, et, "if")
                .ok()
                .flatten()
                .or(tt)
                .or(et)
        }
        Expr::Plan(node) => match node.as_ref() {
            PlanNode::Projected(p) => infer_operand_type(resource, p.inner()),
            PlanNode::Keyset(k) => infer_operand_type(resource, k.inner()),
            PlanNode::Client(c) => infer_operand_type(resource, &c.0),
            PlanNode::Traversal(_) => Some(AttrType::Boolean),
        },
        _ => None,
    }
}

/// Numeric- and type-aware comparison for expression evaluation (§4.4).
/// Unlike `Value::cmp` (which keeps `Int(1) != Float(1.0)` to preserve `Eq + Hash`),
/// expression comparisons treat numerically equal `Int`/`Float`/`Decimal` values as equal.
pub fn compare_expr_values(ty: Option<AttrType>, a: &Value, b: &Value) -> Ordering {
    // Handle cross-representation numeric equality (`Int` vs `Float`, `Decimal` vs `Int`/`Float`,
    // `Float` attribute stored as canonical string vs `Int`/`Float`).
    match (ty, a, b) {
        (_, Value::Int(x), Value::Float(y)) => (*x as f64).total_cmp(y),
        (_, Value::Float(x), Value::Int(y)) => x.total_cmp(&(*y as f64)),
        (Some(AttrType::Decimal), Value::String(x), Value::Int(y)) => {
            if let Some(ord) = compare_decimal(x, &y.to_string()) {
                return ord;
            }
            compare_typed(ty, a, b)
        }
        (Some(AttrType::Decimal), Value::Int(x), Value::String(y)) => {
            if let Some(ord) = compare_decimal(&x.to_string(), y) {
                return ord;
            }
            compare_typed(ty, a, b)
        }
        (Some(AttrType::Decimal), Value::String(x), Value::Float(y)) => {
            if let Some(ord) = compare_decimal(x, &y.to_string()) {
                return ord;
            }
            compare_typed(ty, a, b)
        }
        (Some(AttrType::Decimal), Value::Float(x), Value::String(y)) => {
            if let Some(ord) = compare_decimal(&x.to_string(), y) {
                return ord;
            }
            compare_typed(ty, a, b)
        }
        (Some(AttrType::Float), Value::String(x), Value::Float(y)) => {
            if let Ok(xf) = x.parse::<f64>() {
                return xf.total_cmp(y);
            }
            compare_typed(ty, a, b)
        }
        (Some(AttrType::Float), Value::Float(x), Value::String(y)) => {
            if let Ok(yf) = y.parse::<f64>() {
                return x.total_cmp(&yf);
            }
            compare_typed(ty, a, b)
        }
        (Some(AttrType::Float), Value::String(x), Value::Int(y)) => {
            if let Ok(xf) = x.parse::<f64>() {
                return xf.total_cmp(&(*y as f64));
            }
            compare_typed(ty, a, b)
        }
        (Some(AttrType::Float), Value::Int(x), Value::String(y)) => {
            if let Ok(yf) = y.parse::<f64>() {
                return (*x as f64).total_cmp(&yf);
            }
            compare_typed(ty, a, b)
        }
        _ => compare_typed(ty, a, b),
    }
}

fn eval_binary(op: BinaryOp, left: &Expr, right: &Expr, ctx: &EvalContext<'_>) -> Result<Value> {
    let l_ty = infer_operand_type(ctx.resource, left);
    let r_ty = infer_operand_type(ctx.resource, right);
    let ty = unify_branch_types(left, l_ty, right, r_ty, "binary")
        .ok()
        .flatten()
        .or(l_ty)
        .or(r_ty);

    match op {
        BinaryOp::Eq
        | BinaryOp::Ne
        | BinaryOp::Lt
        | BinaryOp::Lte
        | BinaryOp::Gt
        | BinaryOp::Gte => {
            let l = eval_expr(left, ctx)?;
            let r = eval_expr(right, ctx)?;
            if l.is_null() || r.is_null() {
                return Ok(Value::Null);
            }
            let ord = compare_expr_values(ty, &l, &r);
            let result = match op {
                BinaryOp::Eq => ord == Ordering::Equal,
                BinaryOp::Ne => ord != Ordering::Equal,
                BinaryOp::Lt => ord == Ordering::Less,
                BinaryOp::Lte => ord != Ordering::Greater,
                BinaryOp::Gt => ord == Ordering::Greater,
                BinaryOp::Gte => ord != Ordering::Less,
                _ => unreachable!(),
            };
            Ok(Value::Bool(result))
        }
        BinaryOp::IsDistinctFrom | BinaryOp::IsNotDistinctFrom => {
            let l = eval_expr(left, ctx)?;
            let r = eval_expr(right, ctx)?;
            let distinct = match (l.is_null(), r.is_null()) {
                (true, true) => false,
                (true, false) | (false, true) => true,
                (false, false) => compare_expr_values(ty, &l, &r) != Ordering::Equal,
            };
            Ok(Value::Bool(if op == BinaryOp::IsDistinctFrom {
                distinct
            } else {
                !distinct
            }))
        }
        BinaryOp::In => {
            let r = eval_expr(right, ctx)?;
            let items = match r {
                Value::Null => return Ok(Value::Null),
                Value::Array(items) => items,
                other => {
                    return Err(Error::TypeMismatch {
                        field: "in".into(),
                        expected: "array".into(),
                        got: other.type_name().into(),
                    });
                }
            };
            // Empty list is always false, even when the left side is null (§4.1).
            if items.is_empty() {
                return Ok(Value::Bool(false));
            }
            let l = eval_expr(left, ctx)?;
            if l.is_null() {
                return Ok(Value::Null);
            }
            let elem_ty = infer_operand_type(ctx.resource, left).or(match ty {
                Some(AttrType::Array { of }) => Some(*of),
                _ => None,
            });
            let mut saw_null = false;
            for item in &items {
                if item.is_null() {
                    saw_null = true;
                } else if compare_expr_values(elem_ty, &l, item) == Ordering::Equal {
                    return Ok(Value::Bool(true));
                }
            }
            Ok(if saw_null {
                Value::Null
            } else {
                Value::Bool(false)
            })
        }
        BinaryOp::Has => {
            let l = eval_expr(left, ctx)?;
            let r = eval_expr(right, ctx)?;
            if l.is_null() || r.is_null() {
                return Ok(Value::Null);
            }
            let Value::Array(items) = l else {
                return Err(Error::TypeMismatch {
                    field: "has".into(),
                    expected: "array".into(),
                    got: l.type_name().into(),
                });
            };
            let elem_ty = match infer_operand_type(ctx.resource, left) {
                Some(AttrType::Array { of }) => Some(*of),
                _ => None,
            };
            let found = items.iter().any(|item| {
                !item.is_null() && compare_expr_values(elem_ty, item, &r) == Ordering::Equal
            });
            Ok(Value::Bool(found))
        }
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem => {
            let l = eval_expr(left, ctx)?;
            let r = eval_expr(right, ctx)?;
            if l.is_null() || r.is_null() {
                return Ok(Value::Null);
            }
            let l_num_ty = infer_numeric_operand_type(ctx.resource, left);
            let r_num_ty = infer_numeric_operand_type(ctx.resource, right);
            eval_arith(op, l, r, l_num_ty, r_num_ty)
        }
        BinaryOp::Concat => {
            let l = eval_expr(left, ctx)?;
            let r = eval_expr(right, ctx)?;
            if l.is_null() || r.is_null() {
                return Ok(Value::Null);
            }
            let mut out = String::new();
            push_concat_value(&mut out, &l);
            push_concat_value(&mut out, &r);
            Ok(Value::String(out))
        }
    }
}

fn eval_neg(val: Value, ty: Option<AttrType>) -> Result<Value> {
    match val {
        Value::Null => Ok(Value::Null),
        Value::Int(n) => n
            .checked_neg()
            .map(Value::Int)
            .ok_or_else(|| Error::Invalid("integer overflow in unary negation".into())),
        Value::Float(f) => Ok(Value::Float(-f)),
        Value::String(s) => {
            if ty == Some(AttrType::Decimal)
                && let Ok(d) = s.parse::<rust_decimal::Decimal>()
            {
                return Ok(Value::String((-d).to_string()));
            }
            if ty.is_none()
                && let Ok(d) = s.parse::<rust_decimal::Decimal>()
            {
                return Ok(Value::String((-d).to_string()));
            }
            if let Ok(f) = s.parse::<f64>() {
                let negated = -f;
                if negated.is_finite() {
                    return Ok(Value::Float(negated));
                }
            }
            Err(Error::TypeMismatch {
                field: "neg".into(),
                expected: "numeric".into(),
                got: "string".into(),
            })
        }
        other => Err(Error::TypeMismatch {
            field: "neg".into(),
            expected: "numeric".into(),
            got: other.type_name().into(),
        }),
    }
}

fn value_numeric_type(val: &Value) -> Option<AttrType> {
    match val {
        Value::Int(_) => Some(AttrType::Integer),
        Value::Float(_) => Some(AttrType::Float),
        _ => None,
    }
}

fn as_decimal_numeric(val: &Value, ty: Option<AttrType>) -> Option<rust_decimal::Decimal> {
    match val {
        Value::Int(n) => Some(rust_decimal::Decimal::from(*n)),
        Value::String(s) if ty == Some(AttrType::Decimal) || ty.is_none() => {
            s.parse::<rust_decimal::Decimal>().ok()
        }
        _ => None,
    }
}

fn as_f64_numeric(val: &Value, ty: Option<AttrType>) -> Option<f64> {
    match val {
        Value::Int(n) => Some(*n as f64),
        Value::Float(f) => Some(*f),
        Value::String(s) if matches!(ty, Some(AttrType::Float | AttrType::Decimal)) => {
            s.parse::<f64>().ok()
        }
        _ => None,
    }
}

fn eval_arith(
    op: BinaryOp,
    l: Value,
    r: Value,
    l_ty: Option<AttrType>,
    r_ty: Option<AttrType>,
) -> Result<Value> {
    if let (Value::Int(a), Value::Int(b)) = (&l, &r)
        && !matches!(
            promote_numeric_types(l_ty, r_ty),
            Some(AttrType::Decimal | AttrType::Float)
        )
    {
        return match op {
            BinaryOp::Add => a
                .checked_add(*b)
                .map(Value::Int)
                .ok_or_else(|| Error::Invalid("integer overflow in addition".into())),
            BinaryOp::Sub => a
                .checked_sub(*b)
                .map(Value::Int)
                .ok_or_else(|| Error::Invalid("integer overflow in subtraction".into())),
            BinaryOp::Mul => a
                .checked_mul(*b)
                .map(Value::Int)
                .ok_or_else(|| Error::Invalid("integer overflow in multiplication".into())),
            BinaryOp::Div => {
                if *b == 0 {
                    Ok(Value::Null)
                } else {
                    a.checked_div(*b)
                        .map(Value::Int)
                        .ok_or_else(|| Error::Invalid("integer overflow in division".into()))
                }
            }
            BinaryOp::Rem => {
                if *b == 0 {
                    Ok(Value::Null)
                } else {
                    a.checked_rem(*b)
                        .map(Value::Int)
                        .ok_or_else(|| Error::Invalid("integer overflow in remainder".into()))
                }
            }
            _ => unreachable!(),
        };
    }

    if op == BinaryOp::Rem {
        return Err(Error::TypeMismatch {
            field: "rem".into(),
            expected: "integer".into(),
            got: format!("{} % {}", l.type_name(), r.type_name()),
        });
    }

    let promoted = promote_numeric_types(
        l_ty.or_else(|| value_numeric_type(&l)),
        r_ty.or_else(|| value_numeric_type(&r)),
    );

    if promoted == Some(AttrType::Decimal)
        && let (Some(a), Some(b)) = (as_decimal_numeric(&l, l_ty), as_decimal_numeric(&r, r_ty))
    {
        let res = match op {
            BinaryOp::Add => a
                .checked_add(b)
                .ok_or_else(|| Error::Invalid("decimal overflow in addition".into()))?,
            BinaryOp::Sub => a
                .checked_sub(b)
                .ok_or_else(|| Error::Invalid("decimal overflow in subtraction".into()))?,
            BinaryOp::Mul => a
                .checked_mul(b)
                .ok_or_else(|| Error::Invalid("decimal overflow in multiplication".into()))?,
            BinaryOp::Div => {
                if b.is_zero() {
                    return Ok(Value::Null);
                }
                a.checked_div(b)
                    .ok_or_else(|| Error::Invalid("decimal overflow in division".into()))?
            }
            _ => unreachable!(),
        };
        return Ok(Value::String(res.to_string()));
    }

    let float_l_ty = l_ty.or(promoted);
    let float_r_ty = r_ty.or(promoted);
    if let (Some(a), Some(b)) = (
        as_f64_numeric(&l, float_l_ty),
        as_f64_numeric(&r, float_r_ty),
    ) {
        let res = match op {
            BinaryOp::Add => a + b,
            BinaryOp::Sub => a - b,
            BinaryOp::Mul => a * b,
            BinaryOp::Div => {
                if b == 0.0 {
                    return Ok(Value::Null);
                }
                a / b
            }
            _ => unreachable!(),
        };
        if !res.is_finite() {
            return Err(Error::Invalid("non-finite floating-point result".into()));
        }
        return Ok(Value::Float(res));
    }

    Err(Error::TypeMismatch {
        field: format!("{op:?}").to_lowercase(),
        expected: "numeric".into(),
        got: format!("{} and {}", l.type_name(), r.type_name()),
    })
}

fn push_concat_value(out: &mut String, val: &Value) {
    match val {
        Value::String(s) => out.push_str(s),
        Value::Int(n) => out.push_str(&n.to_string()),
        Value::Float(f) => out.push_str(&f.to_string()),
        Value::Bool(b) => out.push_str(&b.to_string()),
        Value::Uuid(u) => out.push_str(&u.to_string()),
        other => out.push_str(&other.to_string()),
    }
}

fn eval_call(func: BuiltinFn, args: &[Expr], ctx: &EvalContext<'_>) -> Result<Value> {
    match func {
        BuiltinFn::Coalesce => {
            for arg in args {
                let val = eval_expr(arg, ctx)?;
                if !val.is_null() {
                    return Ok(val);
                }
            }
            Ok(Value::Null)
        }
        BuiltinFn::Lower | BuiltinFn::Upper | BuiltinFn::Trim | BuiltinFn::StringLength => {
            let [arg] = args else {
                return Err(Error::Invalid(format!(
                    "`{}` expects 1 argument, got {}",
                    func.name(),
                    args.len()
                )));
            };
            match eval_expr(arg, ctx)? {
                Value::Null => Ok(Value::Null),
                Value::String(s) => Ok(match func {
                    BuiltinFn::Lower => Value::String(s.to_lowercase()),
                    BuiltinFn::Upper => Value::String(s.to_uppercase()),
                    BuiltinFn::Trim => Value::String(s.trim().to_string()),
                    BuiltinFn::StringLength => Value::Int(s.chars().count() as i64),
                    _ => unreachable!(),
                }),
                other => Err(Error::TypeMismatch {
                    field: func.name().into(),
                    expected: "string".into(),
                    got: other.type_name().into(),
                }),
            }
        }
        BuiltinFn::Length => {
            let [arg] = args else {
                return Err(Error::Invalid(format!(
                    "`length` expects 1 argument, got {}",
                    args.len()
                )));
            };
            match eval_expr(arg, ctx)? {
                Value::Null => Ok(Value::Null),
                Value::String(s) => Ok(Value::Int(s.chars().count() as i64)),
                Value::Array(a) => Ok(Value::Int(a.len() as i64)),
                other => Err(Error::TypeMismatch {
                    field: "length".into(),
                    expected: "string or array".into(),
                    got: other.type_name().into(),
                }),
            }
        }
        BuiltinFn::Concat => {
            let mut out = String::new();
            for arg in args {
                let val = eval_expr(arg, ctx)?;
                if val.is_null() {
                    return Ok(Value::Null);
                }
                push_concat_value(&mut out, &val);
            }
            Ok(Value::String(out))
        }
        BuiltinFn::StringJoin => {
            let Some((sep_expr, item_exprs)) = args.split_first() else {
                return Err(Error::Invalid(
                    "`string_join` requires a separator argument".into(),
                ));
            };
            let sep = match eval_expr(sep_expr, ctx)? {
                Value::Null => return Ok(Value::Null),
                Value::String(s) => s,
                other => {
                    return Err(Error::TypeMismatch {
                        field: "string_join".into(),
                        expected: "string".into(),
                        got: other.type_name().into(),
                    });
                }
            };
            let mut pieces = Vec::new();
            for item_expr in item_exprs {
                let val = eval_expr(item_expr, ctx)?;
                if !val.is_null() {
                    let mut buf = String::new();
                    push_concat_value(&mut buf, &val);
                    pieces.push(buf);
                }
            }
            Ok(Value::String(pieces.join(&sep)))
        }
        BuiltinFn::Contains
        | BuiltinFn::StartsWith
        | BuiltinFn::EndsWith
        | BuiltinFn::Like
        | BuiltinFn::ILike => {
            let [haystack_expr, needle_expr] = args else {
                return Err(Error::Invalid(format!(
                    "`{}` expects 2 arguments, got {}",
                    func.name(),
                    args.len()
                )));
            };
            let haystack = eval_expr(haystack_expr, ctx)?;
            let needle = eval_expr(needle_expr, ctx)?;
            if haystack.is_null() || needle.is_null() {
                return Ok(Value::Null);
            }
            let Value::String(needle_str) = needle else {
                return Err(Error::TypeMismatch {
                    field: func.name().into(),
                    expected: "string".into(),
                    got: needle.type_name().into(),
                });
            };
            let ci = func == BuiltinFn::ILike
                || infer_operand_type(ctx.resource, haystack_expr) == Some(AttrType::CiString);
            let matched = match func {
                BuiltinFn::Contains => {
                    text_matches(Some(&haystack), &needle_str, ci, |t, n| t.contains(n))
                }
                BuiltinFn::StartsWith => {
                    text_matches(Some(&haystack), &needle_str, ci, |t, n| t.starts_with(n))
                }
                BuiltinFn::EndsWith => {
                    text_matches(Some(&haystack), &needle_str, ci, |t, n| t.ends_with(n))
                }
                BuiltinFn::Like | BuiltinFn::ILike => {
                    text_matches(Some(&haystack), &needle_str, ci, like_matches)
                }
                _ => unreachable!(),
            };
            Ok(Value::Bool(matched))
        }
        BuiltinFn::Now | BuiltinFn::Today => Err(Error::Invalid(format!(
            "unfilled `{}` call: run `fill_template` before evaluation",
            func.name()
        ))),
    }
}

fn eval_cast(val: Value, ty: AttrType) -> Result<Value> {
    match (ty, val) {
        (AttrType::Integer, Value::Int(n)) => Ok(Value::Int(n)),
        (AttrType::Integer, Value::Float(f)) => Ok(Value::Int(f as i64)),
        (AttrType::Integer, Value::String(s)) => {
            s.trim()
                .parse::<i64>()
                .map(Value::Int)
                .map_err(|_| Error::TypeMismatch {
                    field: "cast".into(),
                    expected: "integer".into(),
                    got: format!("string `{s}`"),
                })
        }
        (AttrType::Float, Value::Float(f)) => Ok(Value::Float(f)),
        (AttrType::Float, Value::Int(n)) => Ok(Value::Float(n as f64)),
        (AttrType::Float, Value::String(s)) => {
            crate::types::Float::parse(&s).map(|f| Value::String(f.as_str().to_string()))
        }
        (AttrType::Decimal, Value::Int(n)) => {
            Ok(Value::String(rust_decimal::Decimal::from(n).to_string()))
        }
        (AttrType::Decimal, Value::Float(f)) => rust_decimal::Decimal::try_from(f)
            .map(|d| Value::String(d.to_string()))
            .map_err(|_| Error::Invalid(format!("cannot cast float `{f}` to decimal"))),
        (AttrType::Decimal, Value::String(s)) => {
            crate::types::Decimal::parse(&s).map(|d| Value::String(d.as_str().to_string()))
        }
        (AttrType::Boolean, Value::Bool(b)) => Ok(Value::Bool(b)),
        (AttrType::Uuid, Value::Uuid(u)) => Ok(Value::Uuid(u)),
        (AttrType::Uuid, Value::String(s)) => {
            uuid::Uuid::parse_str(&s)
                .map(Value::Uuid)
                .map_err(|_| Error::TypeMismatch {
                    field: "cast".into(),
                    expected: "uuid".into(),
                    got: format!("string `{s}`"),
                })
        }
        (AttrType::String | AttrType::CiString | AttrType::Atom { .. }, Value::String(s)) => {
            Ok(Value::String(s))
        }
        (AttrType::String | AttrType::CiString | AttrType::Atom { .. }, other) => {
            let mut out = String::new();
            push_concat_value(&mut out, &other);
            Ok(Value::String(out))
        }
        (_, other) => Ok(other),
    }
}
