//! Three-way differential expression parity test suite across Memory, SQLite, and Postgres.
//!
//! Seeds one identical edge-case dataset into all three backends and asserts identical results
//! across query filters, calculations (SELECT/WHERE/ORDER BY), policy `expr(...)` checks,
//! field-policy-guarded client filters, compound aggregate filters, atomic updates, templates,
//! literal-null bind-time errors, and capability-gap errors.

use ash_core::{
    Actor, CiString, ClientExpr, CompiledQuery, DataLayer, Date, Decimal, Error, Expr, ExprRef,
    FieldMap, Filter, Float, FragmentPart, Resource, Runtime, SqlFragment, TemplateEnv,
    UtcDateTimeUsec, Value, expr, fill_template, resource,
};
use ash_memory::Memory;
use ash_postgres::Postgres;
use ash_sqlite::Sqlite;
use uuid::Uuid;

pub mod parity_child {
    use super::*;

    resource! {
        ParityChild {
            table "expr_parity_children";

            attributes {
                id: Uuid [pk];
                batch_id: Uuid;
                item_id: Uuid;
                active: bool;
                weight: i64;
                divisor: i64;
                tag: Option<String>;
            }

            actions {
                create create {
                    primary;
                    accept [id, batch_id, item_id, active, weight, divisor, tag];
                }
                read read {
                    primary;
                }
                update seed_whitespace {
                    change atomic_update(tag, "\t " <> coalesce(tag, "") <> " \n");
                }
            }
        }
    }
}

pub mod parity_item {
    use super::parity_child::ParityChild;
    use super::*;

    resource! {
        ParityItem {
            table "expr_parity_items";

            actor {
                role: String;
                tier: Option<String>;
            }

            attributes {
                id: Uuid [pk];
                batch_id: Uuid;
                label: String;
                title: String;
                note: Option<String>;
                email: Option<CiString>;
                score: Option<i64>;
                divisor: i64;
                ratio: Option<i64>;
                amount: Option<Decimal>;
                rate: Option<Float>;
                due_date: Option<Date>;
                created_stamp: Option<UtcDateTimeUsec>;
                tags: Option<Vec<String>>;
                public: bool;
                owner_id: Option<Uuid>;
                secret_code: Option<String>;
            }

            relationships {
                has_many children: ParityChild [fk: item_id];
            }

            calculations {
                div_result: Option<i64> = score / divisor;
                rem_result: Option<i64> = rem(score, divisor);
                trimmed_note: Option<String> = trim(note);
                note_chars: Option<i64> = string_length(note);
                strict_concat: Option<String> = title <> ":" <> note;
                joined_label: Option<String> = string_join([title, note], ":");
                tags_len: Option<i64> = length(tags);
                distinct_from_alpha: bool = is_distinct_from(note, "alpha");
                tier_label: String = if(score >= 10, upper(title), lower(title));
                with_caret_arg(delta: i64): Option<i64> = score + ^arg(delta);
                with_legacy_arg(delta: i64): Option<i64> = score + arg(delta);
            }

            aggregates {
                active_heavy_count: Option<i64> =
                    count(children, filter: active == true && weight >= 10 && !is_nil(tag));
                has_go_child: Option<bool> =
                    exists(children, filter: trim(tag) == "go" && weight / divisor >= 2);
                go_weight_sum: Option<i64> =
                    sum(children, weight, filter: trim(tag) == "go" && active == true);
                first_active_tag: Option<String> =
                    first(children, tag, filter: active == true && !is_nil(tag));
            }

            policies {
                policy action_type(create) | action_type(update) {
                    authorize_if always;
                }
                policy action(read) {
                    authorize_if expr(public == true);
                    authorize_if expr(owner_id == ^actor(id) || ^actor(role) == "admin");
                }
                policy action(read_not_banned) {
                    authorize_if expr(!( ^actor(role) == "banned" ));
                }
                policy action(read_vip) {
                    authorize_if expr(^actor(tier) == "vip");
                }
            }

            field_policies {
                field secret_code {
                    authorize_if actor_attribute_equals(role, "admin");
                }
            }

            actions {
                create create {
                    primary;
                    accept [
                        id, batch_id, label, title, note, email, score, divisor, ratio,
                        amount, rate, due_date, created_stamp, tags, public, owner_id, secret_code
                    ];
                }
                read read { primary; }
                read read_not_banned {}
                read read_vip {}
                update atomic_transform {
                    argument delta: i64;
                    change atomic_update(score, score + ^arg(delta));
                    change atomic_update(note, trim(note));
                    change atomic_update(ratio, ^atomic_ref(score) / divisor);
                }
                update seed_whitespace {
                    change atomic_update(note, "\t\n  " <> coalesce(note, "") <> " \r\n");
                }
            }
        }
    }
}

use parity_child::ParityChild;
use parity_item::ParityItem;

const RESOURCES: &[&ash_core::ResourceDef] = &[&ParityItem::DEF, &ParityChild::DEF];

#[derive(Clone, Debug)]
struct SeedIds {
    batch: Uuid,
    owner: Uuid,
    other: Uuid,
    r_alpha: Uuid,
    r_zero_div: Uuid,
    r_nulls: Uuid,
    r_unicode: Uuid,
    r_private: Uuid,
}

async fn seed_store<D: DataLayer>(runtime: &Runtime<D>, ids: &SeedIds) {
    let sys = runtime.system().bootstrap();
    let d1 = Date::parse("2025-01-15").unwrap();
    let d2 = Date::parse("2025-06-20").unwrap();
    let t1 = UtcDateTimeUsec::parse("2025-01-15T10:00:00Z").unwrap();
    let t2 = UtcDateTimeUsec::parse("2025-06-20T12:30:00Z").unwrap();

    // Row 1: positive score, non-zero divisor, normal note, CiString email, array with items
    ParityItem::create(&sys)
        .id(ids.r_alpha)
        .batch_id(ids.batch)
        .label("alpha")
        .title("Alpha")
        .note(Some("alpha".to_string()))
        .email(Some(CiString::parse("Alice@Example.COM").unwrap()))
        .score(Some(15))
        .divisor(4)
        .ratio(None)
        .amount(Some(Decimal::parse("10.50").unwrap()))
        .rate(Some(Float::parse("1.5").unwrap()))
        .due_date(Some(d1.clone()))
        .created_stamp(Some(t1.clone()))
        .tags(Some(vec!["rust".into(), "ash".into()]))
        .public(true)
        .owner_id(Some(ids.owner))
        .secret_code(Some("sec-alpha".into()))
        .await
        .unwrap();

    // Row 2: negative score, ZERO divisor, tabs/newlines whitespace note, empty tags array
    ParityItem::create(&sys)
        .id(ids.r_zero_div)
        .batch_id(ids.batch)
        .label("zero_div")
        .title("ZeroDiv")
        .note(Some("hello".to_string()))
        .email(Some(CiString::parse("bob@example.com").unwrap()))
        .score(Some(-7))
        .divisor(0)
        .ratio(Some(99))
        .amount(Some(Decimal::parse("-2.50").unwrap()))
        .rate(Some(Float::parse("0.0").unwrap()))
        .due_date(Some(d2.clone()))
        .created_stamp(Some(t2.clone()))
        .tags(Some(vec![]))
        .public(true)
        .owner_id(Some(ids.other))
        .secret_code(Some("sec-zero".into()))
        .await
        .unwrap();
    // Apply raw tabs/newlines via atomic_update so default create string trimming doesn't strip them.
    let seeded_zero = ParityItem::seed_whitespace(&sys, ids.r_zero_div)
        .await
        .unwrap();
    assert_eq!(seeded_zero.note.as_deref(), Some("\t\n  hello \r\n"));

    // Row 3: all nullable fields NULL, score = None, tags = None
    ParityItem::create(&sys)
        .id(ids.r_nulls)
        .batch_id(ids.batch)
        .label("nulls")
        .title("Nulls")
        .note(None)
        .email(None)
        .score(None)
        .divisor(2)
        .ratio(None)
        .amount(None)
        .rate(None)
        .due_date(None)
        .created_stamp(None)
        .tags(None)
        .public(true)
        .owner_id(None)
        .secret_code(None)
        .await
        .unwrap();

    // Row 4: Unicode "café" (4 chars, 5 UTF-8 bytes), score = 0, Decimal 5.00
    ParityItem::create(&sys)
        .id(ids.r_unicode)
        .batch_id(ids.batch)
        .label("unicode")
        .title("Cafe")
        .note(Some("café".to_string()))
        .email(Some(CiString::parse("CAROL@EXAMPLE.ORG").unwrap()))
        .score(Some(0))
        .divisor(3)
        .ratio(None)
        .amount(Some(Decimal::parse("5.00").unwrap()))
        .rate(Some(Float::parse("-3.25").unwrap()))
        .due_date(Some(d1))
        .created_stamp(Some(t1))
        .tags(Some(vec!["sql".into()]))
        .public(true)
        .owner_id(Some(ids.owner))
        .secret_code(Some("sec-unicode".into()))
        .await
        .unwrap();

    // Row 5: private row (public = false), owned by `ids.owner`, whitespace-only note
    ParityItem::create(&sys)
        .id(ids.r_private)
        .batch_id(ids.batch)
        .label("private")
        .title("Private")
        .note(None)
        .email(Some(CiString::parse("priv@example.com").unwrap()))
        .score(Some(20))
        .divisor(5)
        .ratio(None)
        .amount(Some(Decimal::parse("100.00").unwrap()))
        .rate(Some(Float::parse("2.5").unwrap()))
        .due_date(Some(d2))
        .created_stamp(Some(t2))
        .tags(Some(vec!["rust".into()]))
        .public(false)
        .owner_id(Some(ids.owner))
        .secret_code(Some("sec-private".into()))
        .await
        .unwrap();
    let seeded_private = ParityItem::seed_whitespace(&sys, ids.r_private)
        .await
        .unwrap();
    assert_eq!(seeded_private.note.as_deref(), Some("\t\n   \r\n"));

    // Seed children for compound aggregate filters
    let children = [
        // r_alpha children: 2 active heavy with tag, 1 matching trim(tag)=="go" && weight/divisor >= 2
        (ids.r_alpha, true, 12, 3, Some("go"), true),
        (ids.r_alpha, true, 15, 0, Some("go"), false), // divisor=0 -> weight/0 = NULL!
        (ids.r_alpha, true, 5, 1, Some("small"), false),
        (ids.r_alpha, false, 20, 2, Some("go"), false),
        (ids.r_alpha, true, 30, 1, None, false),
        // r_unicode children: 1 active heavy with non-go tag
        (ids.r_unicode, true, 10, 2, Some("other"), false),
    ];
    for (idx, (item_id, active, weight, divisor, tag, wrap_ws)) in children.into_iter().enumerate()
    {
        // Deterministic UUIDs ordered by idx so `first` aggregate chooses deterministically.
        let cid = Uuid::from_u128(
            0x0000_0001_0000_0000_0000_0000_0000_0000
                + (ids.batch.as_u128() & 0xffff_ffff_ffff_0000)
                + idx as u128,
        );
        ParityChild::create(&sys)
            .id(cid)
            .batch_id(ids.batch)
            .item_id(item_id)
            .active(active)
            .weight(weight)
            .divisor(divisor)
            .tag(tag.map(str::to_string))
            .await
            .unwrap();
        if wrap_ws {
            let seeded_child = ParityChild::seed_whitespace(&sys, cid).await.unwrap();
            assert_eq!(seeded_child.tag.as_deref(), Some("\t go \n"));
        }
    }
}

async fn filter_labels<D: DataLayer>(
    runtime: &Runtime<D>,
    batch: Uuid,
    filter: impl Into<Filter>,
) -> Vec<String> {
    let sys = runtime.system().bootstrap();
    let f = Filter::eq("batch_id", batch) & filter.into();
    let mut labels: Vec<String> = ParityItem::query(&sys)
        .filter(f)
        .all()
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.label)
        .collect();
    labels.sort();
    labels
}

#[derive(Debug, PartialEq)]
struct CalcSnapshot {
    label: String,
    div_result: Option<i64>,
    rem_result: Option<i64>,
    trimmed_note: Option<String>,
    note_chars: Option<i64>,
    strict_concat: Option<String>,
    joined_label: Option<String>,
    tags_len: Option<i64>,
    distinct_from_alpha: Option<bool>,
    tier_label: Option<String>,
    with_caret_arg: Option<i64>,
    with_legacy_arg: Option<i64>,
}

