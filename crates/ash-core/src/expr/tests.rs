use std::borrow::Cow;
use std::sync::OnceLock;

use uuid::Uuid;

use crate::action::ArgumentDef;
use crate::actor::Actor;
use crate::error::Error;
use crate::fields;
use crate::resource::{AttrType, AttributeDef, DataLayerKind, ResourceDef};
use crate::types::UtcDateTimeUsec;
use crate::value::Value;

use super::ast::{BinaryOp, BuiltinFn, Expr, TrustLevel};
use super::bind::{bind_and_type, bind_expr, bind_filled_and_type, check_literal_null_eq};
use super::eval::{EvalContext, eval_expr};
use super::source::{ExprSource, StaticExpr};
use super::template::{TemplateEnv, fill_template};

static SAMPLE_ATTRS: &[AttributeDef] = &[
    AttributeDef::uuid_pk("id"),
    AttributeDef::required("title", AttrType::String),
    AttributeDef::optional("email", AttrType::CiString),
    AttributeDef::optional("count", AttrType::Integer),
    AttributeDef::optional("score", AttrType::Float),
    AttributeDef::optional("amount", AttrType::Decimal),
    AttributeDef::optional("active", AttrType::Boolean),
    AttributeDef::optional(
        "tags",
        AttrType::Array {
            of: &AttrType::String,
        },
    ),
    AttributeDef::optional("created_at", AttrType::UTC_DATETIME_USEC),
    AttributeDef::optional("due_date", AttrType::Date),
];

static SAMPLE_RES: ResourceDef = ResourceDef {
    name: "Sample",
    table: "samples",
    attributes: SAMPLE_ATTRS,
    relationships: &[],
    actions: &[],
    policies: &[],
    field_policies: &[],
    calculations: &[],
    aggregates: &[],
    extensions: &[],
    notifiers: &[],
    identities: &[],
    indexes: &[],
    checks: &[],
    statements: &[],
    embedded: false,
    data_layer: DataLayerKind::Memory,
    timestamps: None,
    store_type_id: crate::default_store_type_id,
    store_name: "default",
    multitenancy: None,
};

fn eval(expr: &Expr, row: &crate::FieldMap) -> Value {
    expr.eval_local(&SAMPLE_RES, row).unwrap()
}

#[test]
fn three_valued_logic_truth_table() {
    let row = fields! { "a" => true, "b" => false, "n" => Value::Null };

    // Kleene AND
    assert_eq!(eval(&Expr::And(vec![]), &row), Value::Bool(true));
    assert_eq!(
        eval(&Expr::And(vec![Expr::field("a"), Expr::field("a")]), &row),
        Value::Bool(true)
    );
    assert_eq!(
        eval(&Expr::And(vec![Expr::field("a"), Expr::field("b")]), &row),
        Value::Bool(false)
    );
    assert_eq!(
        eval(&Expr::And(vec![Expr::field("a"), Expr::field("n")]), &row),
        Value::Null
    );
    assert_eq!(
        eval(&Expr::And(vec![Expr::field("b"), Expr::field("n")]), &row),
        Value::Bool(false)
    );
    assert_eq!(
        eval(&Expr::And(vec![Expr::field("n"), Expr::field("b")]), &row),
        Value::Bool(false)
    );
    assert_eq!(
        eval(&Expr::And(vec![Expr::field("n"), Expr::field("n")]), &row),
        Value::Null
    );

    // Kleene OR (explicit departure from Ash docs: true OR null = true)
    assert_eq!(eval(&Expr::Or(vec![]), &row), Value::Bool(false));
    assert_eq!(
        eval(&Expr::Or(vec![Expr::field("a"), Expr::field("n")]), &row),
        Value::Bool(true)
    );
    assert_eq!(
        eval(&Expr::Or(vec![Expr::field("n"), Expr::field("a")]), &row),
        Value::Bool(true)
    );
    assert_eq!(
        eval(&Expr::Or(vec![Expr::field("b"), Expr::field("n")]), &row),
        Value::Null
    );
    assert_eq!(
        eval(&Expr::Or(vec![Expr::field("n"), Expr::field("n")]), &row),
        Value::Null
    );

    // NOT
    assert_eq!(eval(&!Expr::field("a"), &row), Value::Bool(false));
    assert_eq!(eval(&!Expr::field("b"), &row), Value::Bool(true));
    assert_eq!(eval(&!Expr::field("n"), &row), Value::Null);

    // IS NIL
    assert_eq!(eval(&Expr::field("a").is_nil(), &row), Value::Bool(false));
    assert_eq!(eval(&Expr::field("n").is_nil(), &row), Value::Bool(true));
}

