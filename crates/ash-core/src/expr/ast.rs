use crate::actor::Actor;
use crate::error::{Error, Result};
use crate::read_plan::ClientExpr;
use crate::resource::{AttrType, DataLayerKind, ResourceDef};
use crate::trusted_nodes::BoundFragment;
use crate::value::Value;

/// One canonical expression AST for filters, calculations, policy `expr` checks,
/// aggregate filters, relationship filters, `base_filter`, atomic updates,
/// validation conditions, and upsert conflict predicates.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Expr {
    /// A literal scalar, array, map, or null value.
    Lit(Value),

    /// Reference to an attribute, calculation, or aggregate.
    /// `path` is empty for local references; non-empty relationship paths
    /// (e.g. `["author", "org"]`) are reserved for PR 1.2.
    Ref(ExprRef),

    /// Template placeholder filled before binding and lowering (`fill_template`).
    Template(Template),

    /// Unary operator (`Not`, `IsNil`, `Neg`).
    Unary { op: UnaryOp, expr: Box<Expr> },

    /// Binary operator (comparison, arithmetic, string concat, `In`, `Has`,
    /// `IsDistinctFrom`, `IsNotDistinctFrom`).
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },

    /// N-ary SQL three-valued conjunction (empty = `true`).
    And(Vec<Expr>),

    /// N-ary SQL three-valued disjunction (empty = `false`).
    Or(Vec<Expr>),

    /// Built-in scalar or predicate function call.
    Call { func: BuiltinFn, args: Vec<Expr> },

    /// Conditional branch: `CASE WHEN cond THEN then_expr ELSE else_expr END`.
    /// Evaluates `then_expr` iff `cond == Value::Bool(true)`, else `else_expr`
    /// (both `false` and `null` take the `else` branch).
    If {
        cond: Box<Expr>,
        then_expr: Box<Expr>,
        else_expr: Box<Expr>,
    },

    /// Explicit type annotation / cast, mirroring `Ash.Query.Function.Type`.
    /// Guides parameter binding and SQL casts for untyped nulls/literals.
    Cast { expr: Box<Expr>, ty: AttrType },

    /// Correlated existence over a relationship path: `exists(path, predicate)`.
    /// Single-hop `path.len() == 1` replaces `Filter::Related`.
    /// Multi-hop paths (`path.len() > 1`) are represented now and lowered in PR 1.2.
    Exists {
        path: Vec<String>,
        predicate: Box<Expr>,
    },

    /// Reference evaluated against an enclosing outer row inside `Exists` or
    /// relationship/aggregate filters, mirroring `Ash.Query.Parent`.
    /// Represented in PR 1.1; lowered in PR 1.2 (`UnsupportedPlanNode` in 1.1).
    Parent(Box<Expr>),

    /// Trusted data-layer SQL fragment. `BoundFragment` has private fields and
    /// can only be constructed from a `const SqlFragment` in trusted Rust code.
    /// Rejected if encountered inside a `ClientExpr`.
    Fragment(Box<BoundFragment>),

    /// Core-internal planner annotations (`Client`, `Traversal`, `Projected`,
    /// `Keyset`). Inner payloads have `pub(crate)` constructors and read-only
    /// getters for backend crates (`ash-sql`, `ash-memory`).
    #[doc(hidden)]
    Plan(Box<PlanNode>),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ExprRef {
    /// Relationship hops (`[]` for local fields). Non-empty paths are lowered in PR 1.2.
    pub path: Vec<String>,
    /// Attribute, calculation, or aggregate name on the target resource.
    pub field: String,
}

impl ExprRef {
    pub fn local(field: impl Into<String>) -> Self {
        Self {
            path: Vec::new(),
            field: field.into(),
        }
    }

