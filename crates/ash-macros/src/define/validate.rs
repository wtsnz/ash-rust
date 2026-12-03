use crate::ast_helpers::{
    find_closest_match, is_bool, is_integer, is_string, is_uuid, option_inner, unknown_ident_error,
};
use crate::define::ast::{
    ActionKind, ArgumentSpec, BinaryOpSpec, BuiltinFnSpec, CalculationBodySpec, ExprSpec,
    PolicyCheckExpr, PolicyEffectSpec, PolicyWhenSpec, RelType, ResourceDefinition, ValidationSpec,
};
use quote::{quote, quote_spanned};
use std::collections::HashSet;
use syn::{Error, Ident, Type};

fn ident_refs(names: &[String]) -> Vec<&str> {
    names.iter().map(String::as_str).collect()
}

fn unknown_field(ident: &Ident, names: &[String], kind: &str) -> Error {
    unknown_ident_error(ident, &ident_refs(names), kind)
}

fn slot_hint(expected: &str, actual: &str) -> &'static str {
    match (expected, actual) {
        ("attribute", "relationship") => {
            " `accept` and `change set` take persisted attributes; use `change manage(...)` for related records."
        }
        ("attribute", "calculation") | ("attribute", "aggregate") => {
            " calculations and aggregates are computed, not written."
        }
        ("relationship", "attribute") => {
            " use the relationship name (`has_many comments`), not a foreign-key attribute."
        }
        ("action", _) => " `policy action(...)` takes an action name from this resource.",
        _ => "",
    }
}

struct SlotNames {
    attrs: Vec<String>,
    rels: Vec<String>,
    calcs: Vec<String>,
    aggs: Vec<String>,
    actions: Vec<String>,
}

fn slot_names(def: &ResourceDefinition) -> SlotNames {
    SlotNames {
        attrs: def.attributes.iter().map(|a| a.ident.to_string()).collect(),
        rels: def
            .relationships
            .iter()
            .map(|r| r.ident.to_string())
            .collect(),
        calcs: def
            .calculations
            .iter()
            .map(|c| c.ident.to_string())
            .collect(),
        aggs: def.aggregates.iter().map(|a| a.ident.to_string()).collect(),
        actions: def.actions.iter().map(|a| a.name.to_string()).collect(),
    }
}

fn slot_error(ident: &Ident, expected: &str, candidates: &[String], names: &SlotNames) -> Error {
    let SlotNames {
        attrs,
        rels,
        calcs,
        aggs,
        actions,
    } = names;
    let name = ident.to_string();
    let actual = if attrs.iter().any(|n| n == &name) {
        Some("attribute")
    } else if rels.iter().any(|n| n == &name) {
        Some("relationship")
    } else if calcs.iter().any(|n| n == &name) {
        Some("calculation")
    } else if aggs.iter().any(|n| n == &name) {
        Some("aggregate")
    } else if actions.iter().any(|n| n == &name) {
        Some("action")
    } else {
        None
    };
    if let Some(actual) = actual
        && actual != expected
    {
        return Error::new_spanned(
            ident,
            format!(
                "`{name}` is a {actual}, not an {expected}.{}",
                slot_hint(expected, actual)
            ),
        );
    }
    unknown_field(ident, candidates, expected)
}

fn collect_expr_local_fields<'a>(expr: &'a ExprSpec, out: &mut Vec<&'a Ident>) {
    match expr {
        ExprSpec::Ref { path, field } if path.is_empty() => out.push(field),
        ExprSpec::Unary { expr, .. } | ExprSpec::Cast { expr, .. } => {
            collect_expr_local_fields(expr, out);
        }
        ExprSpec::Binary { left, right, .. } => {
            collect_expr_local_fields(left, out);
            collect_expr_local_fields(right, out);
        }
        ExprSpec::And(parts, _) | ExprSpec::Or(parts, _) | ExprSpec::Call { args: parts, .. } => {
            for part in parts {
                collect_expr_local_fields(part, out);
            }
        }
        ExprSpec::If {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            collect_expr_local_fields(cond, out);
            collect_expr_local_fields(then_expr, out);
            collect_expr_local_fields(else_expr, out);
        }
        ExprSpec::Array(items, _) => {
            for item in items {
                collect_expr_local_fields(item, out);
            }
        }
        _ => {}
    }
}

fn validate_no_literal_null_eq(expr: &ExprSpec, errors: &mut Vec<Error>) {
    match expr {
        ExprSpec::Binary {
            op: BinaryOpSpec::Eq | BinaryOpSpec::Ne,
            left,
            right,
            span,
        } => {
            if matches!(left.as_ref(), ExprSpec::Null(_))
                || matches!(right.as_ref(), ExprSpec::Null(_))
            {
                errors.push(Error::new(
                    *span,
                    "cannot compare with literal null using `==` or `!=`; use `is_nil(...)` instead",
                ));
            }
            validate_no_literal_null_eq(left, errors);
            validate_no_literal_null_eq(right, errors);
        }
        ExprSpec::Binary { left, right, .. } => {
            validate_no_literal_null_eq(left, errors);
            validate_no_literal_null_eq(right, errors);
        }
        ExprSpec::Unary { expr, .. }
        | ExprSpec::Cast { expr, .. }
        | ExprSpec::Parent { expr, .. } => {
            validate_no_literal_null_eq(expr, errors);
        }
        ExprSpec::And(parts, _) | ExprSpec::Or(parts, _) | ExprSpec::Call { args: parts, .. } => {
            for part in parts {
                validate_no_literal_null_eq(part, errors);
            }
        }
        ExprSpec::If {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            validate_no_literal_null_eq(cond, errors);
            validate_no_literal_null_eq(then_expr, errors);
            validate_no_literal_null_eq(else_expr, errors);
        }
        ExprSpec::Exists { predicate, .. } => validate_no_literal_null_eq(predicate, errors),
        _ => {}
    }
}

fn collect_expr_actor_attrs<'a>(expr: &'a ExprSpec, out: &mut Vec<&'a Ident>) {
    match expr {
        ExprSpec::Actor(path, _) => {
            if let Some(first) = path.first()
                && first != "id"
            {
                out.push(first);
            }
        }
        ExprSpec::Unary { expr, .. }
        | ExprSpec::Cast { expr, .. }
        | ExprSpec::Parent { expr, .. } => collect_expr_actor_attrs(expr, out),
        ExprSpec::Binary { left, right, .. } => {
            collect_expr_actor_attrs(left, out);
            collect_expr_actor_attrs(right, out);
        }
        ExprSpec::And(parts, _) | ExprSpec::Or(parts, _) | ExprSpec::Call { args: parts, .. } => {
            for part in parts {
                collect_expr_actor_attrs(part, out);
            }
        }
        ExprSpec::If {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            collect_expr_actor_attrs(cond, out);
            collect_expr_actor_attrs(then_expr, out);
            collect_expr_actor_attrs(else_expr, out);
        }
        ExprSpec::Exists { predicate, .. } => collect_expr_actor_attrs(predicate, out),
        _ => {}
    }
}

fn attr_and_rel_names(def: &ResourceDefinition) -> Vec<String> {
    let mut names: Vec<String> = def.attributes.iter().map(|a| a.ident.to_string()).collect();
    names.extend(def.relationships.iter().map(|r| r.ident.to_string()));
    names
}

fn type_label(ty: &Type) -> String {
    quote!(#ty).to_string().replace(' ', "")
}

fn is_string_type(ty: &Type) -> bool {
    is_string(ty) || option_inner(ty).is_some_and(is_string)
}

/// Integers, floats and decimals, as Ash's numericality accepts.
fn is_numeric_type(ty: &Type) -> bool {
    let number = |ty: &Type| {
        is_integer(ty)
            || matches!(
                ty,
                Type::Path(path) if path.path.segments.last().is_some_and(|segment| {
                    matches!(segment.ident.to_string().as_str(), "f64" | "f32" | "Float" | "Decimal")
                })
            )
    };
    number(ty) || option_inner(ty).is_some_and(number)
}

fn check_unique_idents<'a>(
    idents: impl IntoIterator<Item = &'a Ident>,
    kind: &str,
    errors: &mut Vec<Error>,
) {
    let mut seen = HashSet::new();
    for ident in idents {
        let name = ident.to_string();
        if !seen.insert(name.clone()) {
            errors.push(Error::new_spanned(
                ident,
                format!("duplicate {kind} `{name}`"),
            ));
        }
    }
}

