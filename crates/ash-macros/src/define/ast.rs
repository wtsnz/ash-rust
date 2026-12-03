use quote::format_ident;
use syn::{Expr, Ident, Lit, Type};

pub struct ResourceDefinition {
    pub outer_attrs: Vec<syn::Attribute>,
    pub resource: Ident,
    pub table: Option<String>,
    pub attributes: Vec<AttributeSpec>,
    pub relationships: Vec<RelationshipSpec>,
    pub calculations: Vec<CalculationSpec>,
    pub aggregates: Vec<AggregateSpec>,
    pub actions: Vec<ActionSpec>,
    pub policies: Vec<PolicySpec>,
    pub field_policies: Vec<FieldPolicySpec>,
    pub extensions: Vec<Expr>,
    pub notifiers: Vec<Expr>,
    pub extends: Vec<ExtendSpec>,
    pub identities: Vec<IdentitySpec>,
    pub indexes: Vec<IndexSpec>,
    pub checks: Vec<CheckSpec>,
    pub statements: Vec<StatementSpec>,
    pub embedded: bool,
    pub data_layer: Option<Ident>,
    pub store: Option<Type>,
    pub timestamps: Option<TimestampsSpec>,
    pub multitenancy: Option<MultitenancySpec>,
    pub actor: Option<ActorSpec>,
    pub warnings: Vec<proc_macro2::TokenStream>,
}