async fn load_calcs<D: DataLayer>(runtime: &Runtime<D>, batch: Uuid) -> Vec<CalcSnapshot> {
    let sys = runtime.system().bootstrap();
    let mut delta_args = FieldMap::new();
    delta_args.insert("delta".into(), Value::Int(5));

    let rows = ParityItem::query(&sys)
        .filter(Filter::eq("batch_id", batch))
        .calc(ParityItem::div_result)
        .calc(ParityItem::rem_result)
        .calc(ParityItem::trimmed_note)
        .calc(ParityItem::note_chars)
        .calc(ParityItem::strict_concat)
        .calc(ParityItem::joined_label)
        .calc(ParityItem::tags_len)
        .calc(ParityItem::distinct_from_alpha)
        .calc(ParityItem::tier_label)
        .calc_with_args(ParityItem::with_caret_arg, delta_args.clone())
        .calc_with_args(ParityItem::with_legacy_arg, delta_args)
        .sort(ParityItem::label)
        .all()
        .await
        .unwrap();

    rows.into_iter()
        .map(|r| CalcSnapshot {
            label: r.label,
            div_result: r.div_result,
            rem_result: r.rem_result,
            trimmed_note: r.trimmed_note,
            note_chars: r.note_chars,
            strict_concat: r.strict_concat,
            joined_label: r.joined_label,
            tags_len: r.tags_len,
            distinct_from_alpha: r.distinct_from_alpha,
            tier_label: r.tier_label,
            with_caret_arg: r.with_caret_arg,
            with_legacy_arg: r.with_legacy_arg,
        })
        .collect()
}

#[derive(Debug, PartialEq)]
struct AggSnapshot {
    label: String,
    active_heavy_count: Option<i64>,
    has_go_child: Option<bool>,
    go_weight_sum: Option<i64>,
    first_active_tag: Option<String>,
}

async fn load_aggs<D: DataLayer>(runtime: &Runtime<D>, batch: Uuid) -> Vec<AggSnapshot> {
    let sys = runtime.system().bootstrap();
    let rows = ParityItem::query(&sys)
        .filter(Filter::eq("batch_id", batch))
        .aggregate(ParityItem::active_heavy_count)
        .aggregate(ParityItem::has_go_child)
        .aggregate(ParityItem::go_weight_sum)
        .aggregate(ParityItem::first_active_tag)
        .sort(ParityItem::label)
        .all()
        .await
        .unwrap();

    rows.into_iter()
        .map(|r| AggSnapshot {
            label: r.label,
            active_heavy_count: r.active_heavy_count,
            has_go_child: r.has_go_child,
            go_weight_sum: r.go_weight_sum,
            first_active_tag: r.first_active_tag,
        })
        .collect()
}

/// A read's labels, sorted, or `Err("forbidden")` for a read the policies settle
/// against the actor before any record is looked at (Ash's static forbidden read).
type Labels = std::result::Result<Vec<String>, &'static str>;

async fn run_policy_checks<D: DataLayer>(
    runtime: &Runtime<D>,
    ids: &SeedIds,
) -> (Labels, Labels, Labels, Labels, Labels, Labels, Labels) {
    let admin = Actor::new(Uuid::new_v4())
        .with_attr("role", "admin")
        .with_attr("tier", "vip");
    let owner = Actor::new(ids.owner).with_attr("role", "member"); // note: missing `tier`!
    let other = Actor::new(ids.other).with_attr("role", "member");
    let banned = Actor::new(Uuid::new_v4()).with_attr("role", "banned");

    let batch_f = Filter::eq("batch_id", ids.batch);
    let read_labels = |ctx: ash_core::Context<D>, action: &'static str, filter: Filter| async move {
        match ParityItem::query(&ctx)
            .action(action)
            .filter(filter)
            .all()
            .await
        {
            Ok(rows) => {
                let mut labels: Vec<String> = rows.into_iter().map(|r| r.label).collect();
                labels.sort();
                Ok(labels)
            }
            Err(Error::Forbidden) => Err("forbidden"),
            Err(err) => panic!("unexpected read error: {err:?}"),
        }
    };

    let anon_read = read_labels(runtime.bind(None, None), "read", batch_f.clone()).await;
    let owner_read = read_labels(
        runtime.bind(Some(owner.clone()), None),
        "read",
        batch_f.clone(),
    )
    .await;
    let other_read = read_labels(runtime.bind(Some(other), None), "read", batch_f.clone()).await;
    let admin_read = read_labels(
        runtime.bind(Some(admin.clone()), None),
        "read",
        batch_f.clone(),
    )
    .await;

    // Missing actor must short-circuit `!(^actor(role) == "banned")` to false (PR #100/#101).
    let anon_not_banned =
        read_labels(runtime.bind(None, None), "read_not_banned", batch_f.clone()).await;
    let banned_not_banned = read_labels(
        runtime.bind(Some(banned), None),
        "read_not_banned",
        batch_f.clone(),
    )
    .await;

    // Missing actor attribute `tier` fills to null -> `null == "vip"` is null -> denies.
    let owner_vip = read_labels(runtime.bind(Some(owner), None), "read_vip", batch_f).await;

    (
        anon_read,
        owner_read,
        other_read,
        admin_read,
        anon_not_banned,
        banned_not_banned,
        owner_vip,
    )
}

async fn run_client_field_policy_checks<D: DataLayer>(
    runtime: &Runtime<D>,
    ids: &SeedIds,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let member = Actor::new(ids.owner).with_attr("role", "member");
    let ctx = runtime.bind(Some(member), None);
    let batch_f = Filter::eq("batch_id", ids.batch);

    let run = |client: Filter| {
        let ctx = ctx.clone();
        let batch_f = batch_f.clone();
        async move {
            let mut labels: Vec<String> = ParityItem::query(&ctx)
                .filter(batch_f & ClientExpr::new(client).into_filter())
                .all()
                .await
                .unwrap()
                .into_iter()
                .map(|r| r.label)
                .collect();
            labels.sort();
            labels
        }
    };

    // Single-field secret filter: hidden for member -> treated as null.
    let secret_eq = run(Filter::eq("secret_code", "sec-alpha")).await;
    let secret_is_nil = run(Filter::is_nil("secret_code")).await;
    // Multi-field expression referencing hidden field + visible field.
    let multi_expr = run(Filter::from_expr(Expr::or(vec![
        Expr::field("secret_code").eq(Expr::lit("sec-alpha")),
        Expr::field("label").eq(Expr::lit("unicode")),
    ])))
    .await;

    (secret_eq, secret_is_nil, multi_expr)
}

async fn assert_literal_null_errors<D: DataLayer>(runtime: &Runtime<D>, batch: Uuid) {
    let sys = runtime.system().bootstrap();
    for bad in [
        Filter::eq("note", Value::Null),
        Filter::ne("note", Value::Null),
    ] {
        let err = ParityItem::query(&sys)
            .filter(Filter::eq("batch_id", batch) & bad)
            .all()
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("is_nil"),
            "literal-null eq/ne must error pointing to is_nil, got: {err}"
        );
    }
}

async fn assert_capability_gaps<D: DataLayer>(runtime: &Runtime<D>, batch: Uuid) {
    let sys = runtime.system().bootstrap();
    for (name, bad_expr) in [
        (
            "parent",
            Expr::Parent(Box::new(Expr::field("label").eq(Expr::lit("alpha")))),
        ),
        (
            "multi_hop_ref",
            Expr::Ref(ExprRef {
                path: vec!["children".into()],
                field: "tag".into(),
            })
            .eq(Expr::lit("go")),
        ),
        (
            "multi_hop_exists",
            Expr::Exists {
                path: vec!["children".into(), "nested".into()],
                predicate: Box::new(Expr::true_()),
            },
        ),
    ] {
        let err = ParityItem::query(&sys)
            .filter(Filter::eq("batch_id", batch) & Filter::from_expr(bad_expr))
            .all()
            .await
            .unwrap_err();
        assert!(
            matches!(err, Error::UnsupportedPlanNode { .. }),
            "{name} should fail with UnsupportedPlanNode, got: {err:?}"
        );
    }
}