#[test]
fn strict_comparisons_and_distinct_from() {
    let row =
        fields! { "count" => 5_i64, "other" => Value::Null, "score" => "5.0", "amount" => "5.00" };

    // Strict 3VL for ==, !=, <, <=, >, >=
    assert_eq!(
        eval(&Expr::field("count").eq(Expr::field("other")), &row),
        Value::Null
    );
    assert_eq!(
        eval(&Expr::field("other").eq(Expr::field("other")), &row),
        Value::Null
    );
    assert_eq!(
        eval(&Expr::field("count").ne(Expr::field("other")), &row),
        Value::Null
    );
    assert_eq!(
        eval(&Expr::field("count").lt(Expr::field("other")), &row),
        Value::Null
    );
    assert_eq!(
        eval(&Expr::field("count").gt(Expr::field("other")), &row),
        Value::Null
    );

    // Numeric cross-type equality (§4.4)
    assert_eq!(
        eval(&Expr::lit(1_i64).eq(Expr::lit(Value::Float(1.0))), &row),
        Value::Bool(true)
    );
    assert_eq!(
        eval(&Expr::field("score").eq(Expr::lit(5_i64)), &row),
        Value::Bool(true)
    );
    assert_eq!(
        eval(&Expr::field("amount").eq(Expr::lit(5_i64)), &row),
        Value::Bool(true)
    );

    // IS DISTINCT FROM / IS NOT DISTINCT FROM never return null
    assert_eq!(
        eval(&Expr::field("other").is_distinct_from(Expr::null()), &row),
        Value::Bool(false)
    );
    assert_eq!(
        eval(&Expr::field("count").is_distinct_from(Expr::null()), &row),
        Value::Bool(true)
    );
    assert_eq!(
        eval(
            &Expr::field("other").is_not_distinct_from(Expr::null()),
            &row
        ),
        Value::Bool(true)
    );
    assert_eq!(
        eval(
            &Expr::field("count").is_not_distinct_from(Expr::lit(5_i64)),
            &row
        ),
        Value::Bool(true)
    );
}

#[test]
fn literal_null_eq_ne_rejected_at_bind_time() {
    for expr in [
        Expr::field("title").eq(Expr::null()),
        Expr::null().eq(Expr::field("title")),
        Expr::field("title").ne(Expr::null()),
    ] {
        let err = bind_expr(&expr, &SAMPLE_RES, TrustLevel::Trusted).unwrap_err();
        assert!(err.to_string().contains("is_nil"), "unexpected err: {err}");
    }

    // Template-filled null is allowed because pre-fill check passed before substitution
    let templated = Expr::field("title").eq(Expr::actor("missing_key"));
    check_literal_null_eq(&templated).unwrap();
    let actor = Actor::new(Uuid::nil());
    let env = TemplateEnv::empty().with_actor(Some(&actor));
    let (filled, report) = fill_template(&templated, &env).unwrap();
    assert!(report.referenced_actor && !report.missing_actor && report.missing_actor_attr);
    bind_filled_and_type(
        &filled,
        &SAMPLE_RES,
        TrustLevel::Trusted,
        Some(AttrType::Boolean),
    )
    .unwrap();
    let row = fields! { "title" => "hello" };
    assert_eq!(eval(&filled, &row), Value::Null);
}

