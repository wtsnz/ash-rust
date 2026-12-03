use crate::resource::AttrType;
use crate::trusted_nodes::{BoundFragment, SqlFragment};
use crate::value::Value;

use super::ast::{BinaryOp, BuiltinFn, Expr, ExprRef, Template, UnaryOp};

impl Expr {
    pub fn lit(value: impl Into<Value>) -> Self {
        Self::Lit(value.into())
    }

    pub fn null() -> Self {
        Self::Lit(Value::Null)
    }

    pub fn true_() -> Self {
        Self::Lit(Value::Bool(true))
    }

    pub fn false_() -> Self {
        Self::Lit(Value::Bool(false))
    }

    pub fn is_true(&self) -> bool {
        matches!(self, Self::Lit(Value::Bool(true)))
    }

    pub fn is_false(&self) -> bool {
        matches!(self, Self::Lit(Value::Bool(false)))
    }

    /// The literal value if this expression is a constant `Expr::Lit`, including
    /// a `Cast` wrapper around a literal that already carries that type (such as a
    /// filled typed `^arg(...)` template) or `Value::Null`.
    pub fn known(&self) -> Option<&Value> {
        match self {
            Self::Lit(value) => Some(value),
            Self::Cast { expr, ty } => {
                let value = expr.known()?;
                if value_matches_attr_type(value, *ty) {
                    Some(value)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    pub fn field(name: impl Into<String>) -> Self {
        Self::Ref(ExprRef::local(name))
    }

    pub fn ref_path(
        path: impl IntoIterator<Item = impl Into<String>>,
        field: impl Into<String>,
    ) -> Self {
        Self::Ref(ExprRef::with_path(path, field))
    }

    pub fn actor(attr: impl Into<String>) -> Self {
        Self::Template(Template::Actor(vec![attr.into()]))
    }

    pub fn actor_path(path: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self::Template(Template::Actor(path.into_iter().map(Into::into).collect()))
    }

    pub fn arg(name: impl Into<String>) -> Self {
        Self::Template(Template::Arg(name.into()))
    }

    pub fn context(key: impl Into<String>) -> Self {
        Self::Template(Template::Context(vec![key.into()]))
    }

    pub fn context_path(path: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self::Template(Template::Context(
            path.into_iter().map(Into::into).collect(),
        ))
    }

    pub fn tenant() -> Self {
        Self::Template(Template::Tenant)
    }

    pub fn atomic_ref(field: impl Into<String>) -> Self {
        Self::Template(Template::AtomicRef(field.into()))
    }

    pub fn exists(
        path: impl IntoIterator<Item = impl Into<String>>,
        predicate: impl Into<Expr>,
    ) -> Self {
        Self::Exists {
            path: path.into_iter().map(Into::into).collect(),
            predicate: Box::new(predicate.into()),
        }
    }

    pub fn parent(inner: impl Into<Expr>) -> Self {
        Self::Parent(Box::new(inner.into()))
    }

    pub fn fragment(bf: BoundFragment) -> Self {
        Self::Fragment(Box::new(bf))
    }

    pub fn sql_fragment(fragment: SqlFragment) -> Self {
        Self::Fragment(Box::new(BoundFragment::unbound(fragment)))
    }

    pub fn unary(op: UnaryOp, expr: impl Into<Expr>) -> Self {
        Self::Unary {
            op,
            expr: Box::new(expr.into()),
        }
    }

    pub fn binary(op: BinaryOp, left: impl Into<Expr>, right: impl Into<Expr>) -> Self {
        Self::Binary {
            op,
            left: Box::new(left.into()),
            right: Box::new(right.into()),
        }
    }

    pub fn call(func: BuiltinFn, args: impl IntoIterator<Item = Expr>) -> Self {
        Self::Call {
            func,
            args: args.into_iter().collect(),
        }
    }

    pub fn and(parts: impl IntoIterator<Item = Expr>) -> Self {
        let mut out = Vec::new();
        for part in parts {
            match part {
                Self::Lit(Value::Bool(true)) => {}
                Self::Lit(Value::Bool(false)) => return Self::false_(),
                Self::And(mut nested) => out.append(&mut nested),
                other => out.push(other),
            }
        }
        match out.len() {
            0 => Self::true_(),
            1 => out.remove(0),
            _ => Self::And(out),
        }
    }

    pub fn or(parts: impl IntoIterator<Item = Expr>) -> Self {
        let mut out = Vec::new();
        for part in parts {
            match part {
                Self::Lit(Value::Bool(false)) => {}
                Self::Lit(Value::Bool(true)) => return Self::true_(),
                Self::Or(mut nested) => out.append(&mut nested),
                other => out.push(other),
            }
        }
        match out.len() {
            0 => Self::false_(),
            1 => out.remove(0),
            _ => Self::Or(out),
        }
    }

    pub fn not_expr(expr: impl Into<Expr>) -> Self {
        let expr = expr.into();
        match expr {
            Self::Lit(Value::Bool(b)) => Self::Lit(Value::Bool(!b)),
            other => Self::Unary {
                op: UnaryOp::Not,
                expr: Box::new(other),
            },
        }
    }

    /// Holds unless `allowed` is true: false and nil both fail it, as a policy that isn't
    /// met forbids, whether its check is false or can't be decided.
    pub fn not_true(allowed: impl Into<Expr>) -> Self {
        Self::not_expr(Self::coalesce([allowed.into(), Self::false_()]))
    }

    pub fn coalesce(args: impl IntoIterator<Item = Expr>) -> Self {
        Self::call(BuiltinFn::Coalesce, args)
    }

    pub fn if_else(
        cond: impl Into<Expr>,
        then_expr: impl Into<Expr>,
        else_expr: impl Into<Expr>,
    ) -> Self {
        Self::If {
            cond: Box::new(cond.into()),
            then_expr: Box::new(then_expr.into()),
            else_expr: Box::new(else_expr.into()),
        }
    }

    pub fn cast(expr: impl Into<Expr>, ty: AttrType) -> Self {
        Self::Cast {
            expr: Box::new(expr.into()),
            ty,
        }
    }

    pub fn now() -> Self {
        Self::Call {
            func: BuiltinFn::Now,
            args: Vec::new(),
        }
    }

    pub fn today() -> Self {
        Self::Call {
            func: BuiltinFn::Today,
            args: Vec::new(),
        }
    }

    pub fn concat_all(parts: impl IntoIterator<Item = Expr>) -> Self {
        Self::call(BuiltinFn::Concat, parts)
    }

    /// Joins `parts` with `separator`, skipping `null` items (`args[0]` is the separator,
    /// `args[1..]` are the items, matching SQL `concat_ws(sep, p0, p1, ...)`).
    pub fn string_join(parts: impl IntoIterator<Item = Expr>, separator: impl Into<Expr>) -> Self {
        let mut args = vec![separator.into()];
        args.extend(parts);
        Self::Call {
            func: BuiltinFn::StringJoin,
            args,
        }
    }

    // --- Fluent combinators ---

    pub fn eq(self, rhs: impl Into<Expr>) -> Self {
        Self::binary(BinaryOp::Eq, self, rhs)
    }

    pub fn ne(self, rhs: impl Into<Expr>) -> Self {
        Self::binary(BinaryOp::Ne, self, rhs)
    }

    pub fn lt(self, rhs: impl Into<Expr>) -> Self {
        Self::binary(BinaryOp::Lt, self, rhs)
    }

    pub fn lte(self, rhs: impl Into<Expr>) -> Self {
        Self::binary(BinaryOp::Lte, self, rhs)
    }

    pub fn gt(self, rhs: impl Into<Expr>) -> Self {
        Self::binary(BinaryOp::Gt, self, rhs)
    }

    pub fn gte(self, rhs: impl Into<Expr>) -> Self {
        Self::binary(BinaryOp::Gte, self, rhs)
    }

    pub fn is_distinct_from(self, rhs: impl Into<Expr>) -> Self {
        Self::binary(BinaryOp::IsDistinctFrom, self, rhs)
    }

    pub fn is_not_distinct_from(self, rhs: impl Into<Expr>) -> Self {
        Self::binary(BinaryOp::IsNotDistinctFrom, self, rhs)
    }

    pub fn is_nil(self) -> Self {
        Self::unary(UnaryOp::IsNil, self)
    }

    pub fn in_list(self, values: impl IntoIterator<Item = impl Into<Value>>) -> Self {
        let list: Vec<Value> = values.into_iter().map(Into::into).collect();
        Self::binary(BinaryOp::In, self, Self::Lit(Value::Array(list)))
    }

    pub fn in_expr(self, rhs: impl Into<Expr>) -> Self {
        Self::binary(BinaryOp::In, self, rhs)
    }

    pub fn has(self, element: impl Into<Expr>) -> Self {
        Self::binary(BinaryOp::Has, self, element)
    }

    #[allow(clippy::should_implement_trait)]
    pub fn add(self, rhs: impl Into<Expr>) -> Self {
        Self::binary(BinaryOp::Add, self, rhs)
    }

    #[allow(clippy::should_implement_trait)]
    pub fn sub(self, rhs: impl Into<Expr>) -> Self {
        Self::binary(BinaryOp::Sub, self, rhs)
    }

    #[allow(clippy::should_implement_trait)]
    pub fn mul(self, rhs: impl Into<Expr>) -> Self {
        Self::binary(BinaryOp::Mul, self, rhs)
    }

    #[allow(clippy::should_implement_trait)]
    pub fn div(self, rhs: impl Into<Expr>) -> Self {
        Self::binary(BinaryOp::Div, self, rhs)
    }

    #[allow(clippy::should_implement_trait)]
    pub fn rem(self, rhs: impl Into<Expr>) -> Self {
        Self::binary(BinaryOp::Rem, self, rhs)
    }

    #[allow(clippy::should_implement_trait)]
    pub fn neg(self) -> Self {
        Self::unary(UnaryOp::Neg, self)
    }

    pub fn lower(self) -> Self {
        Self::call(BuiltinFn::Lower, [self])
    }

    pub fn upper(self) -> Self {
        Self::call(BuiltinFn::Upper, [self])
    }

    pub fn trim(self) -> Self {
        Self::call(BuiltinFn::Trim, [self])
    }

    pub fn string_length(self) -> Self {
        Self::call(BuiltinFn::StringLength, [self])
    }

    pub fn length(self) -> Self {
        Self::call(BuiltinFn::Length, [self])
    }

    pub fn concat(self, rhs: impl Into<Expr>) -> Self {
        Self::binary(BinaryOp::Concat, self, rhs)
    }

    pub fn contains(self, needle: impl Into<Expr>) -> Self {
        Self::call(BuiltinFn::Contains, [self, needle.into()])
    }

    pub fn starts_with(self, prefix: impl Into<Expr>) -> Self {
        Self::call(BuiltinFn::StartsWith, [self, prefix.into()])
    }

    pub fn ends_with(self, suffix: impl Into<Expr>) -> Self {
        Self::call(BuiltinFn::EndsWith, [self, suffix.into()])
    }

    pub fn like(self, pattern: impl Into<Expr>) -> Self {
        Self::call(BuiltinFn::Like, [self, pattern.into()])
    }

    pub fn ilike(self, pattern: impl Into<Expr>) -> Self {
        Self::call(BuiltinFn::ILike, [self, pattern.into()])
    }
}

fn value_matches_attr_type(value: &Value, ty: AttrType) -> bool {
    matches!(
        (value, ty),
        (Value::Null, _)
            | (Value::Bool(_), AttrType::Boolean)
            | (Value::Int(_), AttrType::Integer)
            | (Value::Float(_), AttrType::Float)
            | (Value::Uuid(_), AttrType::Uuid)
            | (
                Value::String(_),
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
                    | AttrType::Vector { .. },
            )
            | (Value::Array(_), AttrType::Array { .. })
            | (
                Value::Map(_),
                AttrType::Map
                    | AttrType::Embedded(_)
                    | AttrType::TypedMap { .. }
                    | AttrType::Union { .. },
            )
    )
}

impl From<Value> for Expr {
    fn from(value: Value) -> Self {
        Self::Lit(value)
    }
}

impl std::ops::Not for Expr {
    type Output = Self;

    fn not(self) -> Self {
        Self::not_expr(self)
    }
}

impl std::ops::BitAnd for Expr {
    type Output = Self;

    fn bitand(self, rhs: Self) -> Self {
        Self::and([self, rhs])
    }
}

impl std::ops::BitOr for Expr {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self::or([self, rhs])
    }
}

impl std::ops::Add for Expr {
    type Output = Self;

    fn add(self, rhs: Self) -> Self {
        Self::binary(BinaryOp::Add, self, rhs)
    }
}

impl std::ops::Sub for Expr {
    type Output = Self;

    fn sub(self, rhs: Self) -> Self {
        Self::binary(BinaryOp::Sub, self, rhs)
    }
}

impl std::ops::Mul for Expr {
    type Output = Self;

    fn mul(self, rhs: Self) -> Self {
        Self::binary(BinaryOp::Mul, self, rhs)
    }
}

impl std::ops::Div for Expr {
    type Output = Self;

    fn div(self, rhs: Self) -> Self {
        Self::binary(BinaryOp::Div, self, rhs)
    }
}

impl std::ops::Rem for Expr {
    type Output = Self;

    fn rem(self, rhs: Self) -> Self {
        Self::binary(BinaryOp::Rem, self, rhs)
    }
}

impl std::ops::Neg for Expr {
    type Output = Self;

    fn neg(self) -> Self {
        Self::unary(UnaryOp::Neg, self)
    }
}
