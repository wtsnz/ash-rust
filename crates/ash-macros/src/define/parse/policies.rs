use syn::parse::ParseStream;
use syn::parse::discouraged::Speculative;
use syn::{Error, Ident, Lit, Result, Token};

use crate::define::ast::{
    ActionKind, BinaryOpSpec, ExprSpec, FieldPolicySpec, PolicyCheckExpr, PolicyEffectSpec,
    PolicySpec, PolicyWhenSpec, UnaryOpSpec,
};

use super::expr::parse_expr;
use super::helpers::{ident_from_string, require_semi};

macro_rules! parse_braced {
    ($input:expr, $content:ident) => {
        let $content;
        let _ = syn::braced!($content in $input);
    };
}

pub fn parse_policies(input: ParseStream, errors: &mut Vec<Error>) -> Vec<PolicySpec> {
    let mut policies = Vec::new();

    while !input.is_empty() {
        if input.peek(Token![,]) || input.peek(Token![;]) {
            let _ = input.parse::<proc_macro2::TokenTree>();
            continue;
        }
        let fork = input.fork();
        match parse_one_policy(&fork, errors) {
            Ok(policy) => {
                input.advance_to(&fork);
                policies.push(policy);
            }
            Err(e) => {
                errors.push(e);
                input.advance_to(&fork);
                super::recover::skip_policy(input);
            }
        }
    }

    policies
}

fn parse_one_policy(input: ParseStream, errors: &mut Vec<Error>) -> Result<PolicySpec> {
    let policy_kw: Ident = input.parse()?;
    let (bypass, whens) = if policy_kw == "policy" {
        let whens = if input.peek(syn::token::Brace) {
            vec![PolicyWhenSpec::Always]
        } else {
            parse_whens(input)?
        };
        (false, whens)
    } else if policy_kw == "bypass" {
        let whens = if input.peek(syn::token::Brace) {
            vec![PolicyWhenSpec::Always]
        } else {
            parse_whens(input)?
        };
        (true, whens)
    } else {
        const POLICY_DECLS: &[&str] = &["policy", "bypass"];
        return Err(crate::ast_helpers::unknown_ident_error(
            &policy_kw,
            POLICY_DECLS,
            "policy declaration",
        ));
    };

    parse_braced!(input, checks_block);
    let mut checks = Vec::new();

    while !checks_block.is_empty() {
        if checks_block.peek(Token![;]) || checks_block.peek(Token![,]) {
            let _ = checks_block.parse::<proc_macro2::TokenTree>();
            continue;
        }
        let fork = checks_block.fork();
        match parse_policy_effect(&fork, errors) {
            Ok(check) => {
                checks_block.advance_to(&fork);
                checks.push(check);
            }
            Err(e) => {
                errors.push(e);
                checks_block.advance_to(&fork);
                super::recover::skip_item(&checks_block);
            }
        }
    }

    let _ = input.parse::<Token![;]>();

    Ok(PolicySpec {
        bypass,
        whens,
        checks,
    })
}

pub fn parse_field_policies(input: ParseStream, errors: &mut Vec<Error>) -> Vec<FieldPolicySpec> {
    let mut fps = Vec::new();

    while !input.is_empty() {
        if input.peek(Token![,]) || input.peek(Token![;]) {
            let _ = input.parse::<proc_macro2::TokenTree>();
            continue;
        }
        let fork = input.fork();
        match parse_one_field_policy(&fork, errors) {
            Ok(fp) => {
                input.advance_to(&fork);
                fps.push(fp);
            }
            Err(e) => {
                errors.push(e);
                input.advance_to(&fork);
                super::recover::skip_field_policy(input);
            }
        }
    }

    fps
}

fn parse_one_field_policy(input: ParseStream, errors: &mut Vec<Error>) -> Result<FieldPolicySpec> {
    let kw: Ident = input.parse()?;
    if kw != "field" {
        return Err(Error::new_spanned(kw, "expected `field`"));
    }
    let field: Ident = input.parse()?;
    parse_braced!(input, checks_block);
    let mut checks = Vec::new();
    while !checks_block.is_empty() {
        if checks_block.peek(Token![;]) || checks_block.peek(Token![,]) {
            let _ = checks_block.parse::<proc_macro2::TokenTree>();
            continue;
        }
        let fork = checks_block.fork();
        match parse_policy_effect(&fork, errors) {
            Ok(check) => {
                checks_block.advance_to(&fork);
                checks.push(check);
            }
            Err(e) => {
                errors.push(e);
                checks_block.advance_to(&fork);
                super::recover::skip_item(&checks_block);
            }
        }
    }
    let _ = input.parse::<Token![;]>();
    Ok(FieldPolicySpec { field, checks })
}