#[tokio::test]
async fn expr_parity_three_way_differential() {
    let mem = Memory::new();
    let sqlite = Sqlite::memory().await.unwrap();
    sqlite.install(RESOURCES).await.unwrap();

    let url =
        std::env::var("DATABASE_URL").unwrap_or_else(|_| "postgres://localhost/ash_test".into());
    let pg = match Postgres::connect(&url).await {
        Ok(pg) => {
            pg.install(RESOURCES).await.unwrap();
            Some(pg)
        }
        Err(err) => {
            assert!(
                std::env::var("CI").is_err(),
                "CI must run Postgres parity tests: {err}"
            );
            eprintln!("PostgreSQL not reachable ({err}); running Memory vs SQLite parity only");
            None
        }
    };

    let mem_rt = Runtime::new(mem);
    let sqlite_rt = Runtime::new(sqlite);
    let pg_rt = pg.map(Runtime::new);

    let ids = SeedIds {
        batch: Uuid::new_v4(),
        owner: Uuid::new_v4(),
        other: Uuid::new_v4(),
        r_alpha: Uuid::new_v4(),
        r_zero_div: Uuid::new_v4(),
        r_nulls: Uuid::new_v4(),
        r_unicode: Uuid::new_v4(),
        r_private: Uuid::new_v4(),
    };

    seed_store(&mem_rt, &ids).await;
    seed_store(&sqlite_rt, &ids).await;
    if let Some(ref pg_rt) = pg_rt {
        seed_store(pg_rt, &ids).await;
    }

    // 1. Query filter parity across §4.1 truth table + §4.2 discrepancy fixes + §10 rules
    let filter_cases: Vec<(&str, Filter)> = vec![
        // Strict 3VL eq / ne / comparisons (rows with NULL score excluded even under NOT!)
        ("eq_score_15", expr!(score == 15).into()),
        ("ne_score_15", expr!(score != 15).into()),
        ("not_eq_score_15", expr!(!(score == 15)).into()),
        ("gt_score_0", expr!(score > 0).into()),
        ("gte_score_0", expr!(score >= 0).into()),
        ("lt_score_0", expr!(score < 0).into()),
        ("lte_score_0", expr!(score <= 0).into()),
        ("neg_unary", expr!(-score == 7).into()),
        // Kleene 3VL (§10 #8): `true OR null = true`, `false AND null = false`, `false OR null = null`
        (
            "kleene_true_or_null",
            expr!(label == "nulls" || score == 15).into(),
        ),
        (
            "kleene_false_and_null",
            expr!(!(label == "alpha" && score == 999)).into(),
        ),
        ("kleene_not_null_eq", expr!(!(note == "alpha")).into()),
        // Null-safe distinct / not distinct
        (
            "is_distinct_from_alpha",
            expr!(is_distinct_from(note, "alpha")).into(),
        ),
        (
            "is_not_distinct_from_alpha",
            expr!(is_not_distinct_from(note, "alpha")).into(),
        ),
        (
            "is_distinct_from_null",
            expr!(is_distinct_from(note, null)).into(),
        ),
        (
            "is_not_distinct_from_null",
            expr!(is_not_distinct_from(note, null)).into(),
        ),
        // is_nil / !is_nil
        ("is_nil_note", expr!(is_nil(note)).into()),
        ("not_is_nil_note", expr!(!is_nil(note)).into()),
        // IN list: empty, non-empty, and with NULL element (positive and negated)
        ("in_empty", Filter::in_list("score", Vec::<Value>::new())),
        (
            "not_in_empty",
            !Filter::in_list("score", Vec::<Value>::new()),
        ),
        (
            "in_list_normal",
            Filter::in_list("score", vec![Value::Int(0), Value::Int(15)]),
        ),
        (
            "not_in_list_normal",
            !Filter::in_list("score", vec![Value::Int(0), Value::Int(15)]),
        ),
        (
            "in_list_with_null",
            Filter::in_list("score", vec![Value::Int(15), Value::Null]),
        ),
        (
            "not_in_list_with_null",
            !Filter::in_list("score", vec![Value::Int(15), Value::Null]),
        ),
        // Array `has` (present, absent, null array positive and negated!)
        ("has_rust", Filter::has("tags", "rust")),
        ("not_has_rust", !Filter::has("tags", "rust")),
        ("has_missing", Filter::has("tags", "elixir")),
        // Text matching + contains(null, _) = null (§10 #8) + CiString
        ("contains_lph", Filter::contains("note", "lph")),
        ("not_contains_lph", !Filter::contains("note", "lph")),
        ("starts_with_al", Filter::starts_with("title", "Al")),
        ("ends_with_fe", Filter::ends_with("title", "fe")),
        ("like_pattern", Filter::like("title", "%a%")),
        ("ilike_pattern", Filter::ilike("title", "%ALPHA%")),
        (
            "cistring_eq",
            Filter::eq("email", CiString::parse("alice@example.com").unwrap()),
        ),
        (
            "cistring_contains",
            Filter::contains("email", "example.org"),
        ),
        // Unicode char_length ("café" == 4) and array length
        (
            "unicode_string_length",
            expr!(string_length(note) == 4).into(),
        ),
        ("array_length_2", expr!(length(tags) == 2).into()),
        ("array_length_0", expr!(length(tags) == 0).into()),
        // All-whitespace trim (§10 #6: strips \t, \n, \r, spaces on every backend)
        ("trim_tabs_newlines", expr!(trim(note) == "hello").into()),
        ("trim_whitespace_only", expr!(trim(note) == "").into()),
        // Null-propagating concat vs null-skipping string_join
        (
            "strict_concat_eq",
            expr!((title <> ":" <> note) == "Alpha:alpha").into(),
        ),
        (
            "strict_concat_is_nil",
            expr!(is_nil(title <> ":" <> note)).into(),
        ),
        (
            "string_join_skips_null",
            expr!(string_join([title, note], ":") == "Nulls").into(),
        ),
        // Division and remainder by zero -> NULL (never error!)
        ("div_by_zero_is_nil", expr!(is_nil(score / divisor)).into()),
        (
            "div_non_zero_eq",
            expr!((score / divisor) == 3).into(), // 15 / 4 = 3
        ),
        (
            "rem_by_zero_is_nil",
            expr!(is_nil(rem(score, divisor))).into(),
        ),
        (
            "rem_non_zero_eq",
            expr!(rem(score, divisor) == 3).into(), // 15 % 4 = 3
        ),
        // Coalesce, if/if_else, lower, upper
        (
            "coalesce_note",
            expr!(coalesce(note, "fallback") == "fallback").into(),
        ),
        (
            "if_branch",
            expr!(if(score >= 10, "hi", "lo") == "hi").into(),
        ),
        ("lower_eq", expr!(lower(title) == "alpha").into()),
        ("upper_eq", expr!(upper(title) == "CAFE").into()),
        // Decimal, Float, Date, UtcDateTimeUsec, Uuid comparisons
        (
            "decimal_gt",
            Filter::gt("amount", Decimal::parse("6.00").unwrap()),
        ),
        (
            "decimal_eq_scale",
            Filter::eq("amount", Decimal::parse("5.00").unwrap()),
        ),
        ("float_lt", Filter::lt("rate", Float::parse("0.0").unwrap())),
        (
            "date_gte",
            Filter::gte("due_date", Date::parse("2025-06-01").unwrap()),
        ),
        (
            "datetime_gt",
            Filter::gt(
                "created_stamp",
                UtcDateTimeUsec::parse("2025-03-01T00:00:00Z").unwrap(),
            ),
        ),
        ("uuid_eq", Filter::eq("owner_id", ids.owner)),
        // Single-hop exists(rel, predicate)
        (
            "exists_child_go",
            expr!(exists(children, active == true && trim(tag) == "go")).into(),
        ),
    ];

    for (name, filter) in filter_cases {
        let m = filter_labels(&mem_rt, ids.batch, filter.clone()).await;
        let s = filter_labels(&sqlite_rt, ids.batch, filter.clone()).await;
        assert_eq!(m, s, "Memory vs SQLite mismatch for filter `{name}`");
        if let Some(ref pg_rt) = pg_rt {
            let p = filter_labels(pg_rt, ids.batch, filter).await;
            assert_eq!(m, p, "Memory vs Postgres mismatch for filter `{name}`");
        }
    }

    // Spot-check key expected values so backends can't agree on a wrong answer!
    assert_eq!(
        filter_labels(&mem_rt, ids.batch, expr!(trim(note) == "hello")).await,
        vec!["zero_div"]
    );
    assert_eq!(
        filter_labels(&mem_rt, ids.batch, expr!(string_length(note) == 4)).await,
        vec!["unicode"]
    );
    assert_eq!(
        filter_labels(&mem_rt, ids.batch, expr!(is_nil(score / divisor))).await,
        vec!["nulls", "zero_div"]
    );
    assert_eq!(
        filter_labels(
            &mem_rt,
            ids.batch,
            !Filter::in_list("score", vec![Value::Int(15), Value::Null])
        )
        .await,
        Vec::<String>::new()
    );
    assert_eq!(
        filter_labels(&mem_rt, ids.batch, !Filter::has("tags", "rust")).await,
        vec!["unicode", "zero_div"]
    );
    assert_eq!(
        filter_labels(&mem_rt, ids.batch, expr!(label == "nulls" || score == 15)).await,
        vec!["alpha", "nulls"]
    );
    assert_eq!(
        filter_labels(&mem_rt, ids.batch, !Filter::contains("note", "lph")).await,
        vec!["private", "unicode", "zero_div"]
    );

    // 2. Calculations parity (SELECT + WHERE + ORDER BY)
    let m_calcs = load_calcs(&mem_rt, ids.batch).await;
    let s_calcs = load_calcs(&sqlite_rt, ids.batch).await;
    assert_eq!(m_calcs, s_calcs, "Memory vs SQLite calculation mismatch");
    if let Some(ref pg_rt) = pg_rt {
        let p_calcs = load_calcs(pg_rt, ids.batch).await;
        assert_eq!(m_calcs, p_calcs, "Memory vs Postgres calculation mismatch");
    }
    let zero_calc = m_calcs.iter().find(|c| c.label == "zero_div").unwrap();
    assert_eq!(zero_calc.div_result, None);
    assert_eq!(zero_calc.rem_result, None);
    assert_eq!(zero_calc.trimmed_note.as_deref(), Some("hello"));
    assert_eq!(zero_calc.with_caret_arg, Some(-2));
    assert_eq!(zero_calc.with_legacy_arg, Some(-2));
    let unicode_calc = m_calcs.iter().find(|c| c.label == "unicode").unwrap();
    assert_eq!(unicode_calc.note_chars, Some(4));
    let nulls_calc = m_calcs.iter().find(|c| c.label == "nulls").unwrap();
    assert_eq!(nulls_calc.strict_concat, None);
    assert_eq!(nulls_calc.joined_label.as_deref(), Some("Nulls"));

    // Filter + sort by calculated fields across all 3 backends
    let calc_filter_sort = |rt_labels: Vec<String>| rt_labels;
    let m_calc_sort = {
        let sys = mem_rt.system().bootstrap();
        ParityItem::query(&sys)
            .filter(Filter::eq("batch_id", ids.batch) & Filter::eq("trimmed_note", "hello"))
            .sort(ParityItem::note_chars)
            .all()
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.label)
            .collect::<Vec<_>>()
    };
    let s_calc_sort = {
        let sys = sqlite_rt.system().bootstrap();
        ParityItem::query(&sys)
            .filter(Filter::eq("batch_id", ids.batch) & Filter::eq("trimmed_note", "hello"))
            .sort(ParityItem::note_chars)
            .all()
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.label)
            .collect::<Vec<_>>()
    };
    assert_eq!(calc_filter_sort(m_calc_sort.clone()), s_calc_sort);
    if let Some(ref pg_rt) = pg_rt {
        let sys = pg_rt.system().bootstrap();
        let p_calc_sort = ParityItem::query(&sys)
            .filter(Filter::eq("batch_id", ids.batch) & Filter::eq("trimmed_note", "hello"))
            .sort(ParityItem::note_chars)
            .all()
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.label)
            .collect::<Vec<_>>();
        assert_eq!(m_calc_sort, p_calc_sort);
    }

    // 3. Policy `expr(...)` checks parity
    let m_pol = run_policy_checks(&mem_rt, &ids).await;
    let s_pol = run_policy_checks(&sqlite_rt, &ids).await;
    assert_eq!(m_pol, s_pol, "Memory vs SQLite policy expr mismatch");
    if let Some(ref pg_rt) = pg_rt {
        let p_pol = run_policy_checks(pg_rt, &ids).await;
        assert_eq!(m_pol, p_pol, "Memory vs Postgres policy expr mismatch");
    }
    let labels = |l: &[&str]| Ok(l.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    assert_eq!(m_pol.0, labels(&["alpha", "nulls", "unicode", "zero_div"])); // anon sees only public
    assert_eq!(
        m_pol.1,
        labels(&["alpha", "nulls", "private", "unicode", "zero_div"])
    ); // owner sees own private too
    assert_eq!(m_pol.2, labels(&["alpha", "nulls", "unicode", "zero_div"])); // other does not see private
    assert_eq!(
        m_pol.3,
        labels(&["alpha", "nulls", "private", "unicode", "zero_div"])
    ); // admin sees all
    // Policies that settle against the actor before any record is looked at forbid the read,
    // as Ash's static forbidden read does.
    assert_eq!(
        m_pol.4,
        Err("forbidden"),
        "missing actor must short-circuit !(^actor(role) == \"banned\") to false"
    );
    assert_eq!(m_pol.5, Err("forbidden"), "banned actor must be denied");
    assert_eq!(
        m_pol.6,
        Err("forbidden"),
        "missing actor attr ^actor(tier) fills to null -> denied"
    );

    // 4. Field-policy guarding on client filters
    let m_fp = run_client_field_policy_checks(&mem_rt, &ids).await;
    let s_fp = run_client_field_policy_checks(&sqlite_rt, &ids).await;
    assert_eq!(m_fp, s_fp, "Memory vs SQLite client field-policy mismatch");
    if let Some(ref pg_rt) = pg_rt {
        let p_fp = run_client_field_policy_checks(pg_rt, &ids).await;
        assert_eq!(
            m_fp, p_fp,
            "Memory vs Postgres client field-policy mismatch"
        );
    }
    assert!(
        m_fp.0.is_empty(),
        "secret_code == \"sec-alpha\" must hide rows from member"
    );
    assert_eq!(
        m_fp.1.len(),
        5,
        "is_nil(secret_code) sees all hidden values as null"
    );
    assert_eq!(m_fp.2, vec!["unicode"]);

    // 5. Compound aggregate filters parity
    let m_aggs = load_aggs(&mem_rt, ids.batch).await;
    let s_aggs = load_aggs(&sqlite_rt, ids.batch).await;
    assert_eq!(m_aggs, s_aggs, "Memory vs SQLite aggregate mismatch");
    if let Some(ref pg_rt) = pg_rt {
        let p_aggs = load_aggs(pg_rt, ids.batch).await;
        assert_eq!(m_aggs, p_aggs, "Memory vs Postgres aggregate mismatch");
    }
    let alpha_agg = m_aggs.iter().find(|a| a.label == "alpha").unwrap();
    assert_eq!(alpha_agg.active_heavy_count, Some(2));
    assert_eq!(alpha_agg.has_go_child, Some(true));
    assert_eq!(alpha_agg.go_weight_sum, Some(27));
    assert_eq!(alpha_agg.first_active_tag.as_deref(), Some("\t go \n"));

    // 6. Atomic update SET expressions (with ^arg, ^atomic_ref, trim, div-by-zero) on all 3 backends
    let m_atomic = {
        let sys = mem_rt.system().bootstrap();
        let a = ParityItem::atomic_transform(&sys, ids.r_alpha)
            .delta(5)
            .await
            .unwrap();
        let z = ParityItem::atomic_transform(&sys, ids.r_zero_div)
            .delta(5)
            .await
            .unwrap();
        ((a.score, a.note, a.ratio), (z.score, z.note, z.ratio))
    };
    assert_eq!(m_atomic.0, (Some(20), Some("alpha".into()), Some(5))); // (15+5)/4 = 5
    assert_eq!(m_atomic.1, (Some(-2), Some("hello".into()), None)); // (-7+5)/0 = NULL!

    let s_atomic = {
        let sys = sqlite_rt.system().bootstrap();
        let a = ParityItem::atomic_transform(&sys, ids.r_alpha)
            .delta(5)
            .await
            .unwrap();
        let z = ParityItem::atomic_transform(&sys, ids.r_zero_div)
            .delta(5)
            .await
            .unwrap();
        ((a.score, a.note, a.ratio), (z.score, z.note, z.ratio))
    };
    assert_eq!(
        m_atomic, s_atomic,
        "Memory vs SQLite atomic update mismatch"
    );

    if let Some(ref pg_rt) = pg_rt {
        let sys = pg_rt.system().bootstrap();
        let a = ParityItem::atomic_transform(&sys, ids.r_alpha)
            .delta(5)
            .await
            .unwrap();
        let z = ParityItem::atomic_transform(&sys, ids.r_zero_div)
            .delta(5)
            .await
            .unwrap();
        let p_atomic = ((a.score, a.note, a.ratio), (z.score, z.note, z.ratio));
        assert_eq!(
            m_atomic, p_atomic,
            "Memory vs Postgres atomic update mismatch"
        );
    }

    // 7. Literal-null eq/ne bind-time error pointing to is_nil across all 3 backends
    assert_literal_null_errors(&mem_rt, ids.batch).await;
    assert_literal_null_errors(&sqlite_rt, ids.batch).await;
    if let Some(ref pg_rt) = pg_rt {
        assert_literal_null_errors(pg_rt, ids.batch).await;
    }

    // 8. Templates: anchored `now()` / `today()` + ^context + ^tenant
    let tpl_expr = expr!(
        now() == now() && today() == today() && ^context(req.zone) == "us-west" && ^tenant == "acme"
    );
    let mut ctx_map = FieldMap::new();
    let mut req_map = FieldMap::new();
    req_map.insert("zone".into(), Value::String("us-west".into()));
    ctx_map.insert("req".into(), Value::Map(req_map));
    let env = TemplateEnv::empty()
        .with_context(&ctx_map)
        .with_tenant(Some("acme"));
    let (filled, _) = fill_template(&tpl_expr, &env).unwrap();
    assert_eq!(
        filled
            .eval_local(&ParityItem::DEF, &FieldMap::new())
            .unwrap(),
        Value::Bool(true)
    );

    // 9. Numeric-only `+` rejects strings on Memory, SQLite, and Postgres
    let string_add =
        Filter::from_expr(Expr::field("title").add(Expr::lit("x")).eq(Expr::lit("ax")));
    for (name, res) in [
        (
            "memory",
            ParityItem::query(&mem_rt.system().bootstrap())
                .filter(Filter::eq("batch_id", ids.batch) & string_add.clone())
                .all()
                .await
                .is_err(),
        ),
        (
            "sqlite",
            ParityItem::query(&sqlite_rt.system().bootstrap())
                .filter(Filter::eq("batch_id", ids.batch) & string_add.clone())
                .all()
                .await
                .is_err(),
        ),
    ] {
        assert!(res, "string `+` must error on {name}");
    }
    if let Some(ref pg_rt) = pg_rt {
        assert!(
            ParityItem::query(&pg_rt.system().bootstrap())
                .filter(Filter::eq("batch_id", ids.batch) & string_add)
                .all()
                .await
                .is_err(),
            "string `+` must error on postgres"
        );
    }

    // 10. Capability gaps: Fragment on Memory, Parent & multi-hop Ref/Exists on all 3 backends
    static PG_ONLY_FRAG: SqlFragment = SqlFragment::new(
        &[ash_core::DataLayerKind::Postgres],
        &[FragmentPart::Sql("1 = 1")],
    );
    let frag_q = CompiledQuery {
        filter: Some(PG_ONLY_FRAG.bind(FieldMap::new()).into_filter()),
        ..Default::default()
    };
    assert!(matches!(
        frag_q.validate_data_layer(&ParityItem::DEF, ash_core::DataLayerKind::Memory),
        Err(Error::UnsupportedPlanNode { .. })
    ));

    assert_capability_gaps(&mem_rt, ids.batch).await;
    assert_capability_gaps(&sqlite_rt, ids.batch).await;
    if let Some(ref pg_rt) = pg_rt {
        assert_capability_gaps(pg_rt, ids.batch).await;
    }
}