fn check_name_collisions(def: &ResourceDefinition, errors: &mut Vec<Error>) {
    check_unique_idents(def.attributes.iter().map(|a| &a.ident), "attribute", errors);
    check_unique_idents(def.actions.iter().map(|a| &a.name), "action", errors);
    check_unique_idents(def.identities.iter().map(|i| &i.name), "identity", errors);

    let attr_names: HashSet<String> = def.attributes.iter().map(|a| a.ident.to_string()).collect();
    for rel in &def.relationships {
        let name = rel.ident.to_string();
        if attr_names.contains(&name) {
            errors.push(Error::new_spanned(
                &rel.ident,
                format!("name collision: `{name}` is both an attribute and a relationship"),
            ));
        }
    }
    // An identity names a constant on the resource, as an attribute does.
    for identity in &def.identities {
        let name = identity.name.to_string();
        if attr_names.contains(&name) {
            errors.push(Error::new_spanned(
                &identity.name,
                format!(
                    "name collision: `{name}` is both an attribute and an identity; name the \
                     identity for what it keeps unique, such as `unique_{name}`"
                ),
            ));
        }
    }
}

fn validate_policy_check(
    check: &PolicyCheckExpr,
    field_names: &[String],
    actor: Option<&crate::define::ast::ActorSpec>,
    errors: &mut Vec<Error>,
) {
    match check {
        PolicyCheckExpr::RelatesToActor(field) => {
            if !field_names.iter().any(|n| n == &field.to_string()) {
                errors.push(unknown_field(field, field_names, "field"));
            }
        }
        PolicyCheckExpr::Expr(expr) => {
            validate_no_literal_null_eq(expr, errors);
            let mut fields = Vec::new();
            collect_expr_local_fields(expr, &mut fields);
            for field in fields {
                if !field_names.iter().any(|n| n == &field.to_string()) {
                    errors.push(unknown_field(field, field_names, "field"));
                }
            }
            if let Some(spec) = actor {
                let mut actor_attrs = Vec::new();
                collect_expr_actor_attrs(expr, &mut actor_attrs);
                let names: Vec<String> = spec.fields.iter().map(|f| f.name.to_string()).collect();
                for attr in actor_attrs {
                    if spec.fields.iter().all(|f| f.name != *attr) {
                        errors.push(unknown_ident_error(attr, &ident_refs(&names), "actor field"));
                    }
                }
            }
        }
        PolicyCheckExpr::ActorAttributeEquals { attr, .. } => match actor {
            None => errors.push(Error::new_spanned(
                attr,
                format!(
                    "declare `actor {{ {attr}: Type; }}` to type-check actor attributes used in `actor_eq`"
                ),
            )),
            Some(spec) => {
                if spec.fields.iter().all(|f| f.name != *attr) {
                    let names: Vec<String> = spec.fields.iter().map(|f| f.name.to_string()).collect();
                    errors.push(unknown_ident_error(attr, &ident_refs(&names), "actor field"));
                }
            }
        },
        PolicyCheckExpr::And(parts) | PolicyCheckExpr::Or(parts) => {
            for part in parts {
                validate_policy_check(part, field_names, actor, errors);
            }
        }
        PolicyCheckExpr::Always | PolicyCheckExpr::ActorPresent => {}
    }
}

fn validate_policy_effect(
    effect: &PolicyEffectSpec,
    field_names: &[String],
    actor: Option<&crate::define::ast::ActorSpec>,
    errors: &mut Vec<Error>,
) {
    let check = match effect {
        PolicyEffectSpec::AuthorizeIf(c)
        | PolicyEffectSpec::AuthorizeUnless(c)
        | PolicyEffectSpec::ForbidIf(c)
        | PolicyEffectSpec::ForbidUnless(c) => c,
    };
    validate_policy_check(check, field_names, actor, errors);
}

fn calc_operand_ty<'a>(
    name: &Ident,
    def: &'a ResourceDefinition,
    args: &'a [ArgumentSpec],
) -> Option<&'a Type> {
    args.iter()
        .find(|a| a.name == *name)
        .map(|a| &a.ty)
        .or_else(|| {
            def.attributes
                .iter()
                .find(|a| a.ident == *name)
                .map(|a| &a.ty)
        })
}

fn require_stringy_calc_field(
    field: &Ident,
    op: &str,
    def: &ResourceDefinition,
    args: &[ArgumentSpec],
    errors: &mut Vec<Error>,
) {
    if let Some(ty) = calc_operand_ty(field, def, args)
        && !is_string_type(ty)
    {
        errors.push(Error::new_spanned(
            field,
            format!(
                "`{op}({field})` requires a string field, but `{field}` has type '{}'",
                type_label(ty)
            ),
        ));
    }
}

fn is_vec_type(ty: &Type) -> bool {
    let inner = option_inner(ty).unwrap_or(ty);
    matches!(
        inner,
        Type::Path(tp) if tp.path.segments.last().is_some_and(|s| s.ident == "Vec")
    )
}

fn require_string_or_vec_calc_expr(
    expr: &ExprSpec,
    op: &str,
    def: &ResourceDefinition,
    args: &[ArgumentSpec],
    errors: &mut Vec<Error>,
) {
    let field = match expr {
        ExprSpec::Ref { path, field } if path.is_empty() => field,
        ExprSpec::Arg { name, .. } => name,
        _ => return,
    };
    if let Some(ty) = calc_operand_ty(field, def, args)
        && !is_string_type(ty)
        && !is_vec_type(ty)
    {
        errors.push(Error::new_spanned(
            field,
            format!(
                "`{op}({field})` requires a string or list field, but `{field}` has type '{}'",
                type_label(ty)
            ),
        ));
    }
}

fn require_stringy_calc_expr(
    expr: &ExprSpec,
    op: &str,
    def: &ResourceDefinition,
    args: &[ArgumentSpec],
    errors: &mut Vec<Error>,
) {
    match expr {
        ExprSpec::Ref { path, field } if path.is_empty() => {
            require_stringy_calc_field(field, op, def, args, errors);
        }
        ExprSpec::Arg { name, .. } => {
            require_stringy_calc_field(name, op, def, args, errors);
        }
        ExprSpec::LitString(_, _) => {}
        _ => {}
    }
}

fn validate_calc_body(
    body: &CalculationBodySpec,
    def: &ResourceDefinition,
    args: &[ArgumentSpec],
    errors: &mut Vec<Error>,
) {
    match body {
        CalculationBodySpec::Expr(expr) => {
            validate_no_literal_null_eq(expr, errors);
            validate_calc_expr(expr, def, args, errors);
        }
        CalculationBodySpec::Custom(_) => {}
    }
}

fn validate_calc_expr(
    expr: &ExprSpec,
    def: &ResourceDefinition,
    args: &[ArgumentSpec],
    errors: &mut Vec<Error>,
) {
    let candidates = {
        let mut names: Vec<String> = def.attributes.iter().map(|a| a.ident.to_string()).collect();
        names.extend(def.calculations.iter().map(|c| c.ident.to_string()));
        names.extend(args.iter().map(|a| a.name.to_string()));
        names
    };
    match expr {
        ExprSpec::Ref { path, field } if path.is_empty() => {
            let name = field.to_string();
            if !candidates.iter().any(|n| n == &name) {
                errors.push(unknown_field(field, &candidates, "field"));
            }
        }
        ExprSpec::Unary { expr, .. } | ExprSpec::Cast { expr, .. } => {
            validate_calc_expr(expr, def, args, errors);
        }
        ExprSpec::Binary { left, right, .. } => {
            validate_calc_expr(left, def, args, errors);
            validate_calc_expr(right, def, args, errors);
        }
        ExprSpec::And(parts, _) | ExprSpec::Or(parts, _) => {
            for part in parts {
                validate_calc_expr(part, def, args, errors);
            }
        }
        ExprSpec::Call {
            func,
            args: call_args,
            ..
        } => {
            for arg in call_args {
                validate_calc_expr(arg, def, args, errors);
            }
            match func {
                BuiltinFnSpec::StringLength => {
                    if let Some(first) = call_args.first() {
                        require_stringy_calc_expr(first, "string_length", def, args, errors);
                    }
                }
                BuiltinFnSpec::Lower => {
                    if let Some(first) = call_args.first() {
                        require_stringy_calc_expr(first, "lower", def, args, errors);
                    }
                }
                BuiltinFnSpec::Upper => {
                    if let Some(first) = call_args.first() {
                        require_stringy_calc_expr(first, "upper", def, args, errors);
                    }
                }
                BuiltinFnSpec::Trim => {
                    if let Some(first) = call_args.first() {
                        require_stringy_calc_expr(first, "trim", def, args, errors);
                    }
                }
                BuiltinFnSpec::Length => {
                    if let Some(first) = call_args.first() {
                        require_string_or_vec_calc_expr(first, "length", def, args, errors);
                    }
                }
                _ => {}
            }
        }
        ExprSpec::If {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            validate_calc_expr(cond, def, args, errors);
            validate_calc_expr(then_expr, def, args, errors);
            validate_calc_expr(else_expr, def, args, errors);
        }
        ExprSpec::Array(items, _) => {
            for item in items {
                validate_calc_expr(item, def, args, errors);
            }
        }
        _ => {}
    }
}