pub fn parse_policy_effect(
    checks_block: ParseStream,
    errors: &mut Vec<Error>,
) -> Result<PolicyEffectSpec> {
    let auth_ident: Ident = checks_block.parse()?;
    let auth_str = auth_ident.to_string();
    let check = parse_check_stream(checks_block, errors)?;
    require_semi(checks_block, errors, "policy check");
    match auth_str.as_str() {
        "authorize_if" => Ok(PolicyEffectSpec::AuthorizeIf(check)),
        "authorize_unless" => Ok(PolicyEffectSpec::AuthorizeUnless(check)),
        "forbid_if" => Ok(PolicyEffectSpec::ForbidIf(check)),
        "forbid_unless" => Ok(PolicyEffectSpec::ForbidUnless(check)),
        _ => {
            const POLICY_EFFECTS: &[&str] = &[
                "authorize_if",
                "authorize_unless",
                "forbid_if",
                "forbid_unless",
            ];
            Err(crate::ast_helpers::unknown_ident_error(
                &auth_ident,
                POLICY_EFFECTS,
                "policy statement",
            ))
        }
    }
}

pub fn parse_whens(input: ParseStream) -> Result<Vec<PolicyWhenSpec>> {
    let mut whens = Vec::new();

    while !input.peek(syn::token::Brace) && !input.is_empty() {
        let ident: Ident = input.parse()?;
        if ident == "always" {
            whens.push(PolicyWhenSpec::Always);
        } else if ident == "action" {
            let content;
            syn::parenthesized!(content in input);
            let action_ident: Ident = content.parse()?;
            whens.push(PolicyWhenSpec::ActionName(action_ident));
        } else if ident == "action_type" {
            let content;
            syn::parenthesized!(content in input);
            let kind_ident: Ident = content.parse()?;
            let kind = match kind_ident.to_string().as_str() {
                "read" => ActionKind::Read,
                "create" => ActionKind::Create,
                "update" => ActionKind::Update,
                "destroy" => ActionKind::Destroy,
                "generic" => ActionKind::Generic,
                _ => {
                    const ACTION_TYPES: &[&str] =
                        &["read", "create", "update", "destroy", "generic"];
                    return Err(crate::ast_helpers::unknown_ident_error(
                        &kind_ident,
                        ACTION_TYPES,
                        "action type",
                    ));
                }
            };
            whens.push(PolicyWhenSpec::ActionKind(kind));
        } else {
            const WHENS: &[&str] = &["always", "action", "action_type"];
            return Err(crate::ast_helpers::unknown_ident_error(
                &ident,
                WHENS,
                "policy when condition",
            ));
        }

        if input.peek(Token![|]) {
            let _: Token![|] = input.parse()?;
        }
    }

    if whens.is_empty() {
        return Err(input.error("expected policy condition before `{`"));
    }

    Ok(whens)
}

fn parse_check_stream(input: ParseStream, errors: &mut Vec<Error>) -> Result<PolicyCheckExpr> {
    parse_check_or(input, errors)
}

fn parse_check_or(input: ParseStream, errors: &mut Vec<Error>) -> Result<PolicyCheckExpr> {
    let first = parse_check_and(input, errors)?;
    let mut parts = vec![first];
    while input.peek(Token![||]) {
        let _: Token![||] = input.parse()?;
        match parse_check_and(input, errors)? {
            PolicyCheckExpr::Or(sub) => parts.extend(sub),
            other => parts.push(other),
        }
    }
    if parts.len() == 1 {
        Ok(parts.remove(0))
    } else {
        Ok(PolicyCheckExpr::Or(parts))
    }
}

fn parse_check_and(input: ParseStream, errors: &mut Vec<Error>) -> Result<PolicyCheckExpr> {
    let first = parse_check_atom(input, errors)?;
    let mut parts = vec![first];
    while input.peek(Token![&&]) {
        let _: Token![&&] = input.parse()?;
        match parse_check_atom(input, errors)? {
            PolicyCheckExpr::And(sub) => parts.extend(sub),
            other => parts.push(other),
        }
    }
    if parts.len() == 1 {
        Ok(parts.remove(0))
    } else {
        Ok(PolicyCheckExpr::And(parts))
    }
}

fn parse_field_ident_recover(input: ParseStream, errors: &mut Vec<Error>) -> Result<Ident> {
    if input.peek(syn::LitStr) {
        let lit: syn::LitStr = input.parse()?;
        errors.push(Error::new_spanned(
            &lit,
            format!("use bare identifier `{}`, not a quoted string", lit.value()),
        ));
        ident_from_string(&lit.value(), lit.span())
    } else {
        input.parse()
    }
}