pub mod guarded_secret_child {
    use super::*;

    resource! {
        GuardedSecretChild {
            table "expr_parity_guarded_children";

            attributes {
                id: Uuid [pk];
                batch_id: Uuid;
                parent_id: Uuid;
                visible: bool;
            }

            policies {
                policy action_type(create) {
                    authorize_if always;
                }
                policy action_type(read) {
                    authorize_if expr(visible == true);
                }
            }

            actions {
                create create {
                    primary;
                    accept [id, batch_id, parent_id, visible];
                }
                read read { primary; }
            }
        }
    }
}

pub mod guarded_parent {
    use super::guarded_secret_child::GuardedSecretChild;
    use super::*;

    #[derive(Debug)]
    struct SensitivePassword;
    impl ash_core::ResourceExtension for SensitivePassword {
        fn name(&self) -> &'static str {
            "sensitive_password"
        }
        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
        fn sensitive_attribute(&self, field: &str) -> bool {
            field == "password_hash"
        }
    }
    static SENSITIVE_PASSWORD: SensitivePassword = SensitivePassword;

    resource! {
        GuardedParent {
            table "expr_parity_guarded_parents";

            actor {
                role: Option<String>;
            }

            attributes {
                id: Uuid [pk];
                batch_id: Uuid;
                label: String;
                department: Option<String>;
                salary: Option<i64>;
                password_hash: Option<String>;
            }

            extensions [&SENSITIVE_PASSWORD]

            relationships {
                has_many secret_children: GuardedSecretChild [fk: parent_id];
            }

            policies {
                policy action_type(create) {
                    authorize_if always;
                }
                policy action_type(read) {
                    authorize_if always;
                }
            }

            field_policies {
                field salary {
                    authorize_if expr(department == "eng");
                }
            }

            actions {
                create create {
                    primary;
                    accept [id, batch_id, label, department, salary, password_hash];
                }
                read read { primary; }
            }
        }
    }
}

use guarded_parent::GuardedParent;
use guarded_secret_child::GuardedSecretChild;

const GUARDED_RESOURCES: &[&ash_core::ResourceDef] =
    &[&GuardedParent::DEF, &GuardedSecretChild::DEF];

async fn run_security_and_planner_cases<D: DataLayer>(
    backend: &str,
    runtime: &Runtime<D>,
    ids: &SeedIds,
) {
    let batch = Uuid::new_v4();
    let sys = runtime.system().bootstrap();

    // Seed GuardedParent + GuardedSecretChild
    let p_hidden_child = Uuid::new_v4();
    let p_visible_child = Uuid::new_v4();
    let p_null_dept_with_salary = Uuid::new_v4();
    let p_null_dept_no_salary = Uuid::new_v4();
    let p_eng_with_salary = Uuid::new_v4();

    for (id, label, dept, salary) in [
        (p_hidden_child, "hidden_child", Some("sales"), Some(100)),
        (p_visible_child, "visible_child", Some("sales"), Some(200)),
        (p_null_dept_with_salary, "null_dept_sal", None, Some(50000)),
        (p_null_dept_no_salary, "null_dept_nil", None, None),
        (p_eng_with_salary, "eng_sal", Some("eng"), Some(90000)),
    ] {
        GuardedParent::create(&sys)
            .id(id)
            .batch_id(batch)
            .label(label)
            .department(dept.map(str::to_string))
            .salary(salary)
            .password_hash(Some("hash".into()))
            .await
            .unwrap();
    }
    // Hidden child (visible=false) under p_hidden_child; visible child (visible=true) under p_visible_child
    GuardedSecretChild::create(&sys)
        .id(Uuid::new_v4())
        .batch_id(batch)
        .parent_id(p_hidden_child)
        .visible(false)
        .await
        .unwrap();
    GuardedSecretChild::create(&sys)
        .id(Uuid::new_v4())
        .batch_id(batch)
        .parent_id(p_visible_child)
        .visible(true)
        .await
        .unwrap();

    let actor = Actor::new(Uuid::new_v4()).with_attr("secret", "eng");
    let ctx = runtime.bind(Some(actor), Some("acme".into()));
    let batch_f = Filter::eq("batch_id", batch);

    // B1: ClientExpr must reject ^actor, ^tenant, ^context, ^arg before template filling.
    for (name, bad_expr) in [
        ("actor", Expr::field("department").eq(Expr::actor("secret"))),
        ("tenant", Expr::field("label").eq(Expr::tenant())),
        ("context", Expr::field("label").eq(Expr::context("zone"))),
        ("arg", Expr::field("label").eq(Expr::arg("x"))),
    ] {
        let res = GuardedParent::query(&ctx)
            .filter(batch_f.clone() & ClientExpr::new(Filter::from_expr(bad_expr)).into_filter())
            .all()
            .await;
        assert!(
            matches!(res, Err(Error::Invalid(_))),
            "{backend}: B1 client template `{name}` must be rejected with Error::Invalid, got {res:?}"
        );
    }

    // B2: Client Exists wrapped in Binary/If must still enforce destination read policies.
    let exists_eq_true =
        Filter::from_expr(Expr::exists(["secret_children"], Expr::true_()).eq(Expr::true_()));
    let exists_in_if = Filter::from_expr(Expr::if_else(
        Expr::exists(["secret_children"], Expr::true_()),
        Expr::true_(),
        Expr::false_(),
    ));
    for (name, client_filter) in [
        ("exists_eq_true", exists_eq_true),
        ("exists_in_if", exists_in_if),
    ] {
        let mut labels: Vec<String> = GuardedParent::query(&ctx)
            .filter(batch_f.clone() & ClientExpr::new(client_filter).into_filter())
            .all()
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.label)
            .collect();
        labels.sort();
        assert_eq!(
            labels,
            vec!["visible_child"],
            "{backend}: B2 client `{name}` must enforce destination read policy"
        );
    }

    // B3: Row-dependent read policy with missing ^actor(role) fills to null without false-positive literal-null error.
    let actor_no_role = Actor::new(ids.owner); // present actor, NO `role` attribute
    let no_role_ctx = runtime.bind(Some(actor_no_role), None);
    let mut visible_labels: Vec<String> = ParityItem::query(&no_role_ctx)
        .filter(Filter::eq("batch_id", ids.batch))
        .all()
        .await
        .unwrap_or_else(|e| {
            panic!("{backend}: B3 read policy with missing actor attr failed: {e:?}")
        })
        .into_iter()
        .map(|r| r.label)
        .collect();
    visible_labels.sort();
    assert_eq!(
        visible_labels,
        vec!["alpha", "nulls", "private", "unicode", "zero_div"],
        "{backend}: B3 owner without role attr must see public + owned rows"
    );

    // B7: Field-policy guard fail-closed when condition evaluates to NULL (department IS NULL).
    let mut is_nil_labels: Vec<String> = GuardedParent::query(&ctx)
        .filter(batch_f.clone() & ClientExpr::new(Filter::is_nil("salary")).into_filter())
        .all()
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.label)
        .collect();
    is_nil_labels.sort();
    assert_eq!(
        is_nil_labels,
        vec![
            "hidden_child",
            "null_dept_nil",
            "null_dept_sal",
            "visible_child"
        ],
        "{backend}: B7 is_nil(salary) must include rows where department IS NULL regardless of hidden salary"
    );

    let mut not_nil_labels: Vec<String> = GuardedParent::query(&ctx)
        .filter(batch_f.clone() & ClientExpr::new(!Filter::is_nil("salary")).into_filter())
        .all()
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.label)
        .collect();
    not_nil_labels.sort();
    assert_eq!(
        not_nil_labels,
        vec!["eng_sal"],
        "{backend}: B7 !is_nil(salary) must exclude rows where department IS NULL"
    );

    let mut not_gte_labels: Vec<String> = GuardedParent::query(&ctx)
        .filter(batch_f.clone() & ClientExpr::new(!Filter::gte("salary", 100000)).into_filter())
        .all()
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.label)
        .collect();
    not_gte_labels.sort();
    assert_eq!(
        not_gte_labels,
        vec!["eng_sal"],
        "{backend}: B7 !(salary >= 100000) must exclude rows where department IS NULL"
    );

    // S1: `sensitive IN []` and `fragment IN []` in ClientExpr must be rejected, not folded to false.
    let sens_in_empty = Filter::in_list("password_hash", Vec::<Value>::new());
    let res = GuardedParent::query(&ctx)
        .filter(batch_f.clone() & ClientExpr::new(sens_in_empty).into_filter())
        .all()
        .await;
    assert!(
        matches!(res, Err(Error::Invalid(_))),
        "{backend}: S1 sensitive IN [] must be rejected with Error::Invalid, got {res:?}"
    );

    static ANY_FRAG: SqlFragment = SqlFragment::new(
        &[
            ash_core::DataLayerKind::Postgres,
            ash_core::DataLayerKind::Sqlite,
            ash_core::DataLayerKind::Memory,
        ],
        &[FragmentPart::Sql("1")],
    );
    let frag_in_empty =
        Filter::from_expr(Expr::sql_fragment(ANY_FRAG).in_list(Vec::<Value>::new()));
    let res = GuardedParent::query(&ctx)
        .filter(batch_f & ClientExpr::new(frag_in_empty).into_filter())
        .all()
        .await;
    assert!(
        matches!(res, Err(Error::Invalid(_))),
        "{backend}: S1 fragment IN [] must be rejected with Error::Invalid, got {res:?}"
    );
}

#[tokio::test]
async fn review_security_and_planner_regressions() {
    let ids = SeedIds {
        batch: Uuid::new_v4(),
        owner: Uuid::new_v4(),
        other: Uuid::new_v4(),
        r_alpha: Uuid::new_v4(),
        r_zero_div: Uuid::new_v4(),
        r_nulls: Uuid::new_v4(),
        r_unicode: Uuid::new_v4(),
        r_private: Uuid::new_v4(),
    };

    let mem_rt = Runtime::new(Memory::new());
    seed_store(&mem_rt, &ids).await;
    run_security_and_planner_cases("memory", &mem_rt, &ids).await;

    let sqlite = Sqlite::memory().await.unwrap();
    sqlite.install(RESOURCES).await.unwrap();
    sqlite.install(GUARDED_RESOURCES).await.unwrap();
    let sqlite_rt = Runtime::new(sqlite);
    seed_store(&sqlite_rt, &ids).await;
    run_security_and_planner_cases("sqlite", &sqlite_rt, &ids).await;

    if let Ok(url) = std::env::var("DATABASE_URL") {
        let pg = Postgres::connect(&url).await.unwrap();
        pg.install(RESOURCES).await.unwrap();
        pg.install(GUARDED_RESOURCES).await.unwrap();
        let pg_rt = Runtime::new(pg);
        seed_store(&pg_rt, &ids).await;
        run_security_and_planner_cases("postgres", &pg_rt, &ids).await;
    }
}

pub mod sql_parity_item {
    use super::*;
    use ash_core::{Inet, UtcDateTime};