    pub fn with_path(
        path: impl IntoIterator<Item = impl Into<String>>,
        field: impl Into<String>,
    ) -> Self {
        Self {
            path: path.into_iter().map(Into::into).collect(),
            field: field.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Template {
    /// `^actor(id)` or `^actor(role)` or nested `^actor(org.id)`.
    Actor(Vec<String>),
    /// `^arg(name)` — action or calculation argument.
    Arg(String),
    /// `^context(key)` or nested `^context(shared.org_id)`.
    Context(Vec<String>),
    /// `^tenant` — current bound tenant.
    Tenant,
    /// `^atomic_ref(field)` — latest planned expression for `field` during atomic updates.
    AtomicRef(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UnaryOp {
    /// SQL 3VL logical negation (`NOT x`).
    Not,
    /// Null test (`x IS NULL`). Always returns `Bool`, never `Null`.
    IsNil,
    /// Arithmetic negation (`-x`).
    Neg,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BinaryOp {
    // Comparisons (SQL 3VL: null operand -> null)
    Eq,
    Ne,
    Lt,
    Lte,
    Gt,
    Gte,
    // Null-safe equality (always returns Bool, never Null)
    IsDistinctFrom,
    IsNotDistinctFrom,
    // Membership / containment
    /// `left IN right` (SQL 3VL with null elements in `right`).
    In,
    /// `left` (array) contains element `right` (Ash's `has/2`).
    Has,
    // Arithmetic (numeric only, null operand -> null)
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    // String concatenation (SQL `||`, null operand -> null; Ash's `<>`)
    Concat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BuiltinFn {
    // Null handling
    Coalesce,
    // String functions
    Lower,
    Upper,
    Trim,
    StringLength,
    Length,
    Concat,
    StringJoin,
    Contains,
    StartsWith,
    EndsWith,
    Like,
    ILike,
    // Date / Time (template-fill anchored)
    Now,
    Today,
}

impl BuiltinFn {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Coalesce => "coalesce",
            Self::Lower => "lower",
            Self::Upper => "upper",
            Self::Trim => "trim",
            Self::StringLength => "string_length",
            Self::Length => "length",
            Self::Concat => "concat",
            Self::StringJoin => "string_join",
            Self::Contains => "contains",
            Self::StartsWith => "starts_with",
            Self::EndsWith => "ends_with",
            Self::Like => "like",
            Self::ILike => "ilike",
            Self::Now => "now",
            Self::Today => "today",
        }
    }
}

/// Provenance of an expression during binding and read planning.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TrustLevel {
    /// Supplied by an external client (GraphQL, RPC, `input::filter_input`,
    /// attribute-named action arguments).
    Client,
    /// Supplied by resource definitions, policies, preparations, aggregates,
    /// `base_filter`, atomic updates, or trusted server Rust code.
    Trusted,
}

/// Core-internal planner annotations. Inner payloads are constructible only inside `ash-core`.
#[doc(hidden)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanNode {
    Client(ClientExpr<Expr>),
    Traversal(Traversal),
    Projected(ProjectedExpr),
    Keyset(KeysetExpr),
}

/// A resolved relationship hop. Its destination and optional join conditions already
/// include read preparations and attribute tenancy. Client hops also carry destination
/// and join row authorization; trusted preparation hops retain their server semantics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Traversal {
    pub(crate) relationship: String,
    pub(crate) filter: Box<Expr>,
    pub(crate) join: Option<Box<Expr>>,
    pub(crate) actor: Option<Actor>,
}

impl Traversal {
    pub(crate) fn new(
        relationship: String,
        filter: Expr,
        join: Option<Expr>,
        actor: Option<Actor>,
    ) -> Self {
        Self {
            relationship,
            filter: Box::new(filter),
            join: join.map(Box::new),
            actor,
        }
    }

    pub fn actor(&self) -> Option<&Actor> {
        self.actor.as_ref()
    }

    pub fn relationship(&self) -> &str {
        &self.relationship
    }

    pub fn filter(&self) -> &Expr {
        &self.filter
    }

    pub fn join_filter(&self) -> Option<&Expr> {
        self.join.as_deref()
    }
}

/// Planned reference to per-reader projected derived values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectedExpr(pub(crate) Expr);

impl ProjectedExpr {
    pub(crate) fn new(expr: Expr) -> Self {
        Self(expr)
    }

    pub fn inner(&self) -> &Expr {
        &self.0
    }
}

/// Authenticated page boundary applied after selecting distinct winners.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeysetExpr(pub(crate) Expr);

impl KeysetExpr {
    pub(crate) fn new(expr: Expr) -> Self {
        Self(expr)
    }

    pub fn inner(&self) -> &Expr {
        &self.0
    }
}

impl Expr {
    /// Whether this expression is known to never evaluate to `Value::Null`.
    pub fn can_return_nil(&self) -> bool {
        match self {
            Self::Lit(v) => v.is_null(),
            Self::Unary {
                op: UnaryOp::IsNil, ..
            } => false,
            Self::Binary {
                op: BinaryOp::IsDistinctFrom | BinaryOp::IsNotDistinctFrom,
                ..
            } => false,
            Self::Exists { .. } => false,
            Self::Unary {
                op: UnaryOp::Not,
                expr,
            } => expr.can_return_nil(),
            Self::And(parts) | Self::Or(parts) => parts.iter().any(Self::can_return_nil),
            Self::Call {
                func: BuiltinFn::Coalesce,
                args,
            } => args.iter().all(Self::can_return_nil),
            Self::If {
                then_expr,
                else_expr,
                ..
            } => then_expr.can_return_nil() || else_expr.can_return_nil(),
            Self::Plan(node) => match node.as_ref() {
                PlanNode::Traversal(_) => false,
                PlanNode::Projected(p) => p.inner().can_return_nil(),
                PlanNode::Keyset(k) => k.inner().can_return_nil(),
                PlanNode::Client(c) => c.0.can_return_nil(),
            },
            _ => true,
        }
    }

    pub fn contains_fragment(&self) -> bool {
        match self {
            Self::Fragment(_) => true,
            Self::Unary { expr, .. } | Self::Cast { expr, .. } | Self::Parent(expr) => {
                expr.contains_fragment()
            }
            Self::Binary { left, right, .. } => {
                left.contains_fragment() || right.contains_fragment()
            }
            Self::And(parts) | Self::Or(parts) | Self::Call { args: parts, .. } => {
                parts.iter().any(Self::contains_fragment)
            }
            Self::If {
                cond,
                then_expr,
                else_expr,
            } => {
                cond.contains_fragment()
                    || then_expr.contains_fragment()
                    || else_expr.contains_fragment()
            }
            Self::Exists { predicate, .. } => predicate.contains_fragment(),
            Self::Plan(node) => match node.as_ref() {
                PlanNode::Client(c) => c.0.contains_fragment(),
                PlanNode::Projected(p) => p.inner().contains_fragment(),
                PlanNode::Keyset(k) => k.inner().contains_fragment(),
                PlanNode::Traversal(t) => {
                    t.filter().contains_fragment()
                        || t.join_filter().is_some_and(Self::contains_fragment)
                }
            },
            Self::Lit(_) | Self::Ref(_) | Self::Template(_) => false,
        }
    }

    pub fn has_templates(&self) -> bool {
        match self {
            Self::Template(_) => true,
            Self::Call {
                func: BuiltinFn::Now | BuiltinFn::Today,
                ..
            } => true,
            Self::Fragment(bf) => bf.has_unbound_parameters(),
            Self::Unary { expr, .. } | Self::Cast { expr, .. } | Self::Parent(expr) => {
                expr.has_templates()
            }
            Self::Binary { left, right, .. } => left.has_templates() || right.has_templates(),
            Self::And(parts) | Self::Or(parts) | Self::Call { args: parts, .. } => {
                parts.iter().any(Self::has_templates)
            }
            Self::If {
                cond,
                then_expr,
                else_expr,
            } => cond.has_templates() || then_expr.has_templates() || else_expr.has_templates(),
            Self::Exists { predicate, .. } => predicate.has_templates(),
            Self::Plan(node) => match node.as_ref() {
                PlanNode::Client(c) => c.0.has_templates(),
                PlanNode::Projected(p) => p.inner().has_templates(),
                PlanNode::Keyset(k) => k.inner().has_templates(),
                PlanNode::Traversal(t) => {
                    t.filter().has_templates() || t.join_filter().is_some_and(Self::has_templates)
                }
            },
            Self::Lit(_) | Self::Ref(_) => false,
        }
    }

    pub fn has_relations(&self) -> bool {
        match self {
            Self::Ref(r) => !r.path.is_empty(),
            Self::Exists { .. } | Self::Parent(_) => true,
            Self::Unary { expr, .. } | Self::Cast { expr, .. } => expr.has_relations(),
            Self::Binary { left, right, .. } => left.has_relations() || right.has_relations(),
            Self::And(parts) | Self::Or(parts) | Self::Call { args: parts, .. } => {
                parts.iter().any(Self::has_relations)
            }
            Self::If {
                cond,
                then_expr,
                else_expr,
            } => cond.has_relations() || then_expr.has_relations() || else_expr.has_relations(),
            Self::Plan(node) => match node.as_ref() {
                PlanNode::Traversal(_) => true,
                PlanNode::Client(c) => c.0.has_relations(),
                PlanNode::Projected(p) => p.inner().has_relations(),
                PlanNode::Keyset(k) => k.inner().has_relations(),
            },
            Self::Lit(_) | Self::Template(_) | Self::Fragment(_) => false,
        }
    }

    /// Collects all local field references across all branches, including
    /// `SqlFragment` field parts.
    pub fn collect_local_fields<'a>(&'a self, out: &mut Vec<&'a str>) {
        match self {
            Self::Ref(r) if r.path.is_empty() => out.push(r.field.as_str()),
            Self::Fragment(bf) => {
                let mut fields = Vec::new();
                bf.fragment().fields(&mut fields);
                out.extend(fields);
            }
            Self::Unary { expr, .. } | Self::Cast { expr, .. } => expr.collect_local_fields(out),
            Self::Binary { left, right, .. } => {
                left.collect_local_fields(out);
                right.collect_local_fields(out);
            }
            Self::And(parts) | Self::Or(parts) | Self::Call { args: parts, .. } => {
                for part in parts {
                    part.collect_local_fields(out);
                }
            }
            Self::If {
                cond,
                then_expr,
                else_expr,
            } => {
                cond.collect_local_fields(out);
                then_expr.collect_local_fields(out);
                else_expr.collect_local_fields(out);
            }
            Self::Plan(node) => match node.as_ref() {
                PlanNode::Client(c) => c.0.collect_local_fields(out),
                PlanNode::Projected(p) => p.inner().collect_local_fields(out),
                PlanNode::Keyset(k) => k.inner().collect_local_fields(out),
                PlanNode::Traversal(_) => {}
            },
            Self::Lit(_)
            | Self::Ref(_)
            | Self::Template(_)
            | Self::Exists { .. }
            | Self::Parent(_) => {}
        }
    }

    /// Collects all field references across the expression tree (including inside `Exists`,
    /// excluding opaque `Traversal` nodes, matching legacy `Filter::collect_fields`).
    pub fn collect_fields<'a>(&'a self, out: &mut Vec<&'a str>) {
        match self {
            Self::Ref(r) => out.push(r.field.as_str()),
            Self::Fragment(bf) => {
                let mut fields = Vec::new();
                bf.fragment().fields(&mut fields);
                out.extend(fields);
            }
            Self::Unary { expr, .. } | Self::Cast { expr, .. } | Self::Parent(expr) => {
                expr.collect_fields(out)
            }
            Self::Binary { left, right, .. } => {
                left.collect_fields(out);
                right.collect_fields(out);
            }
            Self::And(parts) | Self::Or(parts) | Self::Call { args: parts, .. } => {
                for part in parts {
                    part.collect_fields(out);
                }
            }
            Self::If {
                cond,
                then_expr,
                else_expr,
            } => {
                cond.collect_fields(out);
                then_expr.collect_fields(out);
                else_expr.collect_fields(out);
            }
            Self::Exists { predicate, .. } => predicate.collect_fields(out),
            Self::Plan(node) => match node.as_ref() {
                PlanNode::Client(c) => c.0.collect_fields(out),
                PlanNode::Projected(p) => p.inner().collect_fields(out),
                PlanNode::Keyset(k) => k.inner().collect_fields(out),
                PlanNode::Traversal(_) => {}
            },
            Self::Lit(_) | Self::Template(_) => {}
        }
    }