fn lit_to_expr_spec(lit: &Lit) -> Result<ExprSpec> {
    match lit {
        Lit::Int(n) => Ok(ExprSpec::LitInt(n.base10_parse()?, n.span())),
        Lit::Float(f) => Ok(ExprSpec::LitFloat(f.base10_parse()?, f.span())),
        Lit::Str(s) => Ok(ExprSpec::LitString(s.value(), s.span())),
        Lit::Bool(b) => Ok(ExprSpec::LitBool(b.value, b.span())),
        other => Err(Error::new_spanned(
            other,
            "unsupported literal in policy check",
        )),
    }
}

fn parse_check_atom(input: ParseStream, errors: &mut Vec<Error>) -> Result<PolicyCheckExpr> {
    if input.peek(syn::token::Paren) {
        let inner;
        syn::parenthesized!(inner in input);
        let check = parse_check_stream(&inner, errors)?;
        if !inner.is_empty() {
            return Err(inner.error("unexpected token inside parenthesized policy check"));
        }
        return Ok(check);
    }

    let ident: Ident = input.parse()?;
    let name = ident.to_string();

    if !input.peek(syn::token::Paren) {
        return match name.as_str() {
            "always" => Ok(PolicyCheckExpr::Always),
            "actor_present" => Ok(PolicyCheckExpr::ActorPresent),
            _ => Err(Error::new_spanned(
                ident,
                "unsupported policy check; expected relates_to, is_nil, actor_eq, actor_present, always, expr(...), &&, or ||",
            )),
        };
    }

    let content;
    syn::parenthesized!(content in input);

    match name.as_str() {
        "expr" => {
            let expr = parse_expr(&content)?;
            if !content.is_empty() {
                return Err(content.error("unexpected token in `expr(...)`"));
            }
            Ok(PolicyCheckExpr::Expr(expr))
        }
        "relates_to" | "relates_to_actor" => {
            let field = parse_field_ident_recover(&content, errors)?;
            if !content.is_empty() {
                return Err(content.error("expected a single field in `relates_to(...)`"));
            }
            Ok(PolicyCheckExpr::RelatesToActor(field))
        }
        "is_nil" => {
            let field = parse_field_ident_recover(&content, errors)?;
            if !content.is_empty() {
                return Err(content.error("expected a single field in `is_nil(...)`"));
            }
            Ok(PolicyCheckExpr::Expr(ExprSpec::Unary {
                op: UnaryOpSpec::IsNil,
                expr: Box::new(ExprSpec::Ref {
                    path: Vec::new(),
                    field,
                }),
                span: ident.span(),
            }))
        }
        "actor_eq" | "actor_attribute_equals" => {
            let attr = parse_field_ident_recover(&content, errors)?;
            if content.peek(Token![=]) {
                let _: Token![=] = content.parse()?;
            } else if content.peek(Token![,]) {
                let _: Token![,] = content.parse()?;
            } else {
                return Err(
                    content.error("expected `actor_eq(attr = value)` or `actor_eq(attr, value)`")
                );
            }
            let value = parse_signed_lit(&content)?;
            if !content.is_empty() {
                return Err(content.error("unexpected token in `actor_eq(...)`"));
            }
            Ok(PolicyCheckExpr::ActorAttributeEquals { attr, value })
        }
        "eq" => {
            let field = parse_field_ident_recover(&content, errors)?;
            if content.peek(Token![=]) {
                let _: Token![=] = content.parse()?;
            } else if content.peek(Token![,]) {
                let _: Token![,] = content.parse()?;
            } else {
                return Err(content.error("expected `eq(field = value)` or `eq(field, value)`"));
            }
            let value = parse_signed_lit(&content)?;
            if !content.is_empty() {
                return Err(content.error("unexpected token in `eq(...)`"));
            }
            let rhs = lit_to_expr_spec(&value)?;
            Ok(PolicyCheckExpr::Expr(ExprSpec::Binary {
                op: BinaryOpSpec::Eq,
                left: Box::new(ExprSpec::Ref {
                    path: Vec::new(),
                    field,
                }),
                right: Box::new(rhs),
                span: ident.span(),
            }))
        }
        _ => {
            const POLICY_CHECKS: &[&str] = &[
                "relates_to",
                "relates_to_actor",
                "is_nil",
                "actor_eq",
                "actor_attribute_equals",
                "eq",
                "expr",
            ];
            Err(crate::ast_helpers::unknown_ident_error(
                &ident,
                POLICY_CHECKS,
                "policy check",
            ))
        }
    }
}

fn parse_signed_lit(input: ParseStream) -> Result<Lit> {
    if input.peek(Token![-]) {
        let _: Token![-] = input.parse()?;
        let int: syn::LitInt = input.parse()?;
        let neg = format!("-{}", int.base10_digits());
        Ok(Lit::Int(syn::LitInt::new(&neg, int.span())))
    } else {
        input.parse()
    }
}