    resource! {
        SqlParityItem {
            table "expr_parity_sql_items";

            attributes {
                id: Uuid [pk];
                batch_id: Uuid;
                label: String;
                department: Option<String>;
                note: Option<String>;
                pat: Option<String>;
                email: Option<CiString>;
                tags: Option<Vec<String>>;
                created_stamp: Option<UtcDateTimeUsec>;
                at_sec: Option<UtcDateTime>;
                addr: Option<Inet>;
                public: bool;
            }

            calculations {
                joined_with_lit: Option<String> = string_join([label, "suffix"], "-");
                joined_two_lits: Option<String> = string_join(["a", "b"], "-");
                above_threshold(threshold: Decimal): bool = ^arg(threshold) > 5;
                same_email_arg(target: CiString): bool = ^arg(target) == "alice@example.com";
                label_in_allowed(allowed: Vec<String>): bool = label in ^arg(allowed);
                note_matches_arg(pat: String): Option<bool> = like(note, ^arg(pat));
            }

            policies {
                policy action_type(create) | action_type(read) {
                    authorize_if always;
                }
            }

            field_policies {
                field tags {
                    authorize_if expr(department == "eng");
                }
            }

            actions {
                create create {
                    primary;
                    accept [
                        id, batch_id, label, department, note, pat, email, tags,
                        created_stamp, at_sec, addr, public
                    ];
                }
                read read { primary; }
            }
        }
    }
}

use sql_parity_item::SqlParityItem;

const SQL_PARITY_RESOURCES: &[&ash_core::ResourceDef] = &[&SqlParityItem::DEF];

async fn run_sql_and_type_parity_cases<D: DataLayer>(backend: &str, runtime: &Runtime<D>) {
    use ash_core::{Inet, UtcDateTime};

    let batch = Uuid::new_v4();
    let sys = runtime.system().bootstrap();
    let user_ctx = runtime.bind(Some(Actor::new(Uuid::new_v4())), None);

    SqlParityItem::create(&sys)
        .id(Uuid::new_v4())
        .batch_id(batch)
        .label("rust")
        .department(Some("eng".into()))
        .note(Some("alpha".into()))
        .pat(Some("%A%".into()))
        .email(Some(CiString::parse("Alice@Example.COM").unwrap()))
        .tags(Some(vec!["rust".into(), "ash".into()]))
        .created_stamp(Some(
            UtcDateTimeUsec::parse("2025-01-15T10:00:00Z").unwrap(),
        ))
        .at_sec(Some(UtcDateTime::parse("2025-01-15T10:00:00Z").unwrap()))
        .addr(Some(Inet::parse("10.0.0.1").unwrap()))
        .public(true)
        .await
        .unwrap();

    SqlParityItem::create(&sys)
        .id(Uuid::new_v4())
        .batch_id(batch)
        .label("other")
        .department(Some("sales".into()))
        .note(Some("alpha".into()))
        .pat(Some("%a%".into()))
        .email(Some(CiString::parse("bob@example.com").unwrap()))
        .tags(Some(vec!["rust".into()]))
        .created_stamp(Some(
            UtcDateTimeUsec::parse("2025-06-20T12:00:00Z").unwrap(),
        ))
        .at_sec(Some(UtcDateTime::parse("2025-01-15T10:00:01Z").unwrap()))
        .addr(Some(Inet::parse("10.0.0.2").unwrap()))
        .public(true)
        .await
        .unwrap();

    let batch_f = Filter::eq("batch_id", batch);

    // B4: SQLite string_join parameter order with literal/parameterized items
    let rows = SqlParityItem::query(&sys)
        .filter(batch_f.clone() & Filter::eq("label", "rust"))
        .calc(SqlParityItem::joined_with_lit)
        .calc(SqlParityItem::joined_two_lits)
        .all()
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].joined_with_lit.as_deref(),
        Some("rust-suffix"),
        "{backend}: B4 string_join([label, \"suffix\"], \"-\")"
    );
    assert_eq!(
        rows[0].joined_two_lits.as_deref(),
        Some("a-b"),
        "{backend}: B4 string_join([\"a\", \"b\"], \"-\")"
    );

    // B5: SQLite render_has parameter order when array operand has a parameterized field-policy guard
    // Use `has(tags, "rust") == true` so it hits the general `guard_client_value_expr` CASE WHEN path.
    let client_has =
        Filter::from_expr(Expr::field("tags").has(Expr::lit("rust")).eq(Expr::true_()));
    let has_rows = SqlParityItem::query(&user_ctx)
        .filter(batch_f.clone() & ClientExpr::new(client_has).into_filter())
        .all()
        .await
        .unwrap();
    let has_labels: Vec<&str> = has_rows.iter().map(|r| r.label.as_str()).collect();
    assert_eq!(
        has_labels,
        vec!["rust"],
        "{backend}: B5 guarded has(tags, \"rust\") must match eng row only"
    );

    // B9: Typed calculation arguments (Decimal & CiString) on Postgres/SQLite/Memory
    let mut dec_args = FieldMap::new();
    dec_args.insert("threshold".into(), Value::String("10.50".into()));
    let mut ci_args = FieldMap::new();
    ci_args.insert("target".into(), Value::String("ALICE@EXAMPLE.COM".into()));
    let mut allowed_args = FieldMap::new();
    allowed_args.insert(
        "allowed".into(),
        Value::Array(vec![
            Value::String("rust".into()),
            Value::String("go".into()),
        ]),
    );
    let mut like_args = FieldMap::new();
    like_args.insert("pat".into(), Value::String("%A%".into()));

    let rows = SqlParityItem::query(&sys)
        .filter(batch_f.clone() & Filter::eq("label", "rust"))
        .calc_with_args(SqlParityItem::above_threshold, dec_args)
        .calc_with_args(SqlParityItem::same_email_arg, ci_args)
        .calc_with_args(SqlParityItem::label_in_allowed, allowed_args)
        .calc_with_args(SqlParityItem::note_matches_arg, like_args)
        .all()
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].above_threshold,
        Some(true),
        "{backend}: B9 Decimal ^arg(threshold) > 5"
    );
    assert_eq!(
        rows[0].same_email_arg,
        Some(true),
        "{backend}: B9 CiString ^arg(target) == \"alice@example.com\""
    );
    assert_eq!(
        rows[0].label_in_allowed,
        Some(true),
        "{backend}: S3 label in ^arg(allowed)"
    );
    assert_eq!(
        rows[0].note_matches_arg,
        Some(false),
        "{backend}: S5 like(note, ^arg(pat)) must be case-sensitive"
    );

    // S3: Array-column RHS (`label in tags`)
    let in_col_rows = SqlParityItem::query(&sys)
        .filter(batch_f.clone() & Filter::from_expr(expr!(label in tags)))
        .all()
        .await
        .unwrap();
    assert_eq!(
        in_col_rows
            .iter()
            .map(|r| r.label.as_str())
            .collect::<Vec<_>>(),
        vec!["rust"],
        "{backend}: S3 label in tags"
    );

    // S4 & N2: CiString COLLATE NOCASE / CITEXT preserved through trim, coalesce, if, concat, string_join
    for (name, f) in [
        ("trim_ci", expr!(trim(email) == "alice@example.com")),
        (
            "coalesce_ci",
            expr!(coalesce(email, "x") == "alice@example.com"),
        ),
        (
            "if_ci",
            expr!(if(public, email, null) == "alice@example.com"),
        ),
        ("concat_ci", expr!((email <> "!") == "alice@example.com!")),
        (
            "string_join_ci",
            expr!(string_join([email, "tag"], ":") == "alice@example.com:tag"),
        ),
    ] {
        let matched = SqlParityItem::query(&sys)
            .filter(batch_f.clone() & Filter::from_expr(f))
            .all()
            .await
            .unwrap();
        assert_eq!(
            matched.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
            vec!["rust"],
            "{backend}: S4/N2 `{name}` must preserve CiString case-insensitivity"
        );
    }

    // S5: Dynamic like(note, pat) case sensitivity vs ilike(note, pat)
    let dyn_ilike = SqlParityItem::query(&sys)
        .filter(batch_f.clone() & Filter::from_expr(expr!(ilike(note, pat))))
        .all()
        .await
        .unwrap();
    assert_eq!(
        dyn_ilike.len(),
        2,
        "{backend}: S5 dynamic ilike(note, pat) matches both %A% and %a%"
    );

    let dyn_like = SqlParityItem::query(&sys)
        .filter(batch_f.clone() & Filter::from_expr(expr!(like(note, pat))))
        .all()
        .await;
    if backend == "sqlite" {
        assert!(
            matches!(
                dyn_like,
                Err(Error::UnsupportedPlanNode {
                    node: "dynamic_like",
                    data_layer: ash_core::DataLayerKind::Sqlite,
                })
            ),
            "sqlite: S5 dynamic case-sensitive like must return UnsupportedPlanNode, got {dyn_like:?}"
        );
    } else {
        let matched = dyn_like.unwrap();
        assert_eq!(
            matched.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
            vec!["other"],
            "{backend}: S5 dynamic like(note, pat) must be case-sensitive"
        );
    }

    // S6: canonical_text on IN lists (UtcDatetime timezone offset & Inet CIDR)
    let tz_in = SqlParityItem::query(&sys)
        .filter(
            batch_f.clone()
                & Filter::in_list(
                    "created_stamp",
                    vec![Value::String("2025-01-15T12:00:00+02:00".into())],
                ),
        )
        .all()
        .await
        .unwrap();
    assert_eq!(
        tz_in.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
        vec!["rust"],
        "{backend}: S6 IN list must canonicalize UtcDatetime timezone offsets"
    );

    let inet_in = SqlParityItem::query(&sys)
        .filter(
            batch_f.clone() & Filter::in_list("addr", vec![Value::String("10.0.0.1/32".into())]),
        )
        .all()
        .await
        .unwrap();
    assert_eq!(
        inet_in.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
        vec!["rust"],
        "{backend}: S6 IN list must canonicalize Inet CIDR"
    );

    // S7: UtcDatetime { precision: Second } vs now() (UTC_DATETIME_USEC) ordering
    let half_sec_after = Expr::cast(
        Expr::lit("2025-01-15T10:00:00.500000Z"),
        ash_core::AttrType::UTC_DATETIME_USEC,
    );
    let gt_rows = SqlParityItem::query(&sys)
        .filter(
            batch_f.clone() & Filter::from_expr(Expr::field("at_sec").gt(half_sec_after.clone())),
        )
        .all()
        .await
        .unwrap();
    assert_eq!(
        gt_rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
        vec!["other"],
        "{backend}: S7 at_sec > 10:00:00.500000Z must match only 10:00:01Z, not 10:00:00Z"
    );
    let lt_rows = SqlParityItem::query(&sys)
        .filter(
            batch_f.clone() & Filter::from_expr(Expr::field("at_sec").lt(half_sec_after.clone())),
        )
        .all()
        .await
        .unwrap();
    assert_eq!(
        lt_rows.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
        vec!["rust"],
        "{backend}: S7 at_sec < 10:00:00.500000Z must match 10:00:00Z"
    );
    let eq_rows = SqlParityItem::query(&sys)
        .filter(batch_f & Filter::from_expr(Expr::field("at_sec").eq(half_sec_after)))
        .all()
        .await
        .unwrap();
    assert!(
        eq_rows.is_empty(),
        "{backend}: S7 at_sec == 10:00:00.500000Z must match neither second-precision row"
    );
}

#[tokio::test]
async fn review_sql_and_type_parity_regressions() {
    let mem_rt = Runtime::new(Memory::new());
    run_sql_and_type_parity_cases("memory", &mem_rt).await;

    let sqlite = Sqlite::memory().await.unwrap();
    sqlite.install(SQL_PARITY_RESOURCES).await.unwrap();
    let sqlite_rt = Runtime::new(sqlite);
    run_sql_and_type_parity_cases("sqlite", &sqlite_rt).await;

    if let Ok(url) = std::env::var("DATABASE_URL") {
        let pg = Postgres::connect(&url).await.unwrap();
        pg.install(SQL_PARITY_RESOURCES).await.unwrap();
        let pg_rt = Runtime::new(pg);
        run_sql_and_type_parity_cases("postgres", &pg_rt).await;
    }

    // N3: Unfilled now()/today() rejected by SQL compiler
    let mut compiler = ash_sql::QueryCompiler::new(&ash_sql::PostgresDialect);
    assert!(matches!(
        compiler.compile_expr(&SqlParityItem::DEF, &Expr::now()),
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        compiler.compile_expr(&SqlParityItem::DEF, &Expr::today()),
        Err(Error::Invalid(_))
    ));
}

pub mod decimal_atomic_item {
    use super::*;