#[test]
fn arithmetic_division_by_zero_and_numeric_only() {
    let row = fields! { "count" => 7_i64, "title" => "abc" };

    assert_eq!(
        eval(&(Expr::field("count") + Expr::lit(3_i64)), &row),
        Value::Int(10)
    );
    assert_eq!(
        eval(&(Expr::field("count") - Expr::lit(2_i64)), &row),
        Value::Int(5)
    );
    assert_eq!(
        eval(&(Expr::field("count") * Expr::lit(3_i64)), &row),
        Value::Int(21)
    );
    assert_eq!(
        eval(&(Expr::field("count") / Expr::lit(2_i64)), &row),
        Value::Int(3)
    );
    assert_eq!(
        eval(&(Expr::field("count") / Expr::lit(0_i64)), &row),
        Value::Null
    );
    assert_eq!(
        eval(&(Expr::field("count") % Expr::lit(4_i64)), &row),
        Value::Int(3)
    );
    assert_eq!(
        eval(&(Expr::field("count") % Expr::lit(0_i64)), &row),
        Value::Null
    );
    assert_eq!(eval(&(-Expr::field("count")), &row), Value::Int(-7));

    // String + String is a type error (fixes legacy expr.rs:318)
    let bad = Expr::field("title") + Expr::lit("def");
    assert!(matches!(
        bind_and_type(&bad, &SAMPLE_RES, TrustLevel::Trusted, None),
        Err(Error::TypeMismatch { .. })
    ));
    assert!(matches!(
        bad.eval_local(&SAMPLE_RES, &row),
        Err(Error::TypeMismatch { .. })
    ));
}

#[test]
fn string_functions_concat_vs_join_trim_length_and_text_match() {
    let row = fields! {
        "title" => "  \t\ncafé\r\n ",
        "email" => "Ada@Example.COM",
        "empty" => Value::Null,
        "tags" => vec!["rust".to_string(), "ash".to_string()],
    };

    // Concat propagates null
    assert_eq!(
        eval(&Expr::field("title").concat(Expr::field("empty")), &row),
        Value::Null
    );
    assert_eq!(
        eval(
            &Expr::concat_all([Expr::lit("a"), Expr::null(), Expr::lit("b")]),
            &row
        ),
        Value::Null
    );

    // StringJoin skips null items, null sep -> null
    assert_eq!(
        eval(
            &Expr::string_join(
                [Expr::lit("a"), Expr::field("empty"), Expr::lit("b")],
                Expr::lit("-")
            ),
            &row
        ),
        Value::String("a-b".into())
    );
    assert_eq!(
        eval(&Expr::string_join([Expr::lit("a")], Expr::null()), &row),
        Value::Null
    );

    // Trim strips tabs/newlines/spaces; StringLength counts Unicode scalars
    assert_eq!(
        eval(&Expr::field("title").trim(), &row),
        Value::String("café".into())
    );
    assert_eq!(
        eval(&Expr::field("title").trim().string_length(), &row),
        Value::Int(4)
    );
    assert_eq!(eval(&Expr::field("tags").length(), &row), Value::Int(2));
    assert_eq!(
        eval(&Expr::field("email").lower(), &row),
        Value::String("ada@example.com".into())
    );
    assert_eq!(
        eval(&Expr::field("email").upper(), &row),
        Value::String("ADA@EXAMPLE.COM".into())
    );

    // Contains / StartsWith / EndsWith / Like / ILike: CiString-aware & null-propagating
    assert_eq!(
        eval(&Expr::field("email").contains(Expr::lit("example")), &row),
        Value::Bool(true)
    );
    assert_eq!(
        eval(&Expr::field("empty").contains(Expr::lit("a")), &row),
        Value::Null
    );
    assert_eq!(
        eval(&!Expr::field("empty").contains(Expr::lit("a")), &row),
        Value::Null
    );
    assert_eq!(
        eval(&Expr::field("email").starts_with(Expr::lit("ada")), &row),
        Value::Bool(true)
    );
    assert_eq!(
        eval(&Expr::field("email").ends_with(Expr::lit(".com")), &row),
        Value::Bool(true)
    );
    assert_eq!(
        eval(&Expr::lit("Hello").ilike(Expr::lit("hel%")), &row),
        Value::Bool(true)
    );
}

