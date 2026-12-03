use crate::error::{Error, Result};
use crate::resource::{AttrType, ResourceDef};
use crate::value::Value;

use super::ast::{BinaryOp, BuiltinFn, Expr, PlanNode, UnaryOp};

/// Looks up the static [`AttrType`] of a local attribute, calculation, or aggregate.
pub fn field_type(resource: &ResourceDef, field: &str) -> Option<AttrType> {
    resource
        .attribute(field)
        .map(|a| a.ty)
        .or_else(|| resource.calculation(field).map(|c| c.ty))
        .or_else(|| resource.aggregate(field).map(|a| a.ty))
}

fn is_numeric(ty: AttrType) -> bool {
    matches!(ty, AttrType::Integer | AttrType::Float | AttrType::Decimal)
}

fn is_text(ty: AttrType) -> bool {
    matches!(
        ty,
        AttrType::String | AttrType::CiString | AttrType::Atom { .. }
    )
}

fn is_string_backed(ty: AttrType) -> bool {
    matches!(
        ty,
        AttrType::String
            | AttrType::CiString
            | AttrType::Atom { .. }
            | AttrType::Date
            | AttrType::UtcDatetime { .. }
            | AttrType::Decimal
            | AttrType::Float
            | AttrType::Uuid
            | AttrType::Inet
            | AttrType::Binary
            | AttrType::Vector { .. }
    )
}

/// Numeric promotion order matching Postgres and Ash:
/// `int` + `decimal` -> `decimal`; `int` or `decimal` + `float` -> `float`.
pub fn promote_numeric_types(a: Option<AttrType>, b: Option<AttrType>) -> Option<AttrType> {
    match (a, b) {
        (Some(AttrType::Float), _) | (_, Some(AttrType::Float)) => Some(AttrType::Float),
        (Some(AttrType::Decimal), _) | (_, Some(AttrType::Decimal)) => Some(AttrType::Decimal),
        (Some(AttrType::Integer), _) | (_, Some(AttrType::Integer)) => Some(AttrType::Integer),
        _ => None,
    }
}

fn promote_numeric(a: Option<AttrType>, b: Option<AttrType>, op: &str) -> Result<Option<AttrType>> {
    if let Some(ta) = a
        && !is_numeric(ta)
    {
        return Err(Error::TypeMismatch {
            field: op.into(),
            expected: "numeric".into(),
            got: ta.name().into(),
        });
    }
    if let Some(tb) = b
        && !is_numeric(tb)
    {
        return Err(Error::TypeMismatch {
            field: op.into(),
            expected: "numeric".into(),
            got: tb.name().into(),
        });
    }
    Ok(promote_numeric_types(a, b))
}

/// Unifies two expression branch types (for `coalesce`, `if`, and binary comparisons),
/// preferring concrete non-literal types over weak string literals, promoting mixed numeric
/// types (`Float > Decimal > Integer`), preserving `CiString`, and rejecting incompatible pairs.
pub fn unify_branch_types(
    a_expr: &Expr,
    a_ty: Option<AttrType>,
    b_expr: &Expr,
    b_ty: Option<AttrType>,
    field: &str,
) -> Result<Option<AttrType>> {
    if !types_compatible(a_expr, a_ty, b_expr, b_ty) {
        return Err(Error::TypeMismatch {
            field: field.into(),
            expected: a_ty.map_or("any", AttrType::name).into(),
            got: b_ty.map_or("any", AttrType::name).into(),
        });
    }
    Ok(match (a_ty, b_ty) {
        (None, other) | (other, None) => other,
        (Some(a), Some(b)) if a == b => Some(a),
        (Some(a), Some(b)) if is_numeric(a) && is_numeric(b) => {
            promote_numeric_types(Some(a), Some(b))
        }
        (Some(AttrType::CiString), Some(b)) | (Some(b), Some(AttrType::CiString)) if is_text(b) => {
            Some(AttrType::CiString)
        }
        (Some(AttrType::String), Some(b))
            if matches!(a_expr, Expr::Lit(Value::String(_))) && is_string_backed(b) =>
        {
            Some(b)
        }
        (Some(a), Some(AttrType::String))
            if matches!(b_expr, Expr::Lit(Value::String(_))) && is_string_backed(a) =>
        {
            Some(a)
        }
        (
            Some(AttrType::UtcDatetime { precision: p1 }),
            Some(AttrType::UtcDatetime { precision: p2 }),
        ) => {
            use crate::types::TimePrecision;
            let best = match (p1, p2) {
                (TimePrecision::Microsecond, _) | (_, TimePrecision::Microsecond) => {
                    TimePrecision::Microsecond
                }
                _ => TimePrecision::Second,
            };
            Some(AttrType::UtcDatetime { precision: best })
        }
        (Some(a), Some(_)) => Some(a),
    })
}