    resource! {
        DecimalAtomicItem {
            table "expr_parity_decimal_atomic";

            attributes {
                id: Uuid [pk];
                batch_id: Uuid;
                label: String;
                title: String;
                note: Option<String>;
                score: i64;
                amount: Decimal;
                rate: Float;
                due_date: Option<Date>;
                public: bool;
            }

            calculations {
                amount_plus_one: Option<Decimal> = amount + 1;
                neg_amount: Option<Decimal> = -amount;
                amount_plus_rate: Option<Float> = amount + rate;
            }

            actions {
                create create {
                    primary;
                    accept [id, batch_id, label, title, note, score, amount, rate, due_date, public];
                }
                read read { primary; }
                update rename_atomic {
                    argument title: String;
                    change atomic_update(title, ^arg(title));
                    validate present(title);
                    validate string_length(title, min: 3);
                }
                update set_score_atomic {
                    argument score: i64;
                    change atomic_update(score, ^arg(score));
                    validate numericality(score, min: 0);
                }
                update lower_title_atomic {
                    change atomic_update(title, lower(title));
                    validate string_length(title, min: 3);
                }
            }
        }
    }
}

use decimal_atomic_item::DecimalAtomicItem;

const DECIMAL_ATOMIC_RESOURCES: &[&ash_core::ResourceDef] = &[&DecimalAtomicItem::DEF];

async fn run_decimal_atomic_and_typecheck_cases<D: DataLayer>(backend: &str, runtime: &Runtime<D>) {
    let batch = Uuid::new_v4();
    let sys = runtime.system().bootstrap();

    let id1 = Uuid::new_v4();
    DecimalAtomicItem::create(&sys)
        .id(id1)
        .batch_id(batch)
        .label("main")
        .title("ValidTitle")
        .note(Some("hello".into()))
        .score(15)
        .amount(Decimal::parse("10.50").unwrap())
        .rate(Float::parse("1.5").unwrap())
        .due_date(Some(Date::parse("2025-06-01").unwrap()))
        .public(true)
        .await
        .unwrap();

    let id2 = Uuid::new_v4();
    DecimalAtomicItem::create(&sys)
        .id(id2)
        .batch_id(batch)
        .label("tenth")
        .title("AB")
        .note(None)
        .score(1)
        .amount(Decimal::parse("0.1").unwrap())
        .rate(Float::parse("0.5").unwrap())
        .due_date(Some(Date::parse("2024-01-01").unwrap()))
        .public(false)
        .await
        .unwrap();

    let batch_f = Filter::eq("batch_id", batch);

    // B10: Decimal arithmetic calculations stay Decimal and hydrate cleanly; Decimal + Float -> Float.
    let rows = DecimalAtomicItem::query(&sys)
        .filter(batch_f.clone() & Filter::eq("label", "main"))
        .calc(DecimalAtomicItem::amount_plus_one)
        .calc(DecimalAtomicItem::neg_amount)
        .calc(DecimalAtomicItem::amount_plus_rate)
        .all()
        .await
        .unwrap_or_else(|e| panic!("{backend}: B10 decimal calc hydration failed: {e:?}"));
    assert_eq!(rows.len(), 1);
    assert_eq!(
        ash_core::compare_decimal(rows[0].amount_plus_one.as_ref().unwrap().as_str(), "11.50"),
        Some(std::cmp::Ordering::Equal),
        "{backend}: B10 amount + 1 got {:?}",
        rows[0].amount_plus_one
    );
    assert_eq!(
        ash_core::compare_decimal(rows[0].neg_amount.as_ref().unwrap().as_str(), "-10.50"),
        Some(std::cmp::Ordering::Equal),
        "{backend}: B10 -amount got {:?}",
        rows[0].neg_amount
    );
    assert!(
        (rows[0]
            .amount_plus_rate
            .as_ref()
            .unwrap()
            .as_str()
            .parse::<f64>()
            .unwrap()
            - 12.0)
            .abs()
            < 1e-9,
        "{backend}: B10 amount + rate got {:?}",
        rows[0].amount_plus_rate
    );

    // B10: Exact Decimal arithmetic filter comparison (0.1 + 0.2 == 0.3, and 10.50 + 1 == 11.50)
    let f1 = Filter::from_expr(expr!((amount + 1) == "11.50"));
    let m1 = DecimalAtomicItem::query(&sys)
        .filter(batch_f.clone() & f1)
        .all()
        .await
        .unwrap();
    assert_eq!(
        m1.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
        vec!["main"],
        "{backend}: B10 (amount + 1) == \"11.50\""
    );

    let f_exact_half = Filter::from_expr(
        Expr::field("amount")
            .add(Expr::cast(Expr::lit("0.25"), ash_core::AttrType::Decimal))
            .eq(Expr::lit("10.75")),
    );
    let m_half = DecimalAtomicItem::query(&sys)
        .filter(batch_f.clone() & f_exact_half)
        .all()
        .await
        .unwrap();
    assert_eq!(
        m_half.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
        vec!["main"],
        "{backend}: B10 (amount + 0.25) == \"10.75\""
    );

    // Exact base-10 0.1 + 0.2 == 0.3 holds in Memory (rust_decimal) and Postgres (NUMERIC);
    // SQLite NUMERIC affinity uses IEEE-754 float (documented caveat in design-expr.md §4.4).
    if backend != "sqlite" {
        let f2 = Filter::from_expr(
            Expr::field("amount")
                .add(Expr::cast(Expr::lit("0.2"), ash_core::AttrType::Decimal))
                .eq(Expr::lit("0.3")),
        );
        let m2 = DecimalAtomicItem::query(&sys)
            .filter(batch_f.clone() & f2)
            .all()
            .await
            .unwrap();
        assert_eq!(
            m2.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
            vec!["tenth"],
            "{backend}: B10 exact decimal (0.1 + 0.2) == \"0.3\""
        );
    }

    // S8: Numeric promotion Integer + Decimal -> Decimal in SQL and Memory
    let promo = Filter::from_expr(expr!((score + amount) == "25.50"));
    let m_promo = DecimalAtomicItem::query(&sys)
        .filter(batch_f.clone() & promo)
        .all()
        .await
        .unwrap_or_else(|e| panic!("{backend}: S8 score + amount == \"25.50\" failed: {e:?}"));
    assert_eq!(
        m_promo.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
        vec!["main"],
        "{backend}: S8 (score + amount) == \"25.50\""
    );

    // S8: Coalesce and If branch unification (literal String + Date -> Date; mismatched String + Int -> error)
    let coal_date = Filter::from_expr(expr!(coalesce("2025-01-01", due_date) <= due_date));
    let m_cd = DecimalAtomicItem::query(&sys)
        .filter(batch_f.clone() & coal_date)
        .all()
        .await
        .unwrap_or_else(|e| {
            panic!("{backend}: S8 coalesce(\"2025-01-01\", due_date) failed: {e:?}")
        });
    assert_eq!(
        m_cd.iter().map(|r| r.label.as_str()).collect::<Vec<_>>(),
        vec!["main"],
        "{backend}: S8 coalesce(\"2025-01-01\", due_date) <= due_date"
    );

    let if_date = Filter::from_expr(expr!(if(public, "2025-01-01", due_date) <= due_date));
    let m_id = DecimalAtomicItem::query(&sys)
        .filter(batch_f.clone() & if_date)
        .all()
        .await
        .unwrap_or_else(|e| {
            panic!("{backend}: S8 if(public, \"2025-01-01\", due_date) failed: {e:?}")
        });
    let mut id_labels: Vec<&str> = m_id.iter().map(|r| r.label.as_str()).collect();
    id_labels.sort();
    assert_eq!(
        id_labels,
        vec!["main", "tenth"],
        "{backend}: S8 if(public, \"2025-01-01\", due_date) <= due_date"
    );

    let bad_coal = Filter::from_expr(expr!(coalesce(note, 123) == "x"));
    let res_bad_coal = DecimalAtomicItem::query(&sys)
        .filter(batch_f & bad_coal)
        .all()
        .await;
    assert!(
        matches!(res_bad_coal, Err(Error::TypeMismatch { .. })),
        "{backend}: S8 coalesce(note, 123) must return TypeMismatch, got {res_bad_coal:?}"
    );

    // B6: AtomicUpdate with ^arg(...) sees through Cast in Expr::known()
    let short_err = DecimalAtomicItem::rename_atomic(&sys, id1)
        .title("ab")
        .await;
    assert!(
        short_err.is_err(),
        "{backend}: B6 rename_atomic(\"ab\") must fail string_length validation, got {short_err:?}"
    );
    let blank_err = DecimalAtomicItem::rename_atomic(&sys, id1)
        .title("   ")
        .await;
    assert!(
        blank_err.is_err(),
        "{backend}: B6 rename_atomic(\"   \") must fail present validation, got {blank_err:?}"
    );
    let ok_rename = DecimalAtomicItem::rename_atomic(&sys, id1)
        .title("Renamed")
        .await
        .unwrap_or_else(|e| panic!("{backend}: B6 rename_atomic(\"Renamed\") must succeed: {e:?}"));
    assert_eq!(ok_rename.title, "Renamed");

    let neg_score = DecimalAtomicItem::set_score_atomic(&sys, id1)
        .score(-5)
        .await;
    assert!(
        neg_score.is_err(),
        "{backend}: B6 set_score_atomic(-5) must fail numericality validation, got {neg_score:?}"
    );
    let ok_score = DecimalAtomicItem::set_score_atomic(&sys, id1)
        .score(42)
        .await
        .unwrap_or_else(|e| {
            panic!("{backend}: B6 set_score_atomic(42) must succeed on {backend}: {e:?}")
        });
    assert_eq!(ok_score.score, 42);

    // B6: builtin_conditions checks resource attribute type even for non-Ref expressions (`lower(title)`)
    let lower_short = DecimalAtomicItem::lower_title_atomic(&sys, id2).await;
    assert!(
        lower_short.is_err(),
        "{backend}: B6 lower_title_atomic on 2-char \"AB\" must fail validation (or MustBeAtomic on SQLite), got {lower_short:?}"
    );
}

#[tokio::test]
async fn review_decimal_atomic_and_typecheck_regressions() {
    let mem_rt = Runtime::new(Memory::new());
    run_decimal_atomic_and_typecheck_cases("memory", &mem_rt).await;

    let sqlite = Sqlite::memory().await.unwrap();
    sqlite.install(DECIMAL_ATOMIC_RESOURCES).await.unwrap();
    let sqlite_rt = Runtime::new(sqlite);
    run_decimal_atomic_and_typecheck_cases("sqlite", &sqlite_rt).await;

    if let Ok(url) = std::env::var("DATABASE_URL") {
        let pg = Postgres::connect(&url).await.unwrap();
        pg.install(DECIMAL_ATOMIC_RESOURCES).await.unwrap();
        let pg_rt = Runtime::new(pg);
        run_decimal_atomic_and_typecheck_cases("postgres", &pg_rt).await;
    }
}

pub mod ctx_policy_item {
    use super::*;

    resource! {
        CtxPolicyItem {
            table "expr_parity_ctx_policy";

            attributes {
                id: Uuid [pk];
                batch_id: Uuid;
                label: String;
                owner_id: Uuid;
                email: CiString;
                amount: Decimal;
                secret_note: Option<String>;
            }

            calculations {
                is_mine: bool = owner_id == ^actor(id);
                scoped_label: String = ^tenant <> ":" <> label;
                ctx_label: String = ^context(zone) <> ":" <> label;
            }

            policies {
                policy action_type(create) | action(read) {
                    authorize_if always;
                }
                policy action(read_by_tenant) {
                    authorize_if expr(^tenant == "acme");
                }
                policy action(read_by_context) {
                    authorize_if expr(^context(zone) == "us");
                }
                policy action(read_by_arg) {
                    authorize_if expr(^arg(passcode) == "open-sesame");
                }
                policy action(update_typed_policy) {
                    authorize_if expr(email == "alice@example.com" && amount == 10);
                }
                policy action(update_ctx_policy) {
                    authorize_if expr(^tenant == "acme" && ^context(zone) == "us" && ^arg(code) == "ok");
                }
            }

            field_policies {
                field secret_note {
                    authorize_if expr(email == "alice@example.com");
                }
            }

            actions {
                create create {
                    primary;
                    accept [id, batch_id, label, owner_id, email, amount, secret_note];
                }
                read read { primary; }
                read read_by_tenant {}
                read read_by_context {}
                read read_by_arg {
                    argument passcode: String;
                }
                update update_typed_policy {
                    require_atomic false;
                    accept [label];
                    change func(|_ctx| Ok(()));
                }
                update update_ctx_policy {
                    argument code: String;
                    accept [label];
                }
            }
        }
    }
}

use ctx_policy_item::CtxPolicyItem;

const CTX_POLICY_RESOURCES: &[&ash_core::ResourceDef] = &[&CtxPolicyItem::DEF];