#[test]
fn in_list_and_has_and_if_coalesce() {
    let row = fields! {
        "count" => 2_i64,
        "empty" => Value::Null,
        "tags" => vec!["rust".to_string(), "ash".to_string()],
    };

    // Empty IN list is false even when LHS is null
    assert_eq!(
        eval(&Expr::field("empty").in_list(Vec::<Value>::new()), &row),
        Value::Bool(false)
    );
    // Match in list with null -> true
    assert_eq!(
        eval(
            &Expr::field("count").in_list([Value::Int(2), Value::Null]),
            &row
        ),
        Value::Bool(true)
    );
    // Miss in list with null -> null (3VL)
    assert_eq!(
        eval(
            &Expr::field("count").in_list([Value::Int(1), Value::Null]),
            &row
        ),
        Value::Null
    );
    // Miss in list without null -> false
    assert_eq!(
        eval(
            &Expr::field("count").in_list([Value::Int(1), Value::Int(3)]),
            &row
        ),
        Value::Bool(false)
    );

    // Has
    assert_eq!(
        eval(&Expr::field("tags").has(Expr::lit("rust")), &row),
        Value::Bool(true)
    );
    assert_eq!(
        eval(&Expr::field("tags").has(Expr::lit("elixir")), &row),
        Value::Bool(false)
    );
    assert_eq!(
        eval(&Expr::field("tags").has(Expr::null()), &row),
        Value::Null
    );
    assert_eq!(
        eval(&Expr::field("empty").has(Expr::lit("rust")), &row),
        Value::Null
    );

    // If (false and null both take else branch)
    assert_eq!(
        eval(
            &Expr::if_else(Expr::true_(), Expr::lit(1_i64), Expr::lit(2_i64)),
            &row
        ),
        Value::Int(1)
    );
    assert_eq!(
        eval(
            &Expr::if_else(Expr::false_(), Expr::lit(1_i64), Expr::lit(2_i64)),
            &row
        ),
        Value::Int(2)
    );
    assert_eq!(
        eval(
            &Expr::if_else(Expr::null(), Expr::lit(1_i64), Expr::lit(2_i64)),
            &row
        ),
        Value::Int(2)
    );

    // Coalesce
    assert_eq!(
        eval(
            &Expr::coalesce([
                Expr::field("empty"),
                Expr::field("count"),
                Expr::lit(99_i64)
            ]),
            &row
        ),
        Value::Int(2)
    );
}