/// Returns the concrete [`AttrType`] of non-string scalar literals (`Int`, `Float`, `Bool`,
/// `Uuid`). String literals stay weak (`None`) so they can adopt a sibling branch's or
/// comparison's concrete string-backed type (`Decimal`, `Float`, `UtcDatetime`, `CiString`).
pub fn strong_lit_type(expr: &Expr) -> Option<AttrType> {
    match expr {
        Expr::Lit(Value::Int(_)) => Some(AttrType::Integer),
        Expr::Lit(Value::Float(_)) => Some(AttrType::Float),
        Expr::Lit(Value::Bool(_)) => Some(AttrType::Boolean),
        Expr::Lit(Value::Uuid(_)) => Some(AttrType::Uuid),
        _ => None,
    }
}

/// Unifies branch types across a sequence of expressions (`coalesce`, `if`) using `type_of`.
/// When `strict` is true, incompatible branch types return [`Error::TypeMismatch`]; when false,
/// incompatible pairs preserve the previously accumulated type.
pub fn unify_expr_types<'a, I, F>(
    exprs: I,
    field: &str,
    strict: bool,
    mut type_of: F,
) -> Result<Option<AttrType>>
where
    I: IntoIterator<Item = &'a Expr>,
    F: FnMut(&'a Expr) -> Result<Option<AttrType>>,
{
    let mut acc: Option<(&'a Expr, AttrType)> = None;
    for expr in exprs {
        let Some(ty) = type_of(expr)? else {
            continue;
        };
        acc = match acc {
            None => Some((expr, ty)),
            Some((prev_expr, prev_ty)) => {
                let unified =
                    match unify_branch_types(prev_expr, Some(prev_ty), expr, Some(ty), field) {
                        Ok(u) => u.unwrap_or(prev_ty),
                        Err(err) if strict => return Err(err),
                        Err(_) => prev_ty,
                    };
                // Once a non-literal concrete type is chosen, mark `acc_expr` as that
                // non-literal expression so later weak string literals cannot override it.
                let next_expr = if unified == ty && !matches!(expr, Expr::Lit(Value::String(_))) {
                    expr
                } else {
                    prev_expr
                };
                Some((next_expr, unified))
            }
        };
    }
    Ok(acc.map(|(_, ty)| ty))
}

fn lit_type(val: &Value) -> Option<AttrType> {
    match val {
        Value::Null => None,
        Value::Bool(_) => Some(AttrType::Boolean),
        Value::Int(_) => Some(AttrType::Integer),
        Value::Float(_) => Some(AttrType::Float),
        Value::Uuid(_) => Some(AttrType::Uuid),
        Value::String(_) => Some(AttrType::String),
        Value::Map(_) => Some(AttrType::Map),
        Value::Array(_) => None,
    }
}

fn types_compatible(
    left: &Expr,
    left_ty: Option<AttrType>,
    right: &Expr,
    right_ty: Option<AttrType>,
) -> bool {
    match (left_ty, right_ty) {
        (None, _) | (_, None) => true,
        (Some(a), Some(b)) if a == b => true,
        // Numeric types are mutually comparable (Int / Float / Decimal).
        (Some(a), Some(b)) if is_numeric(a) && is_numeric(b) => true,
        // String / CiString / Atom are mutually comparable.
        (Some(a), Some(b)) if is_text(a) && is_text(b) => true,
        // UtcDatetime with different precisions are comparable.
        (Some(AttrType::UtcDatetime { .. }), Some(AttrType::UtcDatetime { .. })) => true,
        // String literals coerce to any text-backed AttrType (Decimal, Float, Date,
        // UtcDatetime, Uuid, Inet, Binary, Vector, CiString, Atom).
        (Some(a), Some(AttrType::String))
            if matches!(right, Expr::Lit(Value::String(_))) && is_string_backed(a) =>
        {
            true
        }
        (Some(AttrType::String), Some(b))
            if matches!(left, Expr::Lit(Value::String(_))) && is_string_backed(b) =>
        {
            true
        }
        // Arrays of compatible element types.
        (Some(AttrType::Array { of: a }), Some(AttrType::Array { of: b })) => {
            a == b || (is_numeric(*a) && is_numeric(*b)) || (is_text(*a) && is_text(*b))
        }
        _ => false,
    }
}

fn check_expected(expr: &Expr, actual: Option<AttrType>, expected: Option<AttrType>) -> Result<()> {
    let (Some(got), Some(want)) = (actual, expected) else {
        return Ok(());
    };
    if got == want {
        return Ok(());
    }
    if is_numeric(got) && is_numeric(want) {
        return Ok(());
    }
    if is_text(got) && is_text(want) {
        return Ok(());
    }
    if matches!(got, AttrType::UtcDatetime { .. }) && matches!(want, AttrType::UtcDatetime { .. }) {
        return Ok(());
    }
    if got == AttrType::String
        && matches!(expr, Expr::Lit(Value::String(_)))
        && is_string_backed(want)
    {
        return Ok(());
    }
    Err(Error::TypeMismatch {
        field: "expression".into(),
        expected: want.name().into(),
        got: got.name().into(),
    })
}

/// Bottom-up type synthesis + top-down expected-type checking.
pub fn typecheck_expr(
    resource: &ResourceDef,
    expr: &Expr,
    expected: Option<AttrType>,
) -> Result<Option<AttrType>> {
    let inferred = synth_type(resource, expr)?;
    check_expected(expr, inferred, expected)?;
    Ok(inferred.or(expected))
}

/// Synthesizes the [`AttrType`] of `expr` and validates all sub-expressions.
pub fn synth_type(resource: &ResourceDef, expr: &Expr) -> Result<Option<AttrType>> {
    match expr {
        Expr::Lit(val) => Ok(lit_type(val)),
        Expr::Ref(r) => {
            if r.path.is_empty() {
                Ok(field_type(resource, &r.field))
            } else {
                Ok(None)
            }
        }
        Expr::Template(_) => Ok(None),
        Expr::Fragment(_) => Ok(None),
        Expr::Parent(_) => Ok(None),
        Expr::Cast { expr, ty } => {
            synth_type(resource, expr)?;
            Ok(Some(*ty))
        }
        Expr::Unary { op, expr } => {
            let inner = synth_type(resource, expr)?;
            match op {
                UnaryOp::Not => {
                    if let Some(t) = inner
                        && t != AttrType::Boolean
                    {
                        return Err(Error::TypeMismatch {
                            field: "not".into(),
                            expected: "boolean".into(),
                            got: t.name().into(),
                        });
                    }
                    Ok(Some(AttrType::Boolean))
                }
                UnaryOp::IsNil => Ok(Some(AttrType::Boolean)),
                UnaryOp::Neg => {
                    if let Some(t) = inner
                        && !is_numeric(t)
                    {
                        return Err(Error::TypeMismatch {
                            field: "neg".into(),
                            expected: "numeric".into(),
                            got: t.name().into(),
                        });
                    }
                    Ok(inner)
                }
            }
        }
        Expr::And(parts) | Expr::Or(parts) => {
            let op = if matches!(expr, Expr::And(_)) {
                "and"
            } else {
                "or"
            };
            for part in parts {
                let t = synth_type(resource, part)?;
                if let Some(t) = t
                    && t != AttrType::Boolean
                {
                    return Err(Error::TypeMismatch {
                        field: op.into(),
                        expected: "boolean".into(),
                        got: t.name().into(),
                    });
                }
            }
            Ok(Some(AttrType::Boolean))
        }
        Expr::Binary { op, left, right } => {
            let lt = synth_type(resource, left)?;
            let rt = synth_type(resource, right)?;
            match op {
                BinaryOp::Eq
                | BinaryOp::Ne
                | BinaryOp::Lt
                | BinaryOp::Lte
                | BinaryOp::Gt
                | BinaryOp::Gte
                | BinaryOp::IsDistinctFrom
                | BinaryOp::IsNotDistinctFrom => {
                    if !types_compatible(left, lt, right, rt) {
                        return Err(Error::TypeMismatch {
                            field: format!("{op:?}").to_lowercase(),
                            expected: lt.map_or("any", AttrType::name).into(),
                            got: rt.map_or("any", AttrType::name).into(),
                        });
                    }
                    Ok(Some(AttrType::Boolean))
                }
                BinaryOp::In => {
                    if let Expr::Lit(Value::Array(items)) = right.as_ref() {
                        for item in items {
                            if !item.is_null() {
                                let item_expr = Expr::Lit(item.clone());
                                let it = lit_type(item);
                                if !types_compatible(left, lt, &item_expr, it) {
                                    return Err(Error::TypeMismatch {
                                        field: "in".into(),
                                        expected: lt.map_or("any", AttrType::name).into(),
                                        got: it.map_or("any", AttrType::name).into(),
                                    });
                                }
                            }
                        }
                    } else if let Some(AttrType::Array { of }) = rt {
                        let elem_dummy = Expr::Lit(Value::Null);
                        if !types_compatible(left, lt, &elem_dummy, Some(*of)) {
                            return Err(Error::TypeMismatch {
                                field: "in".into(),
                                expected: lt.map_or("any", AttrType::name).into(),
                                got: of.name().into(),
                            });
                        }
                    } else if let Some(t) = rt {
                        return Err(Error::TypeMismatch {
                            field: "in".into(),
                            expected: "array".into(),
                            got: t.name().into(),
                        });
                    }
                    Ok(Some(AttrType::Boolean))
                }
                BinaryOp::Has => {
                    if let Some(t) = lt {
                        match t {
                            AttrType::Array { of } => {
                                let elem_dummy = Expr::Lit(Value::Null);
                                if !types_compatible(&elem_dummy, Some(*of), right, rt) {
                                    return Err(Error::TypeMismatch {
                                        field: "has".into(),
                                        expected: of.name().into(),
                                        got: rt.map_or("any", AttrType::name).into(),
                                    });
                                }
                            }
                            other => {
                                return Err(Error::TypeMismatch {
                                    field: "has".into(),
                                    expected: "array".into(),
                                    got: other.name().into(),
                                });
                            }
                        }
                    }
                    Ok(Some(AttrType::Boolean))
                }
                BinaryOp::Add => promote_numeric(lt, rt, "add"),
                BinaryOp::Sub => promote_numeric(lt, rt, "sub"),
                BinaryOp::Mul => promote_numeric(lt, rt, "mul"),
                BinaryOp::Div => promote_numeric(lt, rt, "div"),
                BinaryOp::Rem => {
                    for t in [lt, rt].into_iter().flatten() {
                        if t != AttrType::Integer {
                            return Err(Error::TypeMismatch {
                                field: "rem".into(),
                                expected: "integer".into(),
                                got: t.name().into(),
                            });
                        }
                    }
                    Ok(Some(AttrType::Integer))
                }
                BinaryOp::Concat => {
                    if lt == Some(AttrType::CiString) || rt == Some(AttrType::CiString) {
                        Ok(Some(AttrType::CiString))
                    } else {
                        Ok(Some(AttrType::String))
                    }
                }
            }
        }
        Expr::Call { func, args } => {
            let arg_types: Vec<Option<AttrType>> = args
                .iter()
                .map(|a| synth_type(resource, a))
                .collect::<Result<Vec<_>>>()?;
            match func {
                BuiltinFn::Coalesce => {
                    let mut types = arg_types.into_iter();
                    unify_expr_types(args, "coalesce", true, |_| Ok(types.next().flatten()))
                }
                BuiltinFn::Lower | BuiltinFn::Upper | BuiltinFn::Trim => {
                    if let Some(Some(t)) = arg_types.first() {
                        if !is_text(*t) {
                            return Err(Error::TypeMismatch {
                                field: func.name().into(),
                                expected: "string".into(),
                                got: t.name().into(),
                            });
                        }
                        if *t == AttrType::CiString {
                            return Ok(Some(AttrType::CiString));
                        }
                    }
                    Ok(Some(AttrType::String))
                }
                BuiltinFn::StringLength => {
                    if let Some(Some(t)) = arg_types.first()
                        && !is_text(*t)
                    {
                        return Err(Error::TypeMismatch {
                            field: "string_length".into(),
                            expected: "string".into(),
                            got: t.name().into(),
                        });
                    }
                    Ok(Some(AttrType::Integer))
                }
                BuiltinFn::Length => {
                    if let Some(Some(t)) = arg_types.first()
                        && !is_text(*t)
                        && !matches!(t, AttrType::Array { .. })
                    {
                        return Err(Error::TypeMismatch {
                            field: "length".into(),
                            expected: "string or array".into(),
                            got: t.name().into(),
                        });
                    }
                    Ok(Some(AttrType::Integer))
                }
                BuiltinFn::Concat | BuiltinFn::StringJoin => {
                    if arg_types.contains(&Some(AttrType::CiString)) {
                        Ok(Some(AttrType::CiString))
                    } else {
                        Ok(Some(AttrType::String))
                    }
                }
                BuiltinFn::Contains
                | BuiltinFn::StartsWith
                | BuiltinFn::EndsWith
                | BuiltinFn::Like
                | BuiltinFn::ILike => {
                    if let Some(Some(t)) = arg_types.first()
                        && !is_text(*t)
                    {
                        return Err(Error::Invalid(format!(
                            "text filters need a string field, got {t:?}"
                        )));
                    }
                    if let Some(Some(t)) = arg_types.get(1)
                        && !is_text(*t)
                    {
                        return Err(Error::TypeMismatch {
                            field: func.name().into(),
                            expected: "string".into(),
                            got: t.name().into(),
                        });
                    }
                    Ok(Some(AttrType::Boolean))
                }
                BuiltinFn::Now => Ok(Some(AttrType::UTC_DATETIME_USEC)),
                BuiltinFn::Today => Ok(Some(AttrType::Date)),
            }
        }
        Expr::If {
            cond,
            then_expr,
            else_expr,
        } => {
            if let Some(ct) = synth_type(resource, cond)?
                && ct != AttrType::Boolean
            {
                return Err(Error::TypeMismatch {
                    field: "if".into(),
                    expected: "boolean".into(),
                    got: ct.name().into(),
                });
            }
            let tt = synth_type(resource, then_expr)?;
            let et = synth_type(resource, else_expr)?;
            let mut types = [tt, et].into_iter();
            unify_expr_types([then_expr.as_ref(), else_expr.as_ref()], "if", true, |_| {
                Ok(types.next().flatten())
            })
        }
        Expr::Exists { path, predicate } => {
            if path.len() == 1
                && let Some(rel) = resource.relationship(&path[0])
            {
                typecheck_expr((rel.destination)(), predicate, Some(AttrType::Boolean))?;
            }
            Ok(Some(AttrType::Boolean))
        }
        Expr::Plan(node) => match node.as_ref() {
            PlanNode::Client(c) => synth_type(resource, &c.0),
            PlanNode::Projected(p) => synth_type(resource, p.inner()),
            PlanNode::Keyset(k) => synth_type(resource, k.inner()),
            PlanNode::Traversal(t) => {
                if let Some(rel) = resource.relationship(t.relationship()) {
                    typecheck_expr((rel.destination)(), t.filter(), Some(AttrType::Boolean))?;
                    if let Some(join) = t.join_filter()
                        && let Some(through) = rel.through
                    {
                        typecheck_expr(through(), join, Some(AttrType::Boolean))?;
                    }
                }
                Ok(Some(AttrType::Boolean))
            }
        },
    }
}