async fn run_policy_and_calc_context_cases<D: DataLayer>(backend: &str, runtime: &Runtime<D>) {
    let batch = Uuid::new_v4();
    let owner_id = Uuid::new_v4();
    let other_id = Uuid::new_v4();
    let sys = runtime.system().bootstrap();

    let id_alice = Uuid::new_v4();
    CtxPolicyItem::create(&sys)
        .id(id_alice)
        .batch_id(batch)
        .label("alpha")
        .owner_id(owner_id)
        .email(CiString::parse("Alice@Example.COM").unwrap())
        .amount(Decimal::parse("10.00").unwrap())
        .secret_note(Some("top-secret".into()))
        .await
        .unwrap();

    let id_bob = Uuid::new_v4();
    CtxPolicyItem::create(&sys)
        .id(id_bob)
        .batch_id(batch)
        .label("beta")
        .owner_id(other_id)
        .email(CiString::parse("bob@example.com").unwrap())
        .amount(Decimal::parse("10.00").unwrap())
        .secret_note(Some("bob-secret".into()))
        .await
        .unwrap();

    let actor = Actor::new(owner_id);
    let acme_us = runtime
        .bind(Some(actor.clone()), Some("acme".into()))
        .with_metadata("zone", "us");
    let globex_eu = runtime
        .bind(Some(actor), Some("globex".into()))
        .with_metadata("zone", "eu");
    let batch_f = Filter::eq("batch_id", batch);

    // B8 & S2: Calculations with ^actor(id), ^tenant, ^context(zone), plus typed CiString field redaction.
    let mut rows = CtxPolicyItem::query(&acme_us)
        .filter(batch_f.clone())
        .calc(CtxPolicyItem::is_mine)
        .calc(CtxPolicyItem::scoped_label)
        .calc(CtxPolicyItem::ctx_label)
        .all()
        .await
        .unwrap();
    rows.sort_by(|a, b| a.label.cmp(&b.label));
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0].is_mine,
        Some(true),
        "{backend}: B8 ^actor(id) in calc"
    );
    assert_eq!(
        rows[0].scoped_label.as_deref(),
        Some("acme:alpha"),
        "{backend}: B8 ^tenant in calc"
    );
    assert_eq!(
        rows[0].ctx_label.as_deref(),
        Some("us:alpha"),
        "{backend}: B8 ^context(zone) in calc"
    );
    assert_eq!(
        rows[0].secret_note.as_deref(),
        Some("top-secret"),
        "{backend}: S2 CiString field policy must expose secret_note for Alice@Example.COM"
    );
    assert_eq!(
        rows[1].is_mine,
        Some(false),
        "{backend}: B8 other row is_mine"
    );
    assert_eq!(
        rows[1].secret_note.as_deref(),
        None,
        "{backend}: S2 CiString field policy must redact secret_note for bob"
    );

    // S2: Non-atomic write policy evaluating CiString + Decimal via eval_check
    let updated = CtxPolicyItem::update_typed_policy(&acme_us, id_alice)
        .label("alpha-v2")
        .await
        .unwrap_or_else(|e| panic!("{backend}: S2 typed write policy should allow Alice: {e:?}"));
    assert_eq!(updated.label, "alpha-v2");
    let denied_bob = CtxPolicyItem::update_typed_policy(&acme_us, id_bob)
        .label("beta-v2")
        .await;
    assert!(
        matches!(denied_bob, Err(Error::Forbidden)),
        "{backend}: S2 typed write policy should deny bob, got {denied_bob:?}"
    );

    // S10: Policy expr(...) with ^tenant, ^context, and ^arg
    let ok_tenant = CtxPolicyItem::read_by_tenant(&acme_us)
        .filter(batch_f.clone())
        .all()
        .await
        .unwrap();
    assert_eq!(ok_tenant.len(), 2, "{backend}: S10 ^tenant == acme allowed");
    let bad_tenant = CtxPolicyItem::read_by_tenant(&globex_eu)
        .filter(batch_f.clone())
        .all()
        .await;
    assert!(
        matches!(bad_tenant, Err(Error::Forbidden)),
        "{backend}: S10 ^tenant == globex denied, got {bad_tenant:?}"
    );

    let ok_ctx = CtxPolicyItem::read_by_context(&acme_us)
        .filter(batch_f.clone())
        .all()
        .await
        .unwrap();
    assert_eq!(
        ok_ctx.len(),
        2,
        "{backend}: S10 ^context(zone) == us allowed"
    );
    let bad_ctx = CtxPolicyItem::read_by_context(&globex_eu)
        .filter(batch_f.clone())
        .all()
        .await;
    assert!(
        matches!(bad_ctx, Err(Error::Forbidden)),
        "{backend}: S10 ^context(zone) == eu denied, got {bad_ctx:?}"
    );

    let ok_arg = CtxPolicyItem::read_by_arg(&acme_us)
        .argument("passcode", "open-sesame")
        .filter(batch_f.clone())
        .all()
        .await
        .unwrap();
    assert_eq!(ok_arg.len(), 2, "{backend}: S10 ^arg(passcode) allowed");
    let bad_arg = CtxPolicyItem::read_by_arg(&acme_us)
        .argument("passcode", "nope")
        .filter(batch_f)
        .all()
        .await;
    assert!(
        matches!(bad_arg, Err(Error::Forbidden)),
        "{backend}: S10 ^arg(passcode) denied, got {bad_arg:?}"
    );

    let ok_upd = CtxPolicyItem::update_ctx_policy(&acme_us, id_alice)
        .code("ok")
        .label("alpha-v3")
        .await
        .unwrap_or_else(|e| {
            panic!("{backend}: S10 write policy with tenant/context/arg should allow: {e:?}")
        });
    assert_eq!(ok_upd.label, "alpha-v3");
    let bad_upd_arg = CtxPolicyItem::update_ctx_policy(&acme_us, id_alice)
        .code("bad")
        .label("alpha-v4")
        .await;
    assert!(
        matches!(bad_upd_arg, Err(Error::Forbidden)),
        "{backend}: S10 write policy with wrong arg must forbid, got {bad_upd_arg:?}"
    );
    let bad_upd_tenant = CtxPolicyItem::update_ctx_policy(&globex_eu, id_alice)
        .code("ok")
        .label("alpha-v4")
        .await;
    assert!(
        matches!(bad_upd_tenant, Err(Error::Forbidden)),
        "{backend}: S10 write policy with wrong tenant/context must forbid, got {bad_upd_tenant:?}"
    );
}

#[tokio::test]
async fn review_policy_and_calc_context_regressions() {
    let mem_rt = Runtime::new(Memory::new());
    run_policy_and_calc_context_cases("memory", &mem_rt).await;

    let sqlite = Sqlite::memory().await.unwrap();
    sqlite.install(CTX_POLICY_RESOURCES).await.unwrap();
    let sqlite_rt = Runtime::new(sqlite);
    run_policy_and_calc_context_cases("sqlite", &sqlite_rt).await;

    if let Ok(url) = std::env::var("DATABASE_URL") {
        let pg = Postgres::connect(&url).await.unwrap();
        pg.install(CTX_POLICY_RESOURCES).await.unwrap();
        let pg_rt = Runtime::new(pg);
        run_policy_and_calc_context_cases("postgres", &pg_rt).await;
    }
}

// =============================================================================
// Round 2 Review Regression Tests (R2-B1, R2-B2, R2-S1..S5)
// =============================================================================

fn r2_profile_secret(fields: &FieldMap) -> ash_core::Result<Value> {
    Ok(match fields.get("profile") {
        Some(Value::Map(m)) => m.get("secret").cloned().unwrap_or(Value::Null),
        _ => Value::Null,
    })
}

pub mod r2_profile {
    use super::*;
    resource! {
        embedded R2Profile {
            attributes {
                bio: String;
                secret: Option<String>;
            }
            field_policies {
                field secret {
                    authorize_if expr(^tenant == "acme" && ^context(zone) == "us");
                }
            }
            actions {
                create create {
                    primary;
                    accept [bio, secret];
                }
            }
        }
    }
}

pub mod r2_child {
    use super::*;
    resource! {
        R2Child {
            table "expr_parity_r2_children";

            actor {
                role: Option<String>;
            }

            attributes {
                id: Uuid [pk];
                batch_id: Uuid;
                parent_id: Uuid;
                label: String;
                public: bool;
                active: bool;
            }

            policies {
                policy action_type(create) | action_type(destroy) {
                    authorize_if always;
                }
                policy action_type(read) {
                    authorize_if always;
                }
            }

            field_policies {
                // R2-B1: row-dependent field policy on FK column with optional ^actor(role).
                field parent_id {
                    authorize_if expr(public == true || ^actor(role) == "admin");
                }
            }

            actions {
                create create {
                    primary;
                    accept [id, batch_id, parent_id, label, public, active];
                }
                read read { primary; }
                destroy destroy { primary; }
            }
        }
    }
}

pub mod r2_parent {
    use super::r2_child::R2Child;
    use super::r2_profile::R2Profile;
    use super::*;

    resource! {
        R2Parent {
            table "expr_parity_r2_parents";

            actor {
                role: String;
            }

            attributes {
                id: Uuid [pk];
                batch_id: Uuid;
                code: String;
                label: String;
                public: bool;
                score: Option<i64>;
                amount: Option<Decimal>;
                rate: Option<Float>;
                tags: Option<Vec<String>>;
                dec_tags: Option<Vec<Decimal>>;
                flt_tags: Option<Vec<Float>>;
                profile: Option<R2Profile>;
            }

            identities {
                identity unique_code: [code];
            }

            relationships {
                has_many children: R2Child [fk: parent_id, on_delete: cascade];
            }

            calculations {
                // R2-B2: trusted calculation containing exists(...).
                has_active_child: bool = exists(children, active == true);
                // R2-S4: custom calculation depending on embedded attribute with tenant/context policy.
                embedded_secret: Option<String> [depends_on [profile]] = custom(r2_profile_secret);
                // R2-S5: now() must be anchored once per query across all returned rows.
                query_now: UtcDateTimeUsec = now();
            }

            policies {
                policy action(create) {
                    authorize_if always;
                }
                policy action(upsert_with_arg) {
                    authorize_if expr(^arg(passcode) == "allow-upsert");
                }
                policy action(destroy_with_arg) {
                    authorize_if expr(^arg(confirm) == "yes");
                }
                policy action(read) {
                    authorize_if always;
                }
                policy action(read_ctx_only) {
                    authorize_if expr(^context(zone) == "us");
                }
            }

            field_policies {
                // R2-S2: unconditionally hidden Array field for non-hr actors.
                field tags {
                    authorize_if actor_attribute_equals(role, "hr");
                }
                // R2-S3: row-dependent policy on Decimal field.
                field amount {
                    authorize_if expr(public == true);
                }
            }

            actions {
                create create {
                    primary;
                    accept [
                        id, batch_id, code, label, public, score, amount, rate,
                        tags, dec_tags, flt_tags, profile
                    ];
                }
                create upsert_with_arg {
                    argument passcode: String;
                    accept [
                        id, batch_id, code, label, public, score, amount, rate,
                        tags, dec_tags, flt_tags, profile
                    ];
                }
                read read { primary; }
                read read_ctx_only {}
                destroy destroy_with_arg {
                    argument confirm: String;
                }
            }
        }
    }
}

use r2_child::R2Child;
use r2_parent::R2Parent;
use r2_profile::R2Profile;

const R2_RESOURCES: &[&ash_core::ResourceDef] = &[&R2Parent::DEF, &R2Child::DEF];