    /// Collects trusted (non-projected, non-client, non-traversal) field references.
    pub(crate) fn collect_trusted_fields<'a>(&'a self, out: &mut Vec<&'a str>) {
        match self {
            Self::Plan(node) => match node.as_ref() {
                PlanNode::Projected(_) | PlanNode::Client(_) | PlanNode::Traversal(_) => {}
                PlanNode::Keyset(k) => k.inner().collect_trusted_fields(out),
            },
            Self::Exists { .. } => {}
            Self::And(parts) | Self::Or(parts) | Self::Call { args: parts, .. } => {
                for part in parts {
                    part.collect_trusted_fields(out);
                }
            }
            Self::Unary { expr, .. } | Self::Cast { expr, .. } | Self::Parent(expr) => {
                expr.collect_trusted_fields(out);
            }
            Self::Binary { left, right, .. } => {
                left.collect_trusted_fields(out);
                right.collect_trusted_fields(out);
            }
            Self::If {
                cond,
                then_expr,
                else_expr,
            } => {
                cond.collect_trusted_fields(out);
                then_expr.collect_trusted_fields(out);
                else_expr.collect_trusted_fields(out);
            }
            Self::Ref(r) if r.path.is_empty() => out.push(r.field.as_str()),
            Self::Fragment(bf) => {
                let mut fields = Vec::new();
                bf.fragment().fields(&mut fields);
                out.extend(fields);
            }
            Self::Lit(_) | Self::Ref(_) | Self::Template(_) => {}
        }
    }

    /// Validates that every node in this expression is supported by `layer` on `resource`.
    pub fn validate_data_layer(&self, resource: &ResourceDef, layer: DataLayerKind) -> Result<()> {
        match self {
            Self::Fragment(bf) => bf.fragment().validate(resource, layer)?,
            Self::Template(_) => {}
            Self::Ref(r) => {
                if !r.path.is_empty() {
                    return Err(Error::UnsupportedPlanNode {
                        node: "relationship_path",
                        data_layer: layer,
                    });
                }
                if let Some(calc) = resource.calculation(&r.field)
                    && let Some(src) = calc.expr_source()
                {
                    src.get().expr.validate_data_layer(resource, layer)?;
                }
            }
            Self::Parent(_) => {
                return Err(Error::UnsupportedPlanNode {
                    node: "parent_expr",
                    data_layer: layer,
                });
            }
            Self::Exists { path, predicate } => {
                if path.is_empty() {
                    return Err(Error::Invalid(
                        "exists requires a non-empty relationship path".into(),
                    ));
                }
                if path.len() > 1 {
                    return Err(Error::UnsupportedPlanNode {
                        node: "relationship_path",
                        data_layer: layer,
                    });
                }
                let rel = resource.relationship(&path[0]).ok_or_else(|| {
                    Error::Invalid(format!(
                        "unknown relationship `{}` on {}",
                        path[0], resource.name
                    ))
                })?;
                predicate.validate_data_layer((rel.destination)(), layer)?;
            }
            Self::Unary { expr, .. } | Self::Cast { expr, .. } => {
                expr.validate_data_layer(resource, layer)?;
            }
            Self::Binary { left, right, .. } => {
                left.validate_data_layer(resource, layer)?;
                right.validate_data_layer(resource, layer)?;
            }
            Self::And(parts) | Self::Or(parts) => {
                for part in parts {
                    part.validate_data_layer(resource, layer)?;
                }
            }
            Self::Call { func, args } => {
                if *func == BuiltinFn::Like && layer == DataLayerKind::Sqlite && args.len() == 2 {
                    let mut pat = &args[1];
                    while let Self::Cast { expr, .. } = pat {
                        pat = expr;
                    }
                    let is_static_or_null = matches!(
                        pat,
                        Self::Lit(Value::String(_) | Value::Null) | Self::Template(_)
                    );
                    if !is_static_or_null {
                        let haystack_ci = super::typecheck::synth_type(resource, &args[0])
                            .ok()
                            .flatten()
                            == Some(AttrType::CiString);
                        if !haystack_ci {
                            return Err(Error::UnsupportedPlanNode {
                                node: "dynamic_like",
                                data_layer: DataLayerKind::Sqlite,
                            });
                        }
                    }
                }
                for part in args {
                    part.validate_data_layer(resource, layer)?;
                }
            }
            Self::If {
                cond,
                then_expr,
                else_expr,
            } => {
                cond.validate_data_layer(resource, layer)?;
                then_expr.validate_data_layer(resource, layer)?;
                else_expr.validate_data_layer(resource, layer)?;
            }
            Self::Plan(node) => match node.as_ref() {
                PlanNode::Client(c) => c.0.validate_data_layer(resource, layer)?,
                PlanNode::Projected(p) => p.inner().validate_data_layer(resource, layer)?,
                PlanNode::Keyset(k) => k.inner().validate_data_layer(resource, layer)?,
                PlanNode::Traversal(t) => {
                    let rel = resource
                        .relationship(t.relationship())
                        .ok_or_else(|| Error::Invalid("unknown traversal".into()))?;
                    t.filter().validate_data_layer((rel.destination)(), layer)?;
                    if let Some(join) = t.join_filter()
                        && let Some(through) = rel.through
                    {
                        join.validate_data_layer(through(), layer)?;
                    }
                }
            },
            Self::Lit(_) => {}
        }
        Ok(())
    }
}