#[test]
fn templates_and_static_expr_source_caching() {
    let nested = fields! { "org_id" => 42_i64 };
    let actor = Actor::new(7_i64)
        .with_attr("role", "admin")
        .with_attr("org", Value::Map(nested));
    let args = fields! { "delta" => 5_i64 };
    static ARG_DEFS: &[ArgumentDef] = &[
        ArgumentDef::optional("delta", AttrType::Integer),
        ArgumentDef::optional("missing", AttrType::Integer),
    ];
    let context = fields! { "req" => Value::Map(fields! { "id" => "r1" }) };
    let fixed_now = UtcDateTimeUsec::parse("2026-12-02T15:30:00.123456Z").unwrap();
    let mut atomic_update = crate::atomic::AtomicUpdate::default();
    atomic_update.set("count", Expr::field("count") + Expr::lit(1_i64));

    let env = TemplateEnv::empty()
        .with_actor(Some(&actor))
        .with_tenant(Some("acme"))
        .with_arguments(&args)
        .with_argument_defs(ARG_DEFS)
        .with_context(&context)
        .with_atomic_update(&atomic_update)
        .with_now(fixed_now);

    let (e, rep) = fill_template(&Expr::actor("id"), &env).unwrap();
    assert_eq!(e, Expr::lit(7_i64));
    assert!(rep.referenced_actor && !rep.missing_actor && !rep.missing_actor_attr);

    let (e, _) = fill_template(&Expr::actor_path(["org", "org_id"]), &env).unwrap();
    assert_eq!(e, Expr::lit(42_i64));

    let (e, _) = fill_template(&Expr::arg("missing"), &env).unwrap();
    assert_eq!(
        e,
        Expr::Cast {
            expr: Box::new(Expr::null()),
            ty: AttrType::Integer
        }
    );

    let (e, _) = fill_template(&Expr::context_path(["req", "id"]), &env).unwrap();
    assert_eq!(e, Expr::lit("r1"));

    let (e, _) = fill_template(&Expr::tenant(), &env).unwrap();
    assert_eq!(e, Expr::lit("acme"));

    let (e, _) = fill_template(&Expr::atomic_ref("count"), &env).unwrap();
    assert_eq!(e, Expr::field("count") + Expr::lit(1_i64));

    let (now_expr, _) = fill_template(&Expr::now(), &env).unwrap();
    assert_eq!(
        now_expr,
        Expr::Cast {
            expr: Box::new(Expr::lit("2026-12-02T15:30:00.123456Z")),
            ty: AttrType::UTC_DATETIME_USEC,
        }
    );
    let (today_expr, _) = fill_template(&Expr::today(), &env).unwrap();
    assert_eq!(
        today_expr,
        Expr::Cast {
            expr: Box::new(Expr::lit("2026-12-02")),
            ty: AttrType::Date,
        }
    );

    // StaticExpr zero-alloc borrow fast path
    fn cached_no_template() -> &'static StaticExpr {
        static CACHE: OnceLock<StaticExpr> = OnceLock::new();
        CACHE.get_or_init(|| StaticExpr::new(Expr::field("title").string_length()))
    }
    let src = ExprSource::cached(cached_no_template);
    let resolved = src.resolve(&TemplateEnv::empty()).unwrap();
    assert!(matches!(resolved, Cow::Borrowed(_)));
    assert_eq!(src.get().local_fields, vec!["title".to_string()]);
}

#[test]
fn capability_gaps_report_unsupported_plan_node() {
    let row = fields! { "title" => "ok" };
    let ctx = EvalContext::record(&SAMPLE_RES, &row);

    let parent = Expr::parent(Expr::field("title"));
    assert!(matches!(
        eval_expr(&parent, &ctx),
        Err(Error::UnsupportedPlanNode {
            node: "parent_expr",
            data_layer: DataLayerKind::Memory
        })
    ));

    let multi_ref = Expr::ref_path(["author"], "name");
    assert!(matches!(
        eval_expr(&multi_ref, &ctx),
        Err(Error::UnsupportedPlanNode {
            node: "relationship_path",
            data_layer: DataLayerKind::Memory
        })
    ));

    let multi_exists = Expr::exists(["a", "b"], Expr::true_());
    assert!(matches!(
        eval_expr(&multi_exists, &ctx),
        Err(Error::UnsupportedPlanNode {
            node: "multi_hop_exists",
            data_layer: DataLayerKind::Memory
        })
    ));

    let frag = Expr::sql_fragment(crate::SqlFragment::new(&[DataLayerKind::Postgres], &[]));
    assert!(matches!(
        eval_expr(&frag, &ctx),
        Err(Error::UnsupportedPlanNode {
            node: "sql_fragment",
            data_layer: DataLayerKind::Memory
        })
    ));

    // Arity check
    let bad_call = Expr::Call {
        func: BuiltinFn::Lower,
        args: vec![Expr::field("title"), Expr::lit("extra")],
    };
    assert!(bind_expr(&bad_call, &SAMPLE_RES, TrustLevel::Trusted).is_err());

    // Incompatible comparison rejected at typecheck
    let bad_cmp = Expr::Binary {
        op: BinaryOp::Eq,
        left: Box::new(Expr::field("id")),
        right: Box::new(Expr::field("count")),
    };
    assert!(matches!(
        bind_and_type(&bad_cmp, &SAMPLE_RES, TrustLevel::Trusted, None),
        Err(Error::TypeMismatch { .. })
    ));
}