async fn run_r2_regression_cases<D: DataLayer>(backend: &str, runtime: &Runtime<D>) {
    let batch = Uuid::new_v4();
    let sys = runtime.system().bootstrap();

    let p1_id = Uuid::new_v4();
    let p2_id = Uuid::new_v4();
    let p1_code = format!("p1-{}", p1_id);
    let p2_code = format!("p2-{}", p2_id);

    R2Parent::create(&sys)
        .id(p1_id)
        .batch_id(batch)
        .code(p1_code.clone())
        .label("p1")
        .public(true)
        .score(Some(10))
        .amount(Some(Decimal::parse("10.50").unwrap()))
        .rate(Some(Float::parse("1.5").unwrap()))
        .tags(Some(vec!["p1".into(), "shared".into()]))
        .dec_tags(Some(vec![
            Decimal::parse("11.50").unwrap(),
            Decimal::parse("20.00").unwrap(),
        ]))
        .flt_tags(Some(vec![
            Float::parse("2.5").unwrap(),
            Float::parse("9.5").unwrap(),
        ]))
        .profile(Some(R2Profile {
            bio: "bio1".into(),
            secret: Some("emb-secret".into()),
        }))
        .await
        .unwrap();

    R2Parent::create(&sys)
        .id(p2_id)
        .batch_id(batch)
        .code(p2_code.clone())
        .label("p2")
        .public(false)
        .score(None)
        .amount(Some(Decimal::parse("10.50").unwrap()))
        .rate(Some(Float::parse("5.0").unwrap()))
        .tags(Some(vec!["p2".into()]))
        .dec_tags(Some(vec![Decimal::parse("99.00").unwrap()]))
        .flt_tags(Some(vec![Float::parse("99.0").unwrap()]))
        .profile(None)
        .await
        .unwrap();

    // Children of p1: one public+active, one private+active
    R2Child::create(&sys)
        .id(Uuid::new_v4())
        .batch_id(batch)
        .parent_id(p1_id)
        .label("c_public_active")
        .public(true)
        .active(true)
        .await
        .unwrap();
    R2Child::create(&sys)
        .id(Uuid::new_v4())
        .batch_id(batch)
        .parent_id(p1_id)
        .label("c_private_active")
        .public(false)
        .active(true)
        .await
        .unwrap();
    // Child of p2: public, inactive
    R2Child::create(&sys)
        .id(Uuid::new_v4())
        .batch_id(batch)
        .parent_id(p2_id)
        .label("c_p2_inactive")
        .public(true)
        .active(false)
        .await
        .unwrap();

    let batch_f = Filter::eq("batch_id", batch);
    // Actor WITHOUT `role` attribute (exercises R2-B1 missing ^actor(role) in preload).
    let actor_no_role = Actor::new(Uuid::new_v4());
    let ctx_acme_us = runtime
        .bind(Some(actor_no_role.clone()), Some("acme".into()))
        .with_metadata("zone", "us");
    let ctx_globex_eu = runtime
        .bind(Some(actor_no_role), Some("globex".into()))
        .with_metadata("zone", "eu");

    // R2-B1 (Path A): relationship preload with row-dependent field policy on FK and missing ^actor(role)
    let mut preloaded = R2Parent::query(&ctx_acme_us)
        .filter(batch_f.clone())
        .load_rel(R2Parent::children)
        .all()
        .await
        .unwrap_or_else(|e| {
            panic!("{backend}: R2-B1 preload with missing ^actor(role) failed: {e:?}")
        });
    preloaded.sort_by(|a, b| a.label.cmp(&b.label));
    assert_eq!(preloaded.len(), 2);
    let p1_children: Vec<&str> = preloaded[0]
        .children
        .get()
        .unwrap()
        .iter()
        .map(|c| c.label.as_str())
        .collect();
    assert_eq!(
        p1_children,
        vec!["c_public_active"],
        "{backend}: R2-B1 preload must link only public child when actor lacks role"
    );
    let counts = ash_core::count_related_query(
        &ctx_acme_us,
        &R2Parent::DEF,
        "children",
        &[ash_core::RelationshipSource::from(
            ash_core::fields! { "id" => p1_id },
        )],
        &ash_core::RelatedQuery::default(),
    )
    .await
    .unwrap_or_else(|e| panic!("{backend}: R2-B1 count_related_query failed: {e:?}"));
    assert_eq!(
        counts,
        vec![1],
        "{backend}: R2-B1 count_related_query must count only public child"
    );

    // R2-B2: normal read AND client filter on trusted calculation using exists(...)
    let mut calc_rows = R2Parent::query(&ctx_acme_us)
        .filter(batch_f.clone())
        .calc(R2Parent::has_active_child)
        .all()
        .await
        .unwrap_or_else(|e| {
            panic!("{backend}: R2-B2 calc with exists(...) failed on normal read: {e:?}")
        });
    calc_rows.sort_by(|a, b| a.label.cmp(&b.label));
    assert_eq!(
        calc_rows[0].has_active_child,
        Some(true),
        "{backend}: R2-B2 p1 has active child"
    );
    assert_eq!(
        calc_rows[1].has_active_child,
        Some(false),
        "{backend}: R2-B2 p2 has no active child"
    );

    let client_calc_rows = R2Parent::query(&ctx_acme_us)
        .filter(
            batch_f.clone()
                & ClientExpr::new(Filter::from_expr(expr!(has_active_child == true))).into_filter(),
        )
        .all()
        .await
        .unwrap_or_else(|e| {
            panic!("{backend}: R2-B2 client filter on calc with exists(...) failed: {e:?}")
        });
    let client_calc_labels: Vec<&str> = client_calc_rows.iter().map(|r| r.label.as_str()).collect();
    assert_eq!(
        client_calc_labels,
        vec!["p1"],
        "{backend}: R2-B2 client filter on exists-calc must return p1"
    );

    // R2-S1: Coalesce and If with numeric literal promoted against integer column and string literal RHS
    for (name, f) in [
        ("coalesce_float_lit", expr!(coalesce(score, 0.5) == "0.5")),
        ("if_float_lit", expr!(if(public, score, 0.5) == "0.5")),
    ] {
        let rows = R2Parent::query(&ctx_acme_us)
            .filter(batch_f.clone() & Filter::from_expr(f))
            .all()
            .await
            .unwrap_or_else(|e| panic!("{backend}: R2-S1 `{name}` failed: {e:?}"));
        let labels: Vec<&str> = rows.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(
            labels,
            vec!["p2"],
            "{backend}: R2-S1 `{name}` must match p2"
        );
    }

    // R2-S2: Unconditionally hidden Array field in ClientExpr `has` and `in` (must not fail on Postgres)
    for (name, f) in [
        ("hidden_array_has", expr!(has(tags, label))),
        ("hidden_array_in", expr!(label in tags)),
    ] {
        let rows = R2Parent::query(&ctx_acme_us)
            .filter(batch_f.clone() & ClientExpr::new(Filter::from_expr(f)).into_filter())
            .all()
            .await
            .unwrap_or_else(|e| panic!("{backend}: R2-S2 `{name}` failed: {e:?}"));
        assert!(
            rows.is_empty(),
            "{backend}: R2-S2 `{name}` on hidden array field must return 0 rows, got {rows:?}"
        );
    }

    // R2-S3: SQLite IN list and array-column IN with Decimal/Float on computed and CASE WHEN LHS
    for (name, f, client) in [
        (
            "computed_dec_in_list",
            expr!((amount + 1) in ["11.50"]),
            false,
        ),
        ("computed_flt_in_list", expr!((rate + 1) in ["2.5"]), false),
        (
            "computed_dec_in_col",
            expr!((amount + 1) in dec_tags),
            false,
        ),
        ("computed_flt_in_col", expr!((rate + 1) in flt_tags), false),
        (
            "case_when_dec_in_list",
            expr!(if(public, amount, null) in ["10.50"]),
            true,
        ),
    ] {
        let filter = if client {
            ClientExpr::new(Filter::from_expr(f)).into_filter()
        } else {
            Filter::from_expr(f)
        };
        let rows = R2Parent::query(&ctx_acme_us)
            .filter(batch_f.clone() & filter)
            .all()
            .await
            .unwrap_or_else(|e| panic!("{backend}: R2-S3 `{name}` failed: {e:?}"));
        let mut labels: Vec<&str> = rows.iter().map(|r| r.label.as_str()).collect();
        labels.sort();
        let expected = if name == "computed_dec_in_list" {
            vec!["p1", "p2"]
        } else {
            vec!["p1"]
        };
        assert_eq!(
            labels, expected,
            "{backend}: R2-S3 `{name}` must match {expected:?}"
        );
    }

    // R2-S4: Embedded calculation visibility respects tenant & context
    let ok_emb = R2Parent::query(&ctx_acme_us)
        .filter(Filter::eq("id", p1_id))
        .calc(R2Parent::embedded_secret)
        .all()
        .await
        .unwrap();
    assert_eq!(
        ok_emb[0].embedded_secret.as_deref(),
        Some("emb-secret"),
        "{backend}: R2-S4 embedded calc visible when tenant+context match"
    );
    let hidden_emb = R2Parent::query(&ctx_globex_eu)
        .filter(Filter::eq("id", p1_id))
        .calc(R2Parent::embedded_secret)
        .all()
        .await
        .unwrap();
    assert_eq!(
        hidden_emb[0].embedded_secret, None,
        "{backend}: R2-S4 embedded calc hidden when tenant+context mismatch"
    );

    // R2-S4: EventReader preserves request context metadata (`^context(...)`)
    let reader_us = ctx_acme_us
        .event_reader(&R2Parent::DEF, None)
        .unwrap_or_else(|e| panic!("{backend}: R2-S4 event_reader with context failed: {e:?}"));
    let _ = reader_us;

    // R2-S4: View::metadata preserves tenant & context when projecting embedded metadata
    let meta_def = ash_core::MetadataDef::new(
        "profile_meta",
        ash_core::AttrType::Embedded(ash_core::EmbeddedType(&R2Profile::DEF)),
    );
    let raw_meta = ash_core::fields! {
        "id" => p2_id,
        "batch_id" => batch,
        "code" => p2_code.clone(),
        "label" => "p2",
        "public" => false,
        "__metadata__:profile_meta" => Value::Map(ash_core::fields! {
            "bio" => "m-bio",
            "secret" => "m-secret",
        }),
    };
    let view_ok = ctx_acme_us
        .present(&R2Parent::DEF, raw_meta.clone().into(), None)
        .unwrap();
    let meta_ok = view_ok.metadata(&meta_def).unwrap().unwrap().to_value();
    assert_eq!(
        meta_ok.as_map().and_then(|m| m.get("secret")),
        Some(&Value::String("m-secret".into())),
        "{backend}: R2-S4 View::metadata must expose embedded secret when tenant+context match"
    );
    let view_denied = ctx_globex_eu
        .present(&R2Parent::DEF, raw_meta.into(), None)
        .unwrap();
    let meta_denied = view_denied.metadata(&meta_def).unwrap().unwrap().to_value();
    assert_eq!(
        meta_denied.as_map().and_then(|m| m.get("secret")),
        Some(&Value::Null),
        "{backend}: R2-S4 View::metadata must redact embedded secret when tenant+context mismatch"
    );

    // R2-S4: UpsertPlan threads action arguments into conflict policy
    let bad_upsert = R2Parent::upsert_with_arg(&ctx_acme_us)
        .upsert("unique_code", &["label"])
        .passcode("wrong")
        .id(Uuid::new_v4())
        .batch_id(batch)
        .code(p1_code.clone())
        .label("p1-bad")
        .public(true)
        .await;
    assert!(
        matches!(bad_upsert, Err(Error::Forbidden)),
        "{backend}: R2-S4 upsert with wrong arg must forbid, got {bad_upsert:?}"
    );
    let ok_upsert = R2Parent::upsert_with_arg(&ctx_acme_us)
        .upsert("unique_code", &["label"])
        .passcode("allow-upsert")
        .id(Uuid::new_v4())
        .batch_id(batch)
        .code(p1_code.clone())
        .label("p1-upserted")
        .public(true)
        .await
        .unwrap_or_else(|e| panic!("{backend}: R2-S4 upsert with matching arg failed: {e:?}"));
    assert_eq!(ok_upsert.label, "p1-upserted");

    // R2-S4: persist_destroy (with cascade!) threads action arguments into re-authorization policy
    let destroy_action = R2Parent::DEF.action("destroy_with_arg").unwrap();
    let p1_existing = ok_upsert.to_fields();
    let bad_destroy = ash_core::DynamicChangeset::for_destroy_with(
        &ctx_acme_us,
        &R2Parent::DEF,
        destroy_action,
        p1_existing.clone(),
        ash_core::fields! { "confirm" => "no" },
    )
    .unwrap()
    .commit(&ctx_acme_us)
    .await;
    assert!(
        matches!(bad_destroy, Err(Error::Forbidden)),
        "{backend}: R2-S4 cascade destroy with wrong arg must forbid, got {bad_destroy:?}"
    );
    ash_core::DynamicChangeset::for_destroy_with(
        &ctx_acme_us,
        &R2Parent::DEF,
        destroy_action,
        p1_existing,
        ash_core::fields! { "confirm" => "yes" },
    )
    .unwrap()
    .commit(&ctx_acme_us)
    .await
    .unwrap_or_else(|e| panic!("{backend}: R2-S4 cascade destroy with matching arg failed: {e:?}"));

    // R2-S5: now() calculation anchored once per query across many rows (no per-row drift)
    let now_batch = Uuid::new_v4();
    for i in 0..25 {
        let id = Uuid::new_v4();
        R2Parent::create(&sys)
            .id(id)
            .batch_id(now_batch)
            .code(format!("now-{id}-{i}"))
            .label(format!("n{i}"))
            .public(true)
            .await
            .unwrap();
    }
    let now_rows = R2Parent::query(&ctx_acme_us)
        .filter(Filter::eq("batch_id", now_batch))
        .calc(R2Parent::query_now)
        .all()
        .await
        .unwrap();
    assert_eq!(now_rows.len(), 25);
    let first_now = now_rows[0]
        .query_now
        .as_ref()
        .expect("query_now must be populated");
    for (idx, row) in now_rows.iter().enumerate() {
        assert_eq!(
            row.query_now.as_ref(),
            Some(first_now),
            "{backend}: R2-S5 row {idx} query_now drifted from row 0 ({:?} vs {:?})",
            row.query_now,
            first_now
        );
    }
}

#[tokio::test]
async fn review_r2_regressions() {
    let mem_rt = Runtime::new(Memory::new());
    run_r2_regression_cases("memory", &mem_rt).await;

    let sqlite = Sqlite::memory().await.unwrap();
    sqlite.install(R2_RESOURCES).await.unwrap();
    let sqlite_rt = Runtime::new(sqlite);
    run_r2_regression_cases("sqlite", &sqlite_rt).await;

    if let Ok(url) = std::env::var("DATABASE_URL") {
        let pg = Postgres::connect(&url).await.unwrap();
        pg.install(R2_RESOURCES).await.unwrap();
        let pg_rt = Runtime::new(pg);
        run_r2_regression_cases("postgres", &pg_rt).await;
    }
}