fn check_multiple_primary_actions(def: &ResourceDefinition, errors: &mut Vec<Error>) {
    let mut seen: Vec<(ActionKind, &Ident)> = Vec::new();
    for act in &def.actions {
        if !act.primary {
            continue;
        }
        if let Some((_, first)) = seen.iter().find(|(kind, _)| *kind == act.kind) {
            errors.push(Error::new_spanned(
                &act.name,
                format!(
                    "multiple primary actions of kind '{}' on resource '{}' ('{}' and '{}') - only one primary action is allowed per kind",
                    act.kind.as_str(),
                    def.resource,
                    first,
                    act.name
                ),
            ));
        } else {
            seen.push((act.kind, &act.name));
        }
    }
}

fn validate_cross_section(def: &ResourceDefinition, errors: &mut Vec<Error>) {
    check_multiple_primary_actions(def, errors);
    let names = slot_names(def);

    let action_names: Vec<String> = def.actions.iter().map(|a| a.name.to_string()).collect();
    let attr_names: Vec<String> = def.attributes.iter().map(|a| a.ident.to_string()).collect();
    let rel_names: Vec<String> = def
        .relationships
        .iter()
        .map(|r| r.ident.to_string())
        .collect();
    let policy_fields = attr_and_rel_names(def);

    for pol in &def.policies {
        for when in &pol.whens {
            if let PolicyWhenSpec::ActionName(act_name) = when
                && !action_names.iter().any(|n| n == &act_name.to_string())
            {
                errors.push(slot_error(act_name, "action", &action_names, &names));
            }
        }
        for check in &pol.checks {
            validate_policy_effect(check, &policy_fields, def.actor.as_ref(), errors);
        }
    }

    for field in def
        .attributes
        .iter()
        .map(|field| &field.ident)
        .chain(def.calculations.iter().map(|field| &field.ident))
        .chain(def.aggregates.iter().map(|field| &field.ident))
    {
        if field.to_string().starts_with("__ash_") {
            errors.push(Error::new_spanned(
                field,
                "field names beginning with `__ash_` are reserved",
            ));
        }
    }
    let field_policy_targets: Vec<_> = attr_names
        .iter()
        .chain(&names.calcs)
        .chain(&names.aggs)
        .chain(&names.rels)
        .cloned()
        .collect();
    for fp in &def.field_policies {
        if !field_policy_targets
            .iter()
            .any(|n| n == &fp.field.to_string())
        {
            errors.push(slot_error(
                &fp.field,
                "field",
                &field_policy_targets,
                &names,
            ));
        }
        for check in &fp.checks {
            validate_policy_effect(check, &field_policy_targets, def.actor.as_ref(), errors);
        }
    }

    for rel in &def.relationships {
        if rel.kind != RelType::BelongsTo {
            continue;
        }
        let fk_idents = if rel.fk_columns.is_empty() {
            vec![
                rel.fk
                    .clone()
                    .unwrap_or_else(|| Ident::new(&format!("{}_id", rel.ident), rel.ident.span())),
            ]
        } else {
            rel.fk_columns.clone()
        };
        for fk_ident in fk_idents {
            let fk = fk_ident.to_string();
            if attr_names.iter().any(|n| n == &fk) {
                continue;
            }
            let span = fk_ident.span();
            let suggestion = find_closest_match(&fk, ident_refs(&attr_names));
            let msg = if let Some(closest) = suggestion {
                format!(
                    "belongs_to relationship `{}` requires foreign key `{fk}`, but no such attribute exists. Did you mean `{closest}`? Define `{fk}: Uuid`.",
                    rel.ident
                )
            } else {
                format!(
                    "belongs_to relationship `{}` requires foreign key `{fk}`, but no such attribute exists. Define `{fk}: Uuid`.",
                    rel.ident
                )
            };
            errors.push(Error::new(span, msg));
        }
    }

    for calc in &def.calculations {
        validate_calc_body(&calc.expr, def, &calc.arguments, errors);
        if calc.expr.is_custom() && calc.dependencies.is_none() {
            errors.push(Error::new_spanned(
                &calc.ident,
                "custom calculations require `depends_on [fields]`, which limits callback inputs",
            ));
        }
        for dependency in calc.dependencies.iter().flatten() {
            if !attr_names
                .iter()
                .any(|name| name == &dependency.to_string())
            {
                errors.push(unknown_field(dependency, &attr_names, "dependency"));
            }
        }
    }

    for agg in &def.aggregates {
        if !rel_names.iter().any(|n| n == &agg.relationship.to_string()) {
            errors.push(slot_error(
                &agg.relationship,
                "relationship",
                &rel_names,
                &names,
            ));
        }
        if let Some(ref filter) = agg.filter {
            validate_no_literal_null_eq(filter, errors);
        }
    }
}

fn lint_uncovered_actions(def: &ResourceDefinition, errors: &mut Vec<Error>) {
    if def.policies.is_empty() {
        return;
    }
    for act in &def.actions {
        let covered = def.policies.iter().any(|pol| {
            pol.whens.iter().any(|when| match when {
                PolicyWhenSpec::Always => true,
                PolicyWhenSpec::ActionKind(kind) => *kind == act.kind,
                PolicyWhenSpec::ActionName(name) => name == &act.name,
            })
        });
        if !covered {
            errors.push(Error::new_spanned(
                &act.name,
                format!(
                    "Action '{}' has no matching policy rule and will always be forbidden at runtime",
                    act.name
                ),
            ));
        }
    }
}

fn validate_kind_gates(action: &crate::define::ast::ActionSpec, errors: &mut Vec<Error>) {
    use crate::define::ast::ChangeSpec;
    let kind = action.kind;
    let kind_name = kind.as_str();
    let name = &action.name;
    let prepare_at = action.prepare_kw.as_ref().unwrap_or(name);
    let accept_at = action.accept_kw.as_ref().unwrap_or(name);
    let change_at = action.change_kw.as_ref().unwrap_or(name);
    let validate_at = action.validate_kw.as_ref().unwrap_or(name);
    let persist_at = action.persist_kw.as_ref().unwrap_or(name);
    let returns_at = action.returns_kw.as_ref().unwrap_or(name);
    let run_at = action.run_kw.as_ref().unwrap_or(name);

    if !action.preparations.is_empty() && kind != ActionKind::Read {
        errors.push(Error::new_spanned(
            prepare_at,
            format!("`prepare` is only valid on `read` actions, not `{kind_name}`"),
        ));
    }
    if !action.accept.is_empty() && kind == ActionKind::Read {
        errors.push(Error::new_spanned(
            accept_at,
            "`accept` is not valid on `read` actions",
        ));
    }
    if !action.changes.is_empty() && kind == ActionKind::Read {
        errors.push(Error::new_spanned(
            change_at,
            "`change` is not valid on `read` actions",
        ));
    }
    if !action.validations.is_empty() && kind == ActionKind::Read {
        errors.push(Error::new_spanned(
            validate_at,
            "`validate` is not valid on `read` actions",
        ));
    }
    if action.persist_manual && kind != ActionKind::Create {
        errors.push(Error::new_spanned(
            persist_at,
            "`persist manual` is only valid on `create` actions",
        ));
    }
    if action.returns.is_some() && kind != ActionKind::Generic {
        errors.push(Error::new_spanned(
            returns_at,
            "`returns` is only valid on `generic` actions",
        ));
    }
    if action.run_expr.is_some() && kind != ActionKind::Generic {
        errors.push(Error::new_spanned(
            run_at,
            "`run` is only valid on `generic` actions",
        ));
    }
    if kind == ActionKind::Generic {
        for chg in &action.changes {
            if let ChangeSpec::RelateActor { field } = chg {
                errors.push(Error::new_spanned(
                    field,
                    "`relate_actor` is not valid on `generic` actions",
                ));
            }
        }
    }
}