#[test]
fn literal_null_eq_rejected_in_named_calc_and_atomic_pipeline() {
    use crate::FieldMap;
    use crate::action::{ActionDef, Change};
    use crate::expr::{CalculationDef, ExprSource, apply_named_with_args};

    fn bad_null_expr() -> Expr {
        Expr::field("title").eq(Expr::null())
    }
    fn bad_atomic_expr() -> Expr {
        Expr::if_else(
            Expr::field("title").eq(Expr::null()),
            Expr::lit(0i64),
            Expr::field("count"),
        )
    }

    static CALCS: &[CalculationDef] = &[CalculationDef::from_expr(
        "bad_calc",
        AttrType::Boolean,
        bad_null_expr,
    )];
    static CHANGES: &[Change] = &[Change::AtomicUpdate {
        field: "count",
        expr: ExprSource::dynamic(bad_atomic_expr),
    }];
    static ACTIONS: &[ActionDef] = &[ActionDef::update("bad_update").changes(CHANGES)];
    static RES: ResourceDef = ResourceDef {
        calculations: CALCS,
        actions: ACTIONS,
        ..SAMPLE_RES
    };

    let mut row = fields! { "title" => "hi", "count" => 1i64 };
    assert!(matches!(
        apply_named_with_args(&RES, &mut row, "bad_calc", &FieldMap::new()),
        Err(Error::Invalid(ref msg)) if msg.contains("is_nil")
    ));

    let res = crate::pipeline::apply_changes(&RES, &mut row, &ACTIONS[0], None, &FieldMap::new());
    assert!(matches!(res, Err(Error::Invalid(ref msg)) if msg.contains("is_nil")));
}

#[test]
fn apply_named_cycle_guard_and_sibling_arg_isolation() {
    use crate::FieldMap;
    use crate::expr::{CalculationDef, apply_named_with_args};

    fn calc_a() -> Expr {
        Expr::field("b").add(Expr::lit(1i64))
    }
    fn calc_b() -> Expr {
        Expr::field("a").add(Expr::lit(1i64))
    }
    fn sibling_calc() -> Expr {
        Expr::coalesce([Expr::arg("k"), Expr::lit(10i64)])
    }
    fn outer_calc() -> Expr {
        Expr::field("sibling").add(Expr::arg("k"))
    }

    static CALCS: &[CalculationDef] = &[
        CalculationDef::from_expr("a", AttrType::Integer, calc_a),
        CalculationDef::from_expr("b", AttrType::Integer, calc_b),
        CalculationDef::from_expr("sibling", AttrType::Integer, sibling_calc),
        CalculationDef::from_expr("outer", AttrType::Integer, outer_calc),
    ];
    static RES: ResourceDef = ResourceDef {
        calculations: CALCS,
        ..SAMPLE_RES
    };

    // Cyclic calculation a -> b -> a returns Invalid instead of stack-overflowing.
    let mut row = fields! { "title" => "hi", "count" => 1i64 };
    assert!(matches!(
        apply_named_with_args(&RES, &mut row, "a", &FieldMap::new()),
        Err(Error::Invalid(ref msg)) if msg.contains("cyclic")
    ));

    // Sibling calculation must not inherit outer's `args`: sibling sees ^arg(k) = null -> 10,
    // outer sees ^arg(k) = 5 -> 10 + 5 = 15 (not 5 + 5 = 10).
    let mut row2 = fields! { "title" => "hi", "count" => 1i64 };
    let args = fields! { "k" => 5i64 };
    apply_named_with_args(&RES, &mut row2, "outer", &args).unwrap();
    assert_eq!(row2.get("sibling"), Some(&Value::Int(10)));
    assert_eq!(row2.get("outer"), Some(&Value::Int(15)));
}

#[test]
fn eval_neg_rejects_numeric_string_for_string_attribute() {
    let row = fields! { "title" => "123" };
    let res = eval_expr(
        &Expr::field("title").neg(),
        &EvalContext::record(&SAMPLE_RES, &row),
    );
    assert!(
        matches!(res, Err(Error::TypeMismatch { .. })),
        "R2-N2: unary neg on String attribute must return TypeMismatch, got {res:?}"
    );
}