impl ResourceDefinition {
    pub fn empty(resource: Ident) -> Self {
        Self {
            outer_attrs: Vec::new(),
            resource,
            table: None,
            attributes: Vec::new(),
            relationships: Vec::new(),
            calculations: Vec::new(),
            aggregates: Vec::new(),
            actions: Vec::new(),
            policies: Vec::new(),
            field_policies: Vec::new(),
            extensions: Vec::new(),
            notifiers: Vec::new(),
            extends: Vec::new(),
            identities: Vec::new(),
            indexes: Vec::new(),
            checks: Vec::new(),
            statements: Vec::new(),
            embedded: false,
            data_layer: None,
            store: None,
            timestamps: None,
            multitenancy: None,
            actor: None,
            warnings: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct MultitenancySpec {
    pub attribute: Option<String>,
    pub strategy: Option<String>,
    pub global: bool,
}

#[derive(Clone, Debug)]
pub struct TimestampsSpec {
    pub created_at: Ident,
    pub updated_at: Ident,
}

pub struct IdentitySpec {
    pub name: Ident,
    pub keys: Vec<Ident>,
    pub message: Option<String>,
    pub predicate: Option<String>,
    pub nils_distinct: bool,
    pub all_tenants: bool,
}

pub struct IndexSpec {
    pub name: Ident,
    pub keys: Vec<Ident>,
    pub predicate: Option<String>,
    pub method: Option<String>,
    pub include: Vec<Ident>,
    pub all_tenants: bool,
}

pub struct CheckSpec {
    pub name: Ident,
    pub expression: String,
}

pub struct StatementSpec {
    pub name: Ident,
    pub dialects: Vec<String>,
    pub up: String,
    pub down: String,
}

pub struct ActorFieldSpec {
    pub name: Ident,
    pub ty: Type,
}

pub struct ActorSpec {
    pub fields: Vec<ActorFieldSpec>,
}

pub struct AttributeSpec {
    pub outer_attrs: Vec<syn::Attribute>,
    pub ident: Ident,
    pub ty: Type,
    pub pk: bool,
    pub generated: bool,
    pub atom: Option<Vec<String>>,
    pub is_enum: bool,
    pub default: Option<syn::Expr>,
    pub default_fn: Option<syn::Path>,
}

impl AttributeSpec {
    /// Persist via `AshType` when `[enum]` is set, or when the field type is not a builtin scalar.
    pub fn uses_ash_type_storage(&self) -> bool {
        if self.is_enum {
            return true;
        }
        if self.pk || self.atom.is_some() {
            return false;
        }
        !crate::ast_helpers::is_builtin_attr_type(&self.ty)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum RelType {
    BelongsTo,
    HasMany,
    HasOne,
    ManyToMany,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OnDeleteSpec {
    #[default]
    Nothing,
    Cascade,
    Nilify,
    Restrict,
}

pub struct RelationshipSpec {
    pub outer_attrs: Vec<syn::Attribute>,
    pub kind: RelType,
    pub ident: Ident,
    pub dest: Ident,
    pub struct_field_ty: Type,
    pub fk: Option<Ident>,
    pub fk_columns: Vec<Ident>,
    pub reference_columns: Vec<Ident>,
    pub through: Option<Ident>,
    pub source_attribute_on_join_resource: Option<String>,
    pub destination_attribute_on_join_resource: Option<String>,
    pub on_delete: OnDeleteSpec,
    pub on_update: OnDeleteSpec,
}

pub struct CalculationSpec {
    pub outer_attrs: Vec<syn::Attribute>,
    pub ident: Ident,
    pub arguments: Vec<ArgumentSpec>,
    pub ty: Type,
    pub expr: CalculationBodySpec,
    pub dependencies: Option<Vec<Ident>>,
    pub declassify: bool,
}

#[derive(Clone, Debug)]
pub enum CalculationBodySpec {
    Expr(ExprSpec),
    Custom(syn::Path),
}

impl CalculationBodySpec {
    pub fn is_custom(&self) -> bool {
        matches!(self, Self::Custom(_))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnaryOpSpec {
    Not,
    IsNil,
    Neg,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinaryOpSpec {
    Eq,
    Ne,
    Lt,
    Lte,
    Gt,
    Gte,
    IsDistinctFrom,
    IsNotDistinctFrom,
    In,
    Has,
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Concat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuiltinFnSpec {
    Coalesce,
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
    Now,
    Today,
}

/// Unified macro-time AST for all DSL expressions (calculations, aggregates,
/// policy `expr(...)`, `prepare filter(...)`, `atomic_update(...)`, and `expr!(...)`).
#[derive(Clone, Debug)]
pub enum ExprSpec {
    LitInt(i64, proc_macro2::Span),
    LitFloat(f64, proc_macro2::Span),
    LitString(String, proc_macro2::Span),
    LitBool(bool, proc_macro2::Span),
    Null(proc_macro2::Span),
    Array(Vec<ExprSpec>, proc_macro2::Span),
    /// Qualified Rust value path such as `ReservationStatus::Active`.
    RustValue(syn::Path),
    /// Local field or dotted relationship path (`status` or `author.org.name`).
    Ref {
        path: Vec<Ident>,
        field: Ident,
    },
    /// `^actor(id)` or `^actor(org.id)`.
    Actor(Vec<Ident>, proc_macro2::Span),
    /// `^arg(name)` or deprecated bare `arg(name)`.
    Arg {
        name: Ident,
    },
    /// `^context(key)` or `^context(a.b)`.
    Context(Vec<Ident>, proc_macro2::Span),
    /// `^tenant`.
    Tenant(proc_macro2::Span),
    /// `^atomic_ref(field)`.
    AtomicRef(Ident, proc_macro2::Span),
    Unary {
        op: UnaryOpSpec,
        expr: Box<ExprSpec>,
        span: proc_macro2::Span,
    },
    Binary {
        op: BinaryOpSpec,
        left: Box<ExprSpec>,
        right: Box<ExprSpec>,
        span: proc_macro2::Span,
    },
    And(Vec<ExprSpec>, proc_macro2::Span),
    Or(Vec<ExprSpec>, proc_macro2::Span),
    Call {
        func: BuiltinFnSpec,
        args: Vec<ExprSpec>,
        span: proc_macro2::Span,
    },
    If {
        cond: Box<ExprSpec>,
        then_expr: Box<ExprSpec>,
        else_expr: Box<ExprSpec>,
        span: proc_macro2::Span,
    },
    Cast {
        expr: Box<ExprSpec>,
        ty: Type,
        span: proc_macro2::Span,
    },
    Exists {
        path: Vec<Ident>,
        predicate: Box<ExprSpec>,
        span: proc_macro2::Span,
    },
    Parent {
        expr: Box<ExprSpec>,
        span: proc_macro2::Span,
    },
    Fragment(syn::Path, proc_macro2::Span),
}

impl ExprSpec {
    pub fn span(&self) -> proc_macro2::Span {
        match self {
            Self::LitInt(_, s)
            | Self::LitFloat(_, s)
            | Self::LitString(_, s)
            | Self::LitBool(_, s)
            | Self::Null(s)
            | Self::Array(_, s)
            | Self::Actor(_, s)
            | Self::Context(_, s)
            | Self::Tenant(s)
            | Self::AtomicRef(_, s)
            | Self::Unary { span: s, .. }
            | Self::Binary { span: s, .. }
            | Self::And(_, s)
            | Self::Or(_, s)
            | Self::Call { span: s, .. }
            | Self::If { span: s, .. }
            | Self::Cast { span: s, .. }
            | Self::Exists { span: s, .. }
            | Self::Parent { span: s, .. }
            | Self::Fragment(_, s) => *s,
            Self::RustValue(p) => syn::spanned::Spanned::span(p),
            Self::Ref { field, .. } => field.span(),
            Self::Arg { name, .. } => name.span(),
        }
    }
}

pub struct AggregateSpec {
    pub outer_attrs: Vec<syn::Attribute>,
    pub ident: Ident,
    pub ty: Type,
    pub relationship: Ident,
    pub kind: AggregateKindSpec,
    pub filter: Option<ExprSpec>,
}

#[derive(Clone, PartialEq, Eq)]
pub enum AggregateKindSpec {
    Count,
    Exists,
    First { field: Ident },
    Sum { field: Ident },
}

#[derive(Clone)]
pub enum PreparationSpec {
    TrustedFilter(syn::Path),
    Filter {
        expr: ExprSpec,
    },
    Sort {
        field: Ident,
        descending: bool,
    },
    Limit(usize),
    Offset(usize),
    /// `prepare after_action(f);`: `f` runs on the records the read found.
    AfterAction(Expr),
}

pub struct ActionSpec {
    pub outer_attrs: Vec<syn::Attribute>,
    pub kind: ActionKind,
    pub name: Ident,
    pub primary: bool,
    pub accept: Vec<FieldAccept>,
    pub arguments: Vec<ArgumentSpec>,
    pub changes: Vec<ChangeSpec>,
    pub validations: Vec<ValidationSpec>,
    pub preparations: Vec<PreparationSpec>,
    pub persist_manual: bool,
    pub returns: Option<Type>,
    pub run_expr: Option<Expr>,
    pub accept_kw: Option<Ident>,
    pub change_kw: Option<Ident>,
    pub validate_kw: Option<Ident>,
    pub prepare_kw: Option<Ident>,
    pub persist_kw: Option<Ident>,
    pub returns_kw: Option<Ident>,
    pub run_kw: Option<Ident>,
    pub accept_span: Option<proc_macro2::Span>,
    pub soft: bool,
    /// `require_atomic false;`: an update or soft destroy that reads its record first.
    pub require_atomic: bool,
    /// `atomic_upgrade_with <read>;`: the read an atomic update reaches records through.
    pub atomic_upgrade_with: Option<Ident>,
    pub cascade_destroy: Vec<Ident>,
    /// `pagination keyset: true, countable: true, required: false;`: how a read pages.
    pub pagination: Option<PaginationSpec>,
    /// `transaction;`: a generic action that runs in a transaction.
    pub transaction: bool,
    /// `metadata name: Type;`: what the action notes on the records it answers.
    pub metadata: Vec<(Ident, Type)>,
}

/// A read's `pagination` options, as Ash names them.
#[derive(Default)]
pub struct PaginationSpec {
    pub keyset: bool,
    pub offset: bool,
    /// `true`, `false` or `by_default`.
    pub countable: Option<Ident>,
    pub default_limit: Option<syn::LitInt>,
    /// A number, or `nil` for no maximum.
    pub max_page_size: Option<Option<syn::LitInt>>,
    pub required: Option<bool>,
}

pub struct ArgumentSpec {
    pub outer_attrs: Vec<syn::Attribute>,
    pub name: Ident,
    pub ty: Type,
    pub allow_nil: bool,
    /// `[default: expr]`: its value when input doesn't give it.
    pub default: Option<syn::Expr>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ActionKind {
    Create,
    Read,
    Update,
    Destroy,
    Generic,
}

impl ActionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Read => "read",
            Self::Update => "update",
            Self::Destroy => "destroy",
            Self::Generic => "generic",
        }
    }

    pub fn method_ident(self) -> Ident {
        format_ident!("{}", self.as_str())
    }

    pub fn kind_variant(self) -> Ident {
        match self {
            Self::Create => format_ident!("Create"),
            Self::Read => format_ident!("Read"),
            Self::Update => format_ident!("Update"),
            Self::Destroy => format_ident!("Destroy"),
            Self::Generic => format_ident!("Generic"),
        }
    }
}

pub struct FieldAccept {
    pub name: Ident,
    pub ty: Type,
    pub inferred: bool,
}

pub enum ChangeSpec {
    Set {
        field: Ident,
        value: Expr,
    },
    SetNew {
        field: Ident,
        value: Expr,
    },
    RelateActor {
        field: Ident,
    },
    SetFromArg {
        field: Ident,
        argument: Ident,
    },
    ManageRelationship {
        relationship: Ident,
        rel_type: Ident,
    },
    /// `atomic_update(field, expr)`: the field set to an expression over the record.
    AtomicUpdate {
        field: Ident,
        expr: ExprSpec,
    },
    /// `optimistic_lock(field)`: the action writes only at the version it read.
    OptimisticLock {
        field: Ident,
    },
    BeforeAction(Expr),
    AfterAction(Expr),
    AfterTransaction(Expr),
    Custom(Expr),
    Func(Expr),
}

pub enum ValidationSpec {
    Present {
        field: Ident,
    },
    StringLength {
        field: Ident,
        min: Option<usize>,
        max: Option<usize>,
    },
    OneOf {
        field: Ident,
        allowed: Vec<String>,
    },
    Numericality {
        field: Ident,
        min: Option<i64>,
        max: Option<i64>,
    },
    Custom(Expr),
    Func(Expr),
}

pub struct PolicySpec {
    pub bypass: bool,
    pub whens: Vec<PolicyWhenSpec>,
    pub checks: Vec<PolicyEffectSpec>,
}

pub enum PolicyWhenSpec {
    Always,
    ActionName(Ident),
    ActionKind(ActionKind),
}

pub enum PolicyEffectSpec {
    AuthorizeIf(PolicyCheckExpr),
    AuthorizeUnless(PolicyCheckExpr),
    ForbidIf(PolicyCheckExpr),
    ForbidUnless(PolicyCheckExpr),
}

pub enum PolicyCheckExpr {
    Always,
    ActorPresent,
    RelatesToActor(Ident),
    ActorAttributeEquals { attr: Ident, value: Lit },
    Expr(ExprSpec),
    And(Vec<PolicyCheckExpr>),
    Or(Vec<PolicyCheckExpr>),
}

pub struct FieldPolicySpec {
    pub field: Ident,
    pub checks: Vec<PolicyEffectSpec>,
}

pub struct ExtendSpec {
    pub macro_path: syn::Path,
    pub tokens: proc_macro2::TokenStream,
}