fn validate_actions(def: &mut ResourceDefinition, errors: &mut Vec<Error>) {
    let names = slot_names(def);
    for action in &mut def.actions {
        validate_kind_gates(action, errors);
        for rel in &action.cascade_destroy {
            if def.relationships.iter().all(|r| r.ident != *rel) {
                errors.push(slot_error(rel, "relationship", &names.rels, &names));
            }
        }
        if action.kind != ActionKind::Generic {
            let mut kept = Vec::new();
            for acc in std::mem::take(&mut action.accept) {
                if let Some(attr) = def.attributes.iter().find(|a| a.ident == acc.name) {
                    let mut acc = acc;
                    if acc.inferred {
                        acc.ty = attr.ty.clone();
                    }
                    kept.push(acc);
                } else {
                    let attr_names: Vec<String> =
                        def.attributes.iter().map(|a| a.ident.to_string()).collect();
                    errors.push(slot_error(&acc.name, "attribute", &attr_names, &names));
                }
            }
            action.accept = kept;
        }

        let mut kept_changes = Vec::new();
        for chg in std::mem::take(&mut action.changes) {
            use crate::define::ast::ChangeSpec;
            match &chg {
                ChangeSpec::Set { field, .. } | ChangeSpec::SetNew { field, .. } => {
                    if def
                        .attributes
                        .iter()
                        .all(|attribute| attribute.ident != *field)
                    {
                        errors.push(slot_error(field, "attribute", &names.attrs, &names));
                    } else {
                        kept_changes.push(chg);
                    }
                }
                ChangeSpec::SetFromArg { field, argument } => {
                    let mut keep = true;
                    if def.attributes.iter().all(|a| a.ident != *field) {
                        let attr_names: Vec<String> =
                            def.attributes.iter().map(|a| a.ident.to_string()).collect();
                        errors.push(slot_error(field, "attribute", &attr_names, &names));
                        keep = false;
                    }
                    if action.arguments.iter().all(|a| a.name != *argument) {
                        let arg_names: Vec<String> = action
                            .arguments
                            .iter()
                            .map(|a| a.name.to_string())
                            .collect();
                        errors.push(unknown_ident_error(
                            argument,
                            &ident_refs(&arg_names),
                            "argument",
                        ));
                        keep = false;
                    }
                    if keep {
                        kept_changes.push(chg);
                    }
                }
                ChangeSpec::OptimisticLock { field } => {
                    let kind = action.kind;
                    if def
                        .attributes
                        .iter()
                        .all(|attribute| attribute.ident != *field)
                    {
                        errors.push(slot_error(field, "attribute", &names.attrs, &names));
                    } else if !matches!(
                        kind,
                        crate::define::ast::ActionKind::Update
                            | crate::define::ast::ActionKind::Destroy
                    ) {
                        // As Ash's: it guards a write of a record that was read.
                        errors.push(Error::new_spanned(
                            field,
                            "`optimistic_lock` is only valid on `update` and `destroy` actions",
                        ));
                    } else {
                        kept_changes.push(chg);
                    }
                }
                ChangeSpec::RelateActor { field } => {
                    if def
                        .attributes
                        .iter()
                        .all(|attribute| attribute.ident != *field)
                    {
                        errors.push(slot_error(field, "attribute", &names.attrs, &names));
                    } else {
                        kept_changes.push(chg);
                    }
                }
                ChangeSpec::ManageRelationship { relationship, .. } => {
                    if def.relationships.iter().all(|r| r.ident != *relationship) {
                        let rel_names: Vec<String> = def
                            .relationships
                            .iter()
                            .map(|r| r.ident.to_string())
                            .collect();
                        errors.push(slot_error(relationship, "relationship", &rel_names, &names));
                    } else {
                        kept_changes.push(chg);
                    }
                }
                ChangeSpec::AtomicUpdate { field, expr } => {
                    validate_no_literal_null_eq(expr, errors);
                    if def
                        .attributes
                        .iter()
                        .all(|attribute| attribute.ident != *field)
                    {
                        errors.push(slot_error(field, "attribute", &names.attrs, &names));
                    } else {
                        kept_changes.push(chg);
                    }
                }
                _ => kept_changes.push(chg),
            }
        }
        action.changes = kept_changes;

        for prep in &action.preparations {
            match prep {
                crate::define::ast::PreparationSpec::Sort { field, .. } => {
                    let fields: Vec<String> = names
                        .attrs
                        .iter()
                        .chain(&names.calcs)
                        .chain(&names.aggs)
                        .cloned()
                        .collect();
                    if !fields.contains(&field.to_string()) {
                        errors.push(slot_error(field, "field", &fields, &names));
                    }
                }
                crate::define::ast::PreparationSpec::Filter { expr } => {
                    validate_no_literal_null_eq(expr, errors);
                    let mut fields = Vec::new();
                    collect_expr_local_fields(expr, &mut fields);
                    let mut filterable = names.attrs.clone();
                    filterable.extend(names.calcs.iter().cloned());
                    filterable.extend(names.aggs.iter().cloned());
                    for field in fields {
                        let name = field.to_string();
                        if filterable.iter().any(|n| n == &name) {
                            continue;
                        }
                        if names.rels.iter().any(|n| n == &name) {
                            errors.push(Error::new_spanned(
                                field,
                                format!(
                                    "`{name}` is a relationship, not a filter field. `prepare filter` runs on this resource's attributes, calculations, and aggregates."
                                ),
                            ));
                        } else {
                            errors.push(unknown_ident_error(
                                field,
                                &ident_refs(&filterable),
                                "filter field",
                            ));
                        }
                    }
                }
                crate::define::ast::PreparationSpec::TrustedFilter(_)
                | crate::define::ast::PreparationSpec::Limit(_)
                | crate::define::ast::PreparationSpec::Offset(_)
                | crate::define::ast::PreparationSpec::AfterAction(_) => {}
            }
        }

        for val in &action.validations {
            let field = match val {
                ValidationSpec::Present { field }
                | ValidationSpec::StringLength { field, .. }
                | ValidationSpec::OneOf { field, .. }
                | ValidationSpec::Numericality { field, .. } => Some(field),
                _ => None,
            };
            if let Some(field) = field {
                let attr = def.attributes.iter().find(|a| a.ident == *field);
                let is_arg = action.arguments.iter().any(|a| a.name == *field);
                if attr.is_none() && !is_arg {
                    let mut candidates: Vec<String> =
                        def.attributes.iter().map(|a| a.ident.to_string()).collect();
                    candidates.extend(action.arguments.iter().map(|a| a.name.to_string()));
                    errors.push(slot_error(field, "attribute", &candidates, &names));
                }
                if let Some(attr) = attr {
                    match val {
                        ValidationSpec::OneOf { .. }
                            if attr.uses_ash_type_storage() || attr.is_enum =>
                        {
                            errors.push(Error::new_spanned(
                                field,
                                format!(
                                    "`one_of` is not valid on enum attribute `{field}` — variants already constrain the value"
                                ),
                            ));
                        }
                        ValidationSpec::StringLength { .. } if !is_string_type(&attr.ty) => {
                            errors.push(Error::new_spanned(
                                field,
                                format!(
                                    "string_length validation cannot be applied to attribute '{field}' of type '{}'",
                                    type_label(&attr.ty)
                                ),
                            ));
                        }
                        ValidationSpec::Numericality { min, max, .. } => {
                            if min.is_none() && max.is_none() {
                                errors.push(Error::new_spanned(
                                    field,
                                    format!(
                                        "numericality validation for '{field}' must specify at least one of 'min' or 'max'"
                                    ),
                                ));
                            }
                            if !is_numeric_type(&attr.ty) {
                                errors.push(Error::new_spanned(
                                    field,
                                    format!(
                                        "numericality validation cannot be applied to attribute '{field}' of non-numeric type '{}'",
                                        type_label(&attr.ty)
                                    ),
                                ));
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    for identity in &def.identities {
        for key in &identity.keys {
            if def.attributes.iter().all(|a| a.ident != *key) {
                let attr_names: Vec<String> =
                    def.attributes.iter().map(|a| a.ident.to_string()).collect();
                errors.push(slot_error(key, "attribute", &attr_names, &names));
            }
        }
    }
}

/// Resolve inferred types, collect every semantic error, and drop invalid field refs so
/// codegen can still emit a usable struct.
fn validate_attributes(def: &ResourceDefinition, errors: &mut Vec<Error>) {
    for attr in &def.attributes {
        if !attr.is_enum {
            continue;
        }
        let inner = option_inner(&attr.ty).unwrap_or(&attr.ty);
        if is_uuid(inner) || is_string(inner) || is_integer(inner) || is_bool(inner) {
            errors.push(Error::new_spanned(
                &attr.ty,
                "`[enum]` requires a type that implements `AshEnum`, not a builtin scalar",
            ));
        }
    }
}

fn lint_warning(span: proc_macro2::Span, note: &str) -> proc_macro2::TokenStream {
    quote_spanned! { span =>
        const _: fn() = {
            fn __ash_lint() {
                #[deprecated(note = #note)]
                fn __ash_note() {}
                __ash_note();
            }
            __ash_lint
        };
    }
}

fn mentions_ident(tokens: proc_macro2::TokenStream, name: &Ident) -> bool {
    tokens.into_iter().any(|tt| match tt {
        proc_macro2::TokenTree::Ident(id) => id == *name,
        proc_macro2::TokenTree::Group(g) => mentions_ident(g.stream(), name),
        _ => false,
    })
}

fn lint_semantic(def: &ResourceDefinition) -> Vec<proc_macro2::TokenStream> {
    use crate::define::ast::ChangeSpec;
    let mut warnings = Vec::new();
    for action in &def.actions {
        // Only changes that write unconditionally; `set_new` and `set_from_arg` keep caller input.
        let overwrites = |name: &Ident| {
            action.changes.iter().find_map(|chg| match chg {
                ChangeSpec::Set { field, .. } if field == name => Some("set"),
                ChangeSpec::RelateActor { field } if field == name => Some("relate_actor"),
                _ => None,
            })
        };
        for acc in &action.accept {
            if let Some(change) = overwrites(&acc.name) {
                let note = format!(
                    "`accept [{}]` is overwritten by `change {change}({})` on this action",
                    acc.name, acc.name
                );
                warnings.push(lint_warning(acc.name.span(), &note));
            }
        }
        for val in &action.validations {
            if let ValidationSpec::Present { field } = val
                && let Some(attr) = def.attributes.iter().find(|a| a.ident == *field)
                && option_inner(&attr.ty).is_none()
                && !is_string(&attr.ty)
            {
                let note =
                    format!("`present({field})` is always true because `{field}` is not `Option`");
                warnings.push(lint_warning(field.span(), &note));
            }
        }
        // Opaque changes, validations, and generic runners can read any argument.
        let has_opaque_consumer = action.kind == ActionKind::Generic
            || action.changes.iter().any(|chg| {
                matches!(
                    chg,
                    ChangeSpec::BeforeAction(_)
                        | ChangeSpec::AfterAction(_)
                        | ChangeSpec::AfterTransaction(_)
                        | ChangeSpec::Custom(_)
                        | ChangeSpec::Func(_)
                )
            })
            || action
                .validations
                .iter()
                .any(|val| matches!(val, ValidationSpec::Custom(_) | ValidationSpec::Func(_)))
            || action.preparations.iter().any(|prep| {
                matches!(
                    prep,
                    crate::define::ast::PreparationSpec::AfterAction(_)
                        | crate::define::ast::PreparationSpec::TrustedFilter(_)
                )
            });
        if action.run_expr.is_some() || has_opaque_consumer {
            continue;
        }
        for arg in &action.arguments {
            let name = arg.name.to_string();
            let used_in_change = action.changes.iter().any(|chg| match chg {
                ChangeSpec::SetFromArg { argument, .. } => argument == &arg.name,
                ChangeSpec::ManageRelationship { relationship, .. } => relationship == &arg.name,
                ChangeSpec::Set { value, .. } | ChangeSpec::SetNew { field: _, value } => {
                    mentions_ident(quote!(#value), &arg.name)
                }
                ChangeSpec::AtomicUpdate { expr, .. } => calc_mentions_arg(expr, &arg.name),
                _ => false,
            });
            let used_in_validate = action.validations.iter().any(|val| match val {
                ValidationSpec::Present { field }
                | ValidationSpec::StringLength { field, .. }
                | ValidationSpec::OneOf { field, .. }
                | ValidationSpec::Numericality { field, .. } => field == &arg.name,
                _ => false,
            });
            let used_in_policy = def.policies.iter().any(|pol| {
                let applies = pol.whens.iter().any(|w| match w {
                    PolicyWhenSpec::Always => true,
                    PolicyWhenSpec::ActionKind(kind) => *kind == action.kind,
                    PolicyWhenSpec::ActionName(name) => name == &action.name,
                });
                applies
                    && pol.checks.iter().any(|eff| {
                        let check = match eff {
                            PolicyEffectSpec::AuthorizeIf(c)
                            | PolicyEffectSpec::AuthorizeUnless(c)
                            | PolicyEffectSpec::ForbidIf(c)
                            | PolicyEffectSpec::ForbidUnless(c) => c,
                        };
                        policy_check_mentions_arg(check, &arg.name)
                    })
            });
            let used_in_prep = action.preparations.iter().any(|prep| match prep {
                crate::define::ast::PreparationSpec::Filter { expr } => {
                    calc_mentions_arg(expr, &arg.name)
                }
                _ => false,
            });
            if !used_in_change && !used_in_validate && !used_in_policy && !used_in_prep {
                let note =
                    format!("argument `{name}` is never used in `change`, `validate`, or `run`");
                warnings.push(lint_warning(arg.name.span(), &note));
            }
        }
    }
    warnings
}

fn policy_check_mentions_arg(check: &PolicyCheckExpr, arg: &Ident) -> bool {
    match check {
        PolicyCheckExpr::Expr(expr) => calc_mentions_arg(expr, arg),
        PolicyCheckExpr::And(parts) | PolicyCheckExpr::Or(parts) => {
            parts.iter().any(|c| policy_check_mentions_arg(c, arg))
        }
        _ => false,
    }
}

pub fn validate(def: &mut ResourceDefinition) -> Vec<Error> {
    let mut errors = Vec::new();
    check_name_collisions(def, &mut errors);
    validate_attributes(def, &mut errors);
    validate_actions(def, &mut errors);
    validate_cross_section(def, &mut errors);
    lint_uncovered_actions(def, &mut errors);
    let extra_warnings = lint_semantic(def);
    def.warnings.extend(extra_warnings);
    errors
}

/// Whether `expr` reads the argument `name`: `^arg(name)` or `arg(name)`.
fn calc_mentions_arg(expr: &ExprSpec, name: &Ident) -> bool {
    match expr {
        ExprSpec::Arg { name: arg, .. } => arg == name,
        ExprSpec::Fragment(_, _) => true,
        ExprSpec::Binary { left, right, .. } => {
            calc_mentions_arg(left, name) || calc_mentions_arg(right, name)
        }
        ExprSpec::And(parts, _)
        | ExprSpec::Or(parts, _)
        | ExprSpec::Call { args: parts, .. }
        | ExprSpec::Array(parts, _) => parts.iter().any(|part| calc_mentions_arg(part, name)),
        ExprSpec::Unary { expr, .. }
        | ExprSpec::Cast { expr, .. }
        | ExprSpec::Parent { expr, .. } => calc_mentions_arg(expr, name),
        ExprSpec::Exists { predicate, .. } => calc_mentions_arg(predicate, name),
        ExprSpec::If {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            calc_mentions_arg(cond, name)
                || calc_mentions_arg(then_expr, name)
                || calc_mentions_arg(else_expr, name)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quote::quote;

    fn parse_def(tokens: proc_macro2::TokenStream) -> ResourceDefinition {
        match syn::parse2::<ResourceDefinition>(tokens) {
            Ok(d) => d,
            Err(e) => panic!("parse failed: {e}"),
        }
    }

    fn validate_err_msg(tokens: proc_macro2::TokenStream) -> String {
        let mut def = parse_def(tokens);
        let errors = validate(&mut def);
        if errors.is_empty() {
            panic!("expected validation errors");
        }
        errors
            .iter()
            .map(|e| e.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn custom_calculations_require_dependency_declarations() {
        let message = validate_err_msg(quote! {
            Item {
                attributes { id: Uuid [pk]; secret: Option<String>; }
                calculations { opaque: Option<String> = custom(callback); }
            }
        });
        assert!(
            message.contains("custom calculations require `depends_on [fields]`"),
            "{message}"
        );
    }

    #[test]
    fn nested_custom_calculation_is_rejected_at_parse_time() {
        let parsed = crate::define::parse::parse_resource(quote! {
            Item {
                attributes { id: Uuid [pk]; secret: Option<String>; }
                calculations { opaque: Option<String> = coalesce(custom(callback), "empty"); }
            }
        });
        let msg: String = parsed
            .errors
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            msg.contains("nested `custom(...)` is not allowed"),
            "expected nested custom error, got: {msg}"
        );
    }

    #[test]
    fn custom_dependencies_must_name_stored_fields() {
        let message = validate_err_msg(quote! {
            Item {
                attributes { id: Uuid [pk]; secret: Option<String>; }
                calculations { opaque: Option<String> [depends_on [missing]] = custom(callback); }
            }
        });
        assert!(message.contains("missing"), "{message}");
    }

    #[test]
    fn test_accept_unknown_attribute_suggests_did_you_mean() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                subject: String;
            }
            actions {
                create open {
                    accept [subjet];
                }
            }
        }});
        assert!(msg.contains("Did you mean `subject`?"), "got: {msg}");
    }

    #[test]
    fn test_accept_relationship_names_the_wrong_slot() {
        let msg = validate_err_msg(quote! {
            TestResource {
                attributes {
                    id: Uuid [pk];
                    title: String;
                    author_id: Uuid;
                }
                relationships {
                    belongs_to author: User [fk: author_id];
                    has_many comments: Comment;
                }
                actions {
                    create open {
                        accept [comments];
                    }
                }
            }
        });
        assert!(
            msg.contains("`comments` is a relationship, not an attribute"),
            "got: {msg}"
        );
        assert!(msg.contains("change manage"), "got: {msg}");
    }

    #[test]
    fn write_changes_require_stored_attributes() {
        for change in [
            quote!(change set_new(title_length = 1);),
            quote!(change optimistic_lock(title_length);),
            quote!(change relate_actor(title_length);),
        ] {
            let message = validate_err_msg(quote! {
                Item {
                    attributes { id: Uuid [pk]; title: String; }
                    calculations { title_length: Option<i64> = string_length(title); }
                    actions { update edit { #change } }
                }
            });
            assert!(
                message.contains("`title_length` is a calculation, not an attribute"),
                "{message}"
            );
        }
    }

    #[test]
    fn test_set_calculation_names_the_wrong_slot() {
        let msg = validate_err_msg(quote! {
            TestResource {
                attributes {
                    id: Uuid [pk];
                    title: String;
                }
                calculations {
                    title_length: Option<i64> = string_length(title);
                }
                actions {
                    create open {
                        change set(title_length = 1);
                    }
                }
            }
        });
        assert!(
            msg.contains("`title_length` is a calculation, not an attribute"),
            "got: {msg}"
        );
    }

    #[test]
    fn test_collects_multiple_errors() {
        let mut def = parse_def(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                subject: String;
            }
            actions {
                create open {
                    accept [subjet];
                    change set(statu = "open");
                }
            }
        }});
        let errors = validate(&mut def);
        assert!(
            errors.len() >= 2,
            "expected multiple errors, got {errors:?}"
        );
    }

    #[test]
    fn test_validation_unknown_attribute_suggests_did_you_mean() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                subject: String;
            }
            actions {
                create open {
                    accept [subject];
                    validate present(subjet);
                }
            }
        }});
        assert!(msg.contains("Did you mean `subject`?"), "got: {msg}");
    }

    #[test]
    fn test_set_from_arg_unknown_argument_suggests_did_you_mean() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                reason: String;
            }
            actions {
                create open {
                    argument reason_input: String;
                    change set_from_arg(reason, reason_inpt);
                }
            }
        }});
        assert!(msg.contains("Did you mean `reason_input`?"), "got: {msg}");
    }

    #[test]
    fn test_set_change_unknown_attribute_suggests_did_you_mean() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                status: String;
            }
            actions {
                create open {
                    change set(statu = "open");
                }
            }
        }});
        assert!(msg.contains("Did you mean `status`?"), "got: {msg}");
    }

    #[test]
    fn test_sort_preparation_unknown_attribute_suggests_did_you_mean() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                subject: String;
            }
            actions {
                read read {
                    primary;
                    prepare sort(subjet);
                }
            }
        }});
        assert!(msg.contains("Did you mean `subject`?"), "got: {msg}");
    }

    #[test]
    fn test_filter_preparation_unknown_attribute_suggests_did_you_mean() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                archived: bool;
            }
            actions {
                read read {
                    primary;
                    prepare filter(archved == false);
                }
            }
        }});
        assert!(msg.contains("Did you mean `archived`?"), "got: {msg}");
        assert!(msg.contains("filter field"), "got: {msg}");
    }

    #[test]
    fn test_filter_preparation_relationship_is_wrong_slot() {
        let msg = validate_err_msg(quote! {
            TestResource {
                attributes {
                    id: Uuid [pk];
                    title: String;
                    author_id: Uuid;
                }
                relationships {
                    belongs_to author: User;
                    has_many comments: Comment;
                }
                actions {
                    read read {
                        primary;
                        prepare filter(comments == true);
                    }
                }
            }
        });
        assert!(
            msg.contains("relationship, not a filter field"),
            "got: {msg}"
        );
    }

    #[test]
    fn test_identity_key_unknown_attribute_suggests_did_you_mean() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                email: String;
            }
            identities {
                identity unique_email: [emai];
            }
        }});
        assert!(msg.contains("Did you mean `email`?"), "got: {msg}");
    }

    #[test]
    fn test_duplicate_attribute_names_fail() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                title: String;
                title: String;
            }
        }});
        assert!(msg.contains("duplicate attribute `title`"), "got: {msg}");
    }

    #[test]
    fn test_identity_named_like_an_attribute_fails() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                code: String;
            }
            identities {
                identity code: [code];
            }
        }});
        assert!(
            msg.contains("`code` is both an attribute and an identity")
                && msg.contains("unique_code"),
            "got: {msg}"
        );
    }

    #[test]
    fn test_duplicate_action_names_fail() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
            }
            actions {
                create open { primary; }
                update open { primary; }
            }
        }});
        assert!(msg.contains("duplicate action `open`"), "got: {msg}");
    }

    #[test]
    fn test_duplicate_identity_names_fail() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                email: String;
            }
            identities {
                identity unique_email: [email];
                identity unique_email: [id];
            }
        }});
        assert!(
            msg.contains("duplicate identity `unique_email`"),
            "got: {msg}"
        );
    }

    #[test]
    fn test_attribute_relationship_name_collision_fails() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                user: Uuid;
            }
            relationships {
                belongs_to user: User [fk: user];
            }
        }});
        assert!(
            msg.contains("name collision: `user` is both an attribute and a relationship"),
            "got: {msg}"
        );
    }

    #[test]
    fn test_unknown_attribute_error_lists_available_candidates() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                subject: String;
                status: String;
                opener_id: Uuid;
            }
            actions {
                create open {
                    accept [subjet];
                }
            }
        }});
        assert!(msg.contains("Did you mean `subject`?"), "got: {msg}");
        assert!(
            msg.contains("Available attributes: id, subject, status, opener_id"),
            "got: {msg}"
        );
    }

    #[test]
    fn test_policy_unknown_action_name_suggests_did_you_mean() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
            }
            actions {
                create open { primary; }
                read read { primary; }
            }
            policies {
                policy action(opn) {
                    authorize_if always;
                }
            }
        }});
        assert!(msg.contains("Did you mean `open`?"), "got: {msg}");
    }

    #[test]
    fn test_policy_unknown_check_field_suggests_did_you_mean() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                author_id: Uuid;
            }
            relationships {
                belongs_to author: User [fk: author_id];
            }
            policies {
                policy always {
                    authorize_if relates_to(auther);
                }
            }
        }});
        assert!(msg.contains("Did you mean `author`?"), "got: {msg}");
    }

    #[test]
    fn test_policy_is_nil_unknown_field_suggests_did_you_mean() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                assignee_id: Option<Uuid>;
            }
            policies {
                policy always {
                    authorize_if is_nil(assignee);
                }
            }
        }});
        assert!(msg.contains("Did you mean `assignee_id`?"), "got: {msg}");
    }

    #[test]
    fn test_belongs_to_missing_fk_suggests_attribute_or_define() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                authorid: Uuid;
            }
            relationships {
                belongs_to author: User;
            }
        }});
        assert!(msg.contains("author_id"), "got: {msg}");
        assert!(
            msg.contains("Did you mean `authorid`?") || msg.contains("Define `author_id: Uuid`"),
            "got: {msg}"
        );
    }

    #[test]
    fn test_belongs_to_explicit_fk_typo_suggests_attribute() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                author_id: Uuid;
            }
            relationships {
                belongs_to author: User [fk: auther_id];
            }
        }});
        assert!(msg.contains("Did you mean `author_id`?"), "got: {msg}");
        assert!(msg.contains("Define `auther_id: Uuid`"), "got: {msg}");
    }

    #[test]
    fn test_calculation_unknown_field_suggests_did_you_mean() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                title: String;
            }
            calculations {
                title_len: i64 = string_length(titel);
            }
        }});
        assert!(msg.contains("Did you mean `title`?"), "got: {msg}");
    }

    #[test]
    fn test_calculation_unknown_field_ident_suggests_did_you_mean() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                title: String;
            }
            calculations {
                titled: String = titel;
            }
        }});
        assert!(msg.contains("Did you mean `title`?"), "got: {msg}");
    }

    #[test]
    fn test_calculation_string_length_on_integer_fails() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                count: i64;
            }
            calculations {
                count_len: i64 = string_length(count);
            }
        }});
        assert!(
            msg.contains("requires a string field") && msg.contains("i64"),
            "got: {msg}"
        );
    }

    #[test]
    fn test_aggregate_unknown_relationship_suggests_did_you_mean() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
            }
            relationships {
                has_many comments: Comment;
            }
            aggregates {
                comment_count: i64 = count(commnts);
            }
        }});
        assert!(msg.contains("Did you mean `comments`?"), "got: {msg}");
    }

    #[test]
    fn test_field_policy_unknown_target_suggests_did_you_mean() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                title: String;
            }
            field_policies {
                field titel {
                    authorize_if always;
                }
            }
        }});
        assert!(msg.contains("Did you mean `title`?"), "got: {msg}");
    }

    #[test]
    fn test_field_policy_allows_relationship_and_calculation_operand() {
        let mut def: ResourceDefinition = syn::parse2(quote! {
            TestResource {
                attributes {
                    id: Uuid [pk];
                    risk_level: i64;
                    api_token: Option<String>;
                }
                relationships {
                    has_many comments: Comment;
                }
                calculations {
                    risk_score: i64 = risk_level * 10;
                }
                field_policies {
                    field comments {
                        authorize_if always;
                    }
                    field api_token {
                        authorize_if expr(risk_score < 50);
                    }
                }
            }
        })
        .unwrap();
        let errors = validate(&mut def);
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
    }

    #[test]
    fn test_multiple_primary_actions_of_same_kind_fail() {
        let msg = validate_err_msg(quote! {
            Ticket {
            attributes {
                id: Uuid [pk];
            }
            actions {
                create open { primary; }
                create draft { primary; }
            }
        }});
        assert!(
            msg.contains("multiple primary actions of kind 'create' on resource 'Ticket' ('open' and 'draft')"),
            "got: {msg}"
        );
    }

    #[test]
    fn test_string_length_on_integer_attribute_fails() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                count: i64;
            }
            actions {
                create open {
                    validate string_length(count, min: 1);
                }
            }
        }});
        assert!(
            msg.contains(
                "string_length validation cannot be applied to attribute 'count' of type 'i64'"
            ),
            "got: {msg}"
        );
    }

    #[test]
    fn test_numericality_on_string_attribute_fails() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                title: String;
            }
            actions {
                create open {
                    validate numericality(title, min: 1);
                }
            }
        }});
        assert!(
            msg.contains(
                "numericality validation cannot be applied to attribute 'title' of non-numeric type 'String'"
            ),
            "got: {msg}"
        );
    }

    #[test]
    fn test_string_length_on_bool_or_uuid_attribute_fails() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                active: bool;
            }
            actions {
                create open {
                    validate string_length(active, min: 1);
                }
            }
        }});
        assert!(
            msg.contains(
                "string_length validation cannot be applied to attribute 'active' of type 'bool'"
            ),
            "got: {msg}"
        );

        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
            }
            actions {
                create open {
                    validate string_length(id, min: 1);
                }
            }
        }});
        assert!(
            msg.contains(
                "string_length validation cannot be applied to attribute 'id' of type 'Uuid'"
            ),
            "got: {msg}"
        );
    }

    #[test]
    fn test_numericality_on_bool_attribute_fails() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                active: bool;
            }
            actions {
                create open {
                    validate numericality(active, min: 0);
                }
            }
        }});
        assert!(
            msg.contains(
                "numericality validation cannot be applied to attribute 'active' of non-numeric type 'bool'"
            ),
            "got: {msg}"
        );
    }

    #[test]
    fn test_numericality_on_uuid_attribute_fails() {
        let msg = validate_err_msg(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
            }
            actions {
                create open {
                    validate numericality(id, min: 1);
                }
            }
        }});
        assert!(
            msg.contains(
                "numericality validation cannot be applied to attribute 'id' of non-numeric type 'Uuid'"
            ),
            "got: {msg}"
        );
    }

    #[test]
    fn test_uncovered_action_is_an_error() {
        let msg = validate_err_msg(quote! {
            TestResource {
                attributes {
                    id: Uuid [pk];
                    title: String;
                }
                actions {
                    create open { primary; accept [title]; }
                    read read { primary; }
                    update assign { accept [title]; }
                }
                policies {
                    policy action(open) {
                        authorize_if always;
                    }
                    policy action_type(read) {
                        authorize_if always;
                    }
                }
            }
        });
        assert!(
            msg.contains(
                "Action 'assign' has no matching policy rule and will always be forbidden at runtime"
            ),
            "got: {msg}"
        );
        assert!(
            !msg.contains("Action 'open' has no matching policy rule"),
            "open should be covered: {msg}"
        );
    }

    #[test]
    fn test_actor_eq_requires_actor_block() {
        let msg = validate_err_msg(quote! {
            TestResource {
                attributes {
                    id: Uuid [pk];
                }
                actions {
                    read read { primary; }
                }
                policies {
                    policy action_type(read) {
                        authorize_if actor_eq(role = "admin");
                    }
                }
            }
        });
        assert!(
            msg.contains("declare `actor { role: Type; }`"),
            "got: {msg}"
        );
    }

    #[test]
    fn test_one_of_on_enum_attribute_fails() {
        let msg = validate_err_msg(quote! {
            TestResource {
                attributes {
                    id: Uuid [pk];
                    status: Status [enum];
                }
                actions {
                    create open {
                        accept [status];
                        validate one_of(status, ["open", "closed"]);
                    }
                }
            }
        });
        assert!(
            msg.contains("`one_of` is not valid on enum attribute `status`"),
            "got: {msg}"
        );
    }

    #[test]
    fn test_one_of_on_inferred_enum_attribute_fails() {
        let msg = validate_err_msg(quote! {
            TestResource {
                attributes {
                    id: Uuid [pk];
                    status: Status;
                }
                actions {
                    create open {
                        accept [status];
                        validate one_of(status, ["open", "closed"]);
                    }
                }
            }
        });
        assert!(
            msg.contains("`one_of` is not valid on enum attribute `status`"),
            "got: {msg}"
        );
    }

    #[test]
    fn test_enum_flag_on_builtin_scalar_fails() {
        let msg = validate_err_msg(quote! {
            TestResource {
                attributes {
                    id: Uuid [pk];
                    status: String [enum];
                }
                actions {
                    read read { primary; }
                }
            }
        });
        assert!(
            msg.contains("`[enum]` requires a type that implements `AshEnum`"),
            "got: {msg}"
        );
    }

    #[test]
    fn test_prepare_is_only_valid_on_read() {
        let msg = validate_err_msg(quote! {
            TestResource {
                attributes {
                    id: Uuid [pk];
                    archived: bool;
                }
                actions {
                    create open {
                        prepare filter(archived == false);
                    }
                }
            }
        });
        assert!(
            msg.contains("`prepare` is only valid on `read` actions, not `create`"),
            "got: {msg}"
        );
        let def = parse_def(quote! {
            TestResource {
                attributes {
                    id: Uuid [pk];
                    archived: bool;
                }
                actions {
                    create open {
                        prepare filter(archived == false);
                    }
                }
            }
        });
        assert!(
            def.actions[0].prepare_kw.is_some(),
            "kind-gate errors should underline `prepare`, not the action name"
        );
    }

    #[test]
    fn test_accept_change_validate_forbidden_on_read() {
        let msg = validate_err_msg(quote! {
            TestResource {
                attributes {
                    id: Uuid [pk];
                    title: String;
                }
                actions {
                    read read {
                        primary;
                        accept [title];
                        change set(title = "x");
                        validate present(title);
                    }
                }
            }
        });
        assert!(
            msg.contains("`accept` is not valid on `read` actions"),
            "got: {msg}"
        );
        assert!(
            msg.contains("`change` is not valid on `read` actions"),
            "got: {msg}"
        );
        assert!(
            msg.contains("`validate` is not valid on `read` actions"),
            "got: {msg}"
        );
    }

    #[test]
    fn test_persist_manual_only_on_create() {
        let msg = validate_err_msg(quote! {
            TestResource {
                attributes {
                    id: Uuid [pk];
                    title: String;
                }
                actions {
                    update assign {
                        persist manual;
                    }
                }
            }
        });
        assert!(
            msg.contains("`persist manual` is only valid on `create` actions"),
            "got: {msg}"
        );
    }

    #[test]
    fn test_returns_and_run_only_on_generic() {
        let msg = validate_err_msg(quote! {
            TestResource {
                attributes {
                    id: Uuid [pk];
                    title: String;
                }
                actions {
                    create open {
                        accept [title];
                        returns String;
                        run |_input| async move { Ok("x".into()) };
                    }
                }
            }
        });
        assert!(
            msg.contains("`returns` is only valid on `generic` actions"),
            "got: {msg}"
        );
        assert!(
            msg.contains("`run` is only valid on `generic` actions"),
            "got: {msg}"
        );
    }

    #[test]
    fn test_relate_actor_forbidden_on_generic() {
        let msg = validate_err_msg(quote! {
            TestResource {
                attributes {
                    id: Uuid [pk];
                    opener_id: Uuid;
                }
                actions {
                    generic ping, bool {
                        change relate_actor(opener_id);
                        run |_input| async move { Ok(true) };
                    }
                }
            }
        });
        assert!(
            msg.contains("`relate_actor` is not valid on `generic` actions"),
            "got: {msg}"
        );
    }

    #[test]
    fn test_generic_may_omit_run() {
        let mut def = parse_def(quote! {
            TestResource {
                attributes {
                    id: Uuid [pk];
                }
                actions {
                    generic dynamic_operation, String {
                        argument payload: String;
                    }
                }
            }
        });
        let errors = validate(&mut def);
        assert!(errors.is_empty(), "unexpected: {errors:?}");
    }

    fn lint_notes(label: &str, tokens: proc_macro2::TokenStream) -> String {
        let mut def = parse_def(tokens);
        let errors = validate(&mut def);
        assert!(errors.is_empty(), "{label}: unexpected errors: {errors:?}");
        def.warnings.iter().map(|t| t.to_string()).collect()
    }

    #[test]
    fn test_present_lint_warns_only_when_the_value_cannot_be_blank() {
        let cases = [
            ("i64", quote!(field: i64;), true),
            ("bool", quote!(field: bool;), true),
            ("Uuid", quote!(field: Uuid;), true),
            ("enum", quote!(field: Status [enum];), true),
            ("String rejects blank", quote!(field: String;), false),
            ("Option<String>", quote!(field: Option<String>;), false),
            ("Option<i64>", quote!(field: Option<i64>;), false),
        ];
        for (label, attribute, expect_warning) in cases {
            let notes = lint_notes(
                label,
                quote! {
                    TestResource {
                        attributes {
                            id: Uuid [pk];
                            #attribute
                        }
                        actions {
                            create open {
                                accept [field];
                                validate present(field);
                            }
                        }
                    }
                },
            );
            assert_eq!(
                notes.contains("`present(field)` is always true"),
                expect_warning,
                "{label}: {notes}"
            );
        }
    }

    #[test]
    fn test_accept_lint_warns_only_on_unconditional_overwrites() {
        let cases = [
            (
                "set",
                quote!(status),
                quote!(change set(status = "open");),
                Some("set"),
            ),
            (
                "relate_actor",
                quote!(owner_id),
                quote!(change relate_actor(owner_id);),
                Some("relate_actor"),
            ),
            (
                "set_new keeps input",
                quote!(status),
                quote!(change set_new(status = "open");),
                None,
            ),
            (
                "set_from_arg keeps input when arg is absent",
                quote!(status),
                quote!(argument next: Option<String>; change set_from_arg(status, next);),
                None,
            ),
            (
                "set on another field",
                quote!(status),
                quote!(change set(note = "x");),
                None,
            ),
        ];
        for (label, accepted, body, expected_change) in cases {
            let notes = lint_notes(
                label,
                quote! {
                    TestResource {
                        attributes {
                            id: Uuid [pk];
                            status: String;
                            note: String;
                            owner_id: Uuid;
                        }
                        actions {
                            create open {
                                accept [#accepted];
                                #body
                            }
                        }
                    }
                },
            );
            match expected_change {
                Some(change) => assert!(
                    notes.contains(&format!("is overwritten by `change {change}({accepted})`")),
                    "{label}: {notes}"
                ),
                None => assert!(!notes.contains("overwritten"), "{label}: {notes}"),
            }
        }
    }

    #[test]
    fn test_unused_argument_lint_covers_every_consumer() {
        let cases = [
            (
                "unused",
                quote!(create open { argument reason: String; }),
                true,
            ),
            (
                "only a string literal mentions it",
                quote!(create open { argument reason: String; change set(status = "reason"); }),
                true,
            ),
            (
                "unused beside a declarative change",
                quote!(create open { argument reason: String; change set(status = "x"); }),
                true,
            ),
            (
                "set_from_arg",
                quote!(create open { argument reason: String; change set_from_arg(status, reason); }),
                false,
            ),
            (
                "set value expression",
                quote!(create open { argument reason: String; change set(status = reason); }),
                false,
            ),
            (
                "manage_relationship",
                quote!(create open { argument items: Vec<FieldMap>; change manage_relationship(items, create); }),
                false,
            ),
            (
                "present",
                quote!(create open { argument reason: String; validate present(reason); }),
                false,
            ),
            (
                "string_length",
                quote!(create open { argument reason: String; validate string_length(reason, min: 1); }),
                false,
            ),
            (
                "one_of",
                quote!(create open { argument reason: String; validate one_of(reason, ["a", "b"]); }),
                false,
            ),
            (
                "numericality",
                quote!(create open { argument count: i64; validate numericality(count, min: 1); }),
                false,
            ),
            (
                "custom change",
                quote!(create open { argument reason: String; change custom(&Hash); }),
                false,
            ),
            (
                "func change",
                quote!(create open { argument reason: String; change func(hash); }),
                false,
            ),
            (
                "before_action",
                quote!(create open { argument reason: String; change before_action(hook); }),
                false,
            ),
            (
                "after_action",
                quote!(create open { argument reason: String; change after_action(hook); }),
                false,
            ),
            (
                "after_transaction",
                quote!(create open { argument reason: String; change after_transaction(hook); }),
                false,
            ),
            (
                "custom validation",
                quote!(create open { argument reason: String; validate custom(&Check); }),
                false,
            ),
            (
                "func validation",
                quote!(create open { argument reason: String; validate func(check); }),
                false,
            ),
            (
                "generic with run",
                quote!(generic ping, bool { argument reason: String; run |_input| async move { Ok(true) }; }),
                false,
            ),
            (
                "generic with runner supplied at call time",
                quote!(generic ping, bool { argument reason: String; }),
                false,
            ),
        ];
        for (label, action, expect_warning) in cases {
            let notes = lint_notes(
                label,
                quote! {
                    TestResource {
                        attributes {
                            id: Uuid [pk];
                            status: String;
                        }
                        relationships {
                            has_many items: Item [fk: parent_id];
                        }
                        actions {
                            #action
                        }
                    }
                },
            );
            assert_eq!(
                notes.contains("is never used"),
                expect_warning,
                "{label}: {notes}"
            );
        }
    }

    #[test]
    fn literal_null_eq_rejected_in_aggregate_filter_and_atomic_update() {
        let mut def: ResourceDefinition = syn::parse2(quote! {
            BadNulls {
                attributes {
                    id: Uuid [pk];
                    score: i64;
                    note: Option<String>;
                }
                relationships {
                    has_many items: Item [fk: parent_id];
                }
                aggregates {
                    bad_agg: Option<i64> = count(items, filter: tag == null);
                }
                actions {
                    update bad_atomic {
                        change atomic_update(score, if(note == null, 0, score));
                    }
                }
            }
        })
        .unwrap();
        let errors = validate(&mut def);
        let null_errs: Vec<String> = errors
            .iter()
            .map(ToString::to_string)
            .filter(|msg| msg.contains("is_nil"))
            .collect();
        assert_eq!(
            null_errs.len(),
            2,
            "expected literal-null errors for both aggregate filter and atomic_update, got {errors:?}"
        );
    }
}
