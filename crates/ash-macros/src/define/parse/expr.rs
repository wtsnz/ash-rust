use syn::ext::IdentExt;
use syn::parse::ParseStream;
use syn::spanned::Spanned;
use syn::{Error, Ident, Lit, Result, Token, Type};

use crate::define::ast::{BinaryOpSpec, BuiltinFnSpec, ExprSpec, UnaryOpSpec};

use super::helpers::ident_from_string;

/// Parses a unified Ash expression directly from a `ParseStream` using Pratt precedence
/// climbing. Supports `^actor(...)`, `^arg(...)`, `^context(...)`, `^tenant`, `^atomic_ref(...)`,
/// infix `in` / `and` / `or` / `<>`, prefix `not`, postfix method sugar, and built-in calls.
pub fn parse_expr(input: ParseStream) -> Result<ExprSpec> {
    parse_or(input)
}

fn peek_keyword(input: ParseStream, kw: &str) -> bool {
    input.fork().parse::<Ident>().is_ok_and(|id| id == kw)
}

fn parse_or(input: ParseStream) -> Result<ExprSpec> {
    let first = parse_and(input)?;
    let mut parts = vec![first];
    let span = parts[0].span();
    while input.peek(Token![||]) || peek_keyword(input, "or") {
        if input.peek(Token![||]) {
            let _: Token![||] = input.parse()?;
        } else {
            let _: Ident = input.parse()?;
        }
        parts.push(parse_and(input)?);
    }
    if parts.len() == 1 {
        Ok(parts.remove(0))
    } else {
        Ok(ExprSpec::Or(parts, span))
    }
}

fn parse_and(input: ParseStream) -> Result<ExprSpec> {
    let first = parse_not(input)?;
    let mut parts = vec![first];
    let span = parts[0].span();
    while input.peek(Token![&&]) || peek_keyword(input, "and") {
        if input.peek(Token![&&]) {
            let _: Token![&&] = input.parse()?;
        } else {
            let _: Ident = input.parse()?;
        }
        parts.push(parse_not(input)?);
    }
    if parts.len() == 1 {
        Ok(parts.remove(0))
    } else {
        Ok(ExprSpec::And(parts, span))
    }
}

fn parse_not(input: ParseStream) -> Result<ExprSpec> {
    if input.peek(Token![!]) {
        let bang: Token![!] = input.parse()?;
        let inner = parse_not(input)?;
        return Ok(ExprSpec::Unary {
            op: UnaryOpSpec::Not,
            expr: Box::new(inner),
            span: bang.span(),
        });
    }
    if peek_keyword(input, "not") {
        let kw: Ident = input.parse()?;
        // Allow `not(x)` as well as `not x`.
        let inner = parse_not(input)?;
        return Ok(ExprSpec::Unary {
            op: UnaryOpSpec::Not,
            expr: Box::new(inner),
            span: kw.span(),
        });
    }
    parse_comparison(input)
}

fn peek_concat_op(input: ParseStream) -> bool {
    input.peek(Token![<]) && input.peek2(Token![>])
}

fn parse_comparison(input: ParseStream) -> Result<ExprSpec> {
    let mut left = parse_concat(input)?;
    loop {
        let (op, span) = if input.peek(Token![==]) {
            let tok: Token![==] = input.parse()?;
            (BinaryOpSpec::Eq, tok.span())
        } else if input.peek(Token![!=]) {
            let tok: Token![!=] = input.parse()?;
            (BinaryOpSpec::Ne, tok.span())
        } else if input.peek(Token![<=]) {
            let tok: Token![<=] = input.parse()?;
            (BinaryOpSpec::Lte, tok.span())
        } else if input.peek(Token![>=]) {
            let tok: Token![>=] = input.parse()?;
            (BinaryOpSpec::Gte, tok.span())
        } else if input.peek(Token![<]) && !peek_concat_op(input) {
            let tok: Token![<] = input.parse()?;
            (BinaryOpSpec::Lt, tok.span())
        } else if input.peek(Token![>]) {
            let tok: Token![>] = input.parse()?;
            (BinaryOpSpec::Gt, tok.span())
        } else if input.peek(Token![in]) {
            let tok: Token![in] = input.parse()?;
            (BinaryOpSpec::In, tok.span())
        } else {
            break;
        };
        let right = parse_concat(input)?;
        left = ExprSpec::Binary {
            op,
            left: Box::new(left),
            right: Box::new(right),
            span,
        };
    }
    Ok(left)
}

fn parse_concat(input: ParseStream) -> Result<ExprSpec> {
    let mut left = parse_additive(input)?;
    while peek_concat_op(input) {
        let lt: Token![<] = input.parse()?;
        let _: Token![>] = input.parse()?;
        let right = parse_additive(input)?;
        left = ExprSpec::Binary {
            op: BinaryOpSpec::Concat,
            left: Box::new(left),
            right: Box::new(right),
            span: lt.span(),
        };
    }
    Ok(left)
}

fn parse_additive(input: ParseStream) -> Result<ExprSpec> {
    let mut left = parse_multiplicative(input)?;
    loop {
        let (op, span) = if input.peek(Token![+]) {
            let tok: Token![+] = input.parse()?;
            (BinaryOpSpec::Add, tok.span())
        } else if input.peek(Token![-]) {
            let tok: Token![-] = input.parse()?;
            (BinaryOpSpec::Sub, tok.span())
        } else {
            break;
        };
        let right = parse_multiplicative(input)?;
        left = ExprSpec::Binary {
            op,
            left: Box::new(left),
            right: Box::new(right),
            span,
        };
    }
    Ok(left)
}

fn parse_multiplicative(input: ParseStream) -> Result<ExprSpec> {
    let mut left = parse_unary(input)?;
    loop {
        let (op, span) = if input.peek(Token![*]) {
            let tok: Token![*] = input.parse()?;
            (BinaryOpSpec::Mul, tok.span())
        } else if input.peek(Token![/]) {
            let tok: Token![/] = input.parse()?;
            (BinaryOpSpec::Div, tok.span())
        } else if input.peek(Token![%]) {
            let tok: Token![%] = input.parse()?;
            (BinaryOpSpec::Rem, tok.span())
        } else {
            break;
        };
        let right = parse_unary(input)?;
        left = ExprSpec::Binary {
            op,
            left: Box::new(left),
            right: Box::new(right),
            span,
        };
    }
    Ok(left)
}

fn parse_unary(input: ParseStream) -> Result<ExprSpec> {
    if input.peek(Token![-]) {
        let minus: Token![-] = input.parse()?;
        // Fold negative integer/float literals directly so `-5` is `LitInt(-5)`.
        if input.peek(syn::LitInt) {
            let lit: syn::LitInt = input.parse()?;
            let raw = format!("-{}", lit.base10_digits());
            let val = raw.parse::<i64>().map_err(|e| Error::new(lit.span(), e))?;
            return Ok(ExprSpec::LitInt(val, minus.span()));
        }
        if input.peek(syn::LitFloat) {
            let lit: syn::LitFloat = input.parse()?;
            let val = lit.base10_parse::<f64>()?;
            return Ok(ExprSpec::LitFloat(-val, minus.span()));
        }
        let inner = parse_unary(input)?;
        return Ok(ExprSpec::Unary {
            op: UnaryOpSpec::Neg,
            expr: Box::new(inner),
            span: minus.span(),
        });
    }
    parse_postfix(input)
}

fn parse_postfix(input: ParseStream) -> Result<ExprSpec> {
    let mut expr = parse_primary(input)?;
    while input.peek(Token![.]) {
        let dot: Token![.] = input.parse()?;
        let member: Ident = input.call(Ident::parse_any)?;
        if input.peek(syn::token::Paren) {
            let args_stream;
            syn::parenthesized!(args_stream in input);
            let args = parse_arg_list(&args_stream)?;
            expr = apply_method_sugar(expr, member, args, dot.span())?;
        } else {
            // Dotted field reference: `author.org.name`.
            match expr {
                ExprSpec::Ref {
                    mut path,
                    field: prev,
                } => {
                    path.push(prev);
                    expr = ExprSpec::Ref {
                        path,
                        field: member,
                    };
                }
                other => {
                    return Err(Error::new_spanned(
                        member,
                        format!(
                            "dotted field path `.` can only follow a field or relationship name, not `{other:?}`"
                        ),
                    ));
                }
            }
        }
    }
    Ok(expr)
}

fn apply_method_sugar(
    recv: ExprSpec,
    method: Ident,
    mut args: Vec<ExprSpec>,
    span: proc_macro2::Span,
) -> Result<ExprSpec> {
    let name = method.to_string();
    let expect_arity = |want: usize, got: usize| -> Result<()> {
        if got != want {
            Err(Error::new_spanned(
                &method,
                format!("`.{name}()` expects {want} argument(s), got {got}"),
            ))
        } else {
            Ok(())
        }
    };
    match name.as_str() {
        "is_nil" => {
            expect_arity(0, args.len())?;
            Ok(ExprSpec::Unary {
                op: UnaryOpSpec::IsNil,
                expr: Box::new(recv),
                span: method.span(),
            })
        }
        "eq" => {
            expect_arity(1, args.len())?;
            Ok(ExprSpec::Binary {
                op: BinaryOpSpec::Eq,
                left: Box::new(recv),
                right: Box::new(args.remove(0)),
                span: method.span(),
            })
        }
        "ne" => {
            expect_arity(1, args.len())?;
            Ok(ExprSpec::Binary {
                op: BinaryOpSpec::Ne,
                left: Box::new(recv),
                right: Box::new(args.remove(0)),
                span: method.span(),
            })
        }
        "lt" => {
            expect_arity(1, args.len())?;
            Ok(ExprSpec::Binary {
                op: BinaryOpSpec::Lt,
                left: Box::new(recv),
                right: Box::new(args.remove(0)),
                span: method.span(),
            })
        }
        "lte" => {
            expect_arity(1, args.len())?;
            Ok(ExprSpec::Binary {
                op: BinaryOpSpec::Lte,
                left: Box::new(recv),
                right: Box::new(args.remove(0)),
                span: method.span(),
            })
        }
        "gt" => {
            expect_arity(1, args.len())?;
            Ok(ExprSpec::Binary {
                op: BinaryOpSpec::Gt,
                left: Box::new(recv),
                right: Box::new(args.remove(0)),
                span: method.span(),
            })
        }
        "gte" => {
            expect_arity(1, args.len())?;
            Ok(ExprSpec::Binary {
                op: BinaryOpSpec::Gte,
                left: Box::new(recv),
                right: Box::new(args.remove(0)),
                span: method.span(),
            })
        }
        "is_distinct_from" => {
            expect_arity(1, args.len())?;
            Ok(ExprSpec::Binary {
                op: BinaryOpSpec::IsDistinctFrom,
                left: Box::new(recv),
                right: Box::new(args.remove(0)),
                span: method.span(),
            })
        }
        "is_not_distinct_from" => {
            expect_arity(1, args.len())?;
            Ok(ExprSpec::Binary {
                op: BinaryOpSpec::IsNotDistinctFrom,
                left: Box::new(recv),
                right: Box::new(args.remove(0)),
                span: method.span(),
            })
        }
        "has" => {
            expect_arity(1, args.len())?;
            Ok(ExprSpec::Binary {
                op: BinaryOpSpec::Has,
                left: Box::new(recv),
                right: Box::new(args.remove(0)),
                span: method.span(),
            })
        }
        "in_list" => {
            expect_arity(1, args.len())?;
            Ok(ExprSpec::Binary {
                op: BinaryOpSpec::In,
                left: Box::new(recv),
                right: Box::new(args.remove(0)),
                span: method.span(),
            })
        }
        "contains" => {
            expect_arity(1, args.len())?;
            Ok(ExprSpec::Call {
                func: BuiltinFnSpec::Contains,
                args: vec![recv, args.remove(0)],
                span: method.span(),
            })
        }
        "starts_with" => {
            expect_arity(1, args.len())?;
            Ok(ExprSpec::Call {
                func: BuiltinFnSpec::StartsWith,
                args: vec![recv, args.remove(0)],
                span: method.span(),
            })
        }
        "ends_with" => {
            expect_arity(1, args.len())?;
            Ok(ExprSpec::Call {
                func: BuiltinFnSpec::EndsWith,
                args: vec![recv, args.remove(0)],
                span: method.span(),
            })
        }
        "like" => {
            expect_arity(1, args.len())?;
            Ok(ExprSpec::Call {
                func: BuiltinFnSpec::Like,
                args: vec![recv, args.remove(0)],
                span: method.span(),
            })
        }
        "ilike" => {
            expect_arity(1, args.len())?;
            Ok(ExprSpec::Call {
                func: BuiltinFnSpec::ILike,
                args: vec![recv, args.remove(0)],
                span: method.span(),
            })
        }
        "lower" => {
            expect_arity(0, args.len())?;
            Ok(ExprSpec::Call {
                func: BuiltinFnSpec::Lower,
                args: vec![recv],
                span,
            })
        }
        "upper" => {
            expect_arity(0, args.len())?;
            Ok(ExprSpec::Call {
                func: BuiltinFnSpec::Upper,
                args: vec![recv],
                span,
            })
        }
        "trim" => {
            expect_arity(0, args.len())?;
            Ok(ExprSpec::Call {
                func: BuiltinFnSpec::Trim,
                args: vec![recv],
                span,
            })
        }
        "string_length" => {
            expect_arity(0, args.len())?;
            Ok(ExprSpec::Call {
                func: BuiltinFnSpec::StringLength,
                args: vec![recv],
                span,
            })
        }
        "length" => {
            expect_arity(0, args.len())?;
            Ok(ExprSpec::Call {
                func: BuiltinFnSpec::Length,
                args: vec![recv],
                span,
            })
        }
        _ => Err(Error::new_spanned(
            method,
            format!("unsupported method `.{name}(...)` in expression"),
        )),
    }
}

fn in_parens<T>(input: ParseStream, f: impl FnOnce(ParseStream) -> Result<T>) -> Result<T> {
    let inner;
    syn::parenthesized!(inner in input);
    let res = f(&inner);
    if res.is_err() {
        let _ = inner.parse::<proc_macro2::TokenStream>();
    }
    res
}

fn in_brackets<T>(input: ParseStream, f: impl FnOnce(ParseStream) -> Result<T>) -> Result<T> {
    let inner;
    syn::bracketed!(inner in input);
    let res = f(&inner);
    if res.is_err() {
        let _ = inner.parse::<proc_macro2::TokenStream>();
    }
    res
}

fn parse_primary(input: ParseStream) -> Result<ExprSpec> {
    // 1. Template prefix: `^actor(...)`, `^arg(...)`, `^context(...)`, `^tenant`, `^atomic_ref(...)`.
    if input.peek(Token![^]) {
        return parse_template(input);
    }

    // 2. Parenthesized expression.
    if input.peek(syn::token::Paren) {
        return in_parens(input, |inner| {
            let expr = parse_expr(inner)?;
            if !inner.is_empty() {
                return Err(inner.error("unexpected token inside parenthesized expression"));
            }
            Ok(expr)
        });
    }

    // 3. Array literal `[a, b, c]`.
    if input.peek(syn::token::Bracket) {
        let span = input.span();
        let items = in_brackets(input, parse_arg_list)?;
        return Ok(ExprSpec::Array(items, span));
    }

    // 4. `if(cond, then, else)` / `if(cond, then)` (Rust keyword).
    if input.peek(Token![if]) {
        let kw: Token![if] = input.parse()?;
        let mut args = in_parens(input, parse_arg_list)?;
        return match args.len() {
            2 => {
                let then_expr = args.remove(1);
                let cond = args.remove(0);
                Ok(ExprSpec::If {
                    cond: Box::new(cond),
                    then_expr: Box::new(then_expr),
                    else_expr: Box::new(ExprSpec::Null(kw.span())),
                    span: kw.span(),
                })
            }
            3 => {
                let else_expr = args.remove(2);
                let then_expr = args.remove(1);
                let cond = args.remove(0);
                Ok(ExprSpec::If {
                    cond: Box::new(cond),
                    then_expr: Box::new(then_expr),
                    else_expr: Box::new(else_expr),
                    span: kw.span(),
                })
            }
            got => Err(Error::new(
                kw.span(),
                format!("`if` expects 2 or 3 arguments, got {got}"),
            )),
        };
    }

    // 5. `type(expr, Type)` (Rust keyword).
    if input.peek(Token![type]) {
        let kw: Token![type] = input.parse()?;
        return in_parens(input, |args_stream| {
            let inner = parse_expr(args_stream)?;
            let _: Token![,] = args_stream.parse()?;
            let ty: Type = args_stream.parse()?;
            if args_stream.peek(Token![,]) {
                let _: Token![,] = args_stream.parse()?;
            }
            if !args_stream.is_empty() {
                return Err(args_stream.error("unexpected token in `type(expr, Type)`"));
            }
            Ok(ExprSpec::Cast {
                expr: Box::new(inner),
                ty,
                span: kw.span(),
            })
        });
    }

    // 6. Literals (`true`, `false`, int, float, string).
    if input.peek(Lit) {
        let lit: Lit = input.parse()?;
        return match lit {
            Lit::Int(n) => Ok(ExprSpec::LitInt(n.base10_parse()?, n.span())),
            Lit::Float(f) => Ok(ExprSpec::LitFloat(f.base10_parse()?, f.span())),
            Lit::Str(s) => Ok(ExprSpec::LitString(s.value(), s.span())),
            Lit::Bool(b) => Ok(ExprSpec::LitBool(b.value, b.span())),
            other => Err(Error::new_spanned(
                other,
                "unsupported literal in expression",
            )),
        };
    }

    // 7. Identifiers, function calls, `null`/`nil`, or `::`-qualified Rust value paths (`Enum::Variant`, `Self::field`).
    if input.peek(Ident) || input.peek(Token![Self]) || input.peek(Token![::]) {
        // Check for `::`-qualified path first (e.g. `ReservationStatus::Active`, `Self::archived_at`).
        let fork = input.fork();
        if let Ok(path) = fork.parse::<syn::Path>()
            && path.segments.len() >= 2
            && !fork.peek(syn::token::Paren)
        {
            input.parse::<syn::Path>()?;
            if path.segments.len() == 2 && path.segments[0].ident == "Self" {
                let field = path.segments[1].ident.clone();
                return Ok(ExprSpec::Ref {
                    path: Vec::new(),
                    field,
                });
            }
            return Ok(ExprSpec::RustValue(path));
        }

        let ident: Ident = input.parse()?;
        if input.peek(syn::token::Paren) {
            return parse_call(ident, input);
        }
        return match ident.to_string().as_str() {
            "null" | "nil" => Ok(ExprSpec::Null(ident.span())),
            _ => Ok(ExprSpec::Ref {
                path: Vec::new(),
                field: ident,
            }),
        };
    }

    Err(input.error("expected expression"))
}

fn parse_template(input: ParseStream) -> Result<ExprSpec> {
    let caret: Token![^] = input.parse()?;
    let kind: Ident = input.parse()?;
    match kind.to_string().as_str() {
        "actor" => {
            let content;
            syn::parenthesized!(content in input);
            let path = parse_dotted_path(&content)?;
            Ok(ExprSpec::Actor(path, caret.span()))
        }
        "arg" => {
            let content;
            syn::parenthesized!(content in input);
            let name = parse_name_or_str(&content)?;
            if !content.is_empty() {
                return Err(content.error("unexpected token in `^arg(...)`"));
            }
            Ok(ExprSpec::Arg { name })
        }
        "context" => {
            let content;
            syn::parenthesized!(content in input);
            let path = parse_dotted_path(&content)?;
            Ok(ExprSpec::Context(path, caret.span()))
        }
        "tenant" => {
            if input.peek(syn::token::Paren) {
                let content;
                syn::parenthesized!(content in input);
                if !content.is_empty() {
                    return Err(content.error("`^tenant` takes no arguments"));
                }
            }
            Ok(ExprSpec::Tenant(caret.span()))
        }
        "atomic_ref" => {
            let content;
            syn::parenthesized!(content in input);
            let field = parse_name_or_str(&content)?;
            if !content.is_empty() {
                return Err(content.error("unexpected token in `^atomic_ref(...)`"));
            }
            Ok(ExprSpec::AtomicRef(field, caret.span()))
        }
        other => Err(Error::new_spanned(
            kind,
            format!(
                "unknown template `^{other}`; expected `^actor(...)`, `^arg(...)`, `^context(...)`, `^tenant`, or `^atomic_ref(...)`"
            ),
        )),
    }
}

fn parse_dotted_path(input: ParseStream) -> Result<Vec<Ident>> {
    let first = parse_name_or_str(input)?;
    let mut path = vec![first];
    while input.peek(Token![.]) {
        let _: Token![.] = input.parse()?;
        path.push(input.call(Ident::parse_any)?);
    }
    if !input.is_empty() {
        return Err(input.error("unexpected token in template path"));
    }
    Ok(path)
}

fn parse_name_or_str(input: ParseStream) -> Result<Ident> {
    if input.peek(syn::LitStr) {
        let s: syn::LitStr = input.parse()?;
        ident_from_string(&s.value(), s.span())
    } else {
        input.call(Ident::parse_any)
    }
}

fn parse_call(func: Ident, input: ParseStream) -> Result<ExprSpec> {
    in_parens(input, |args_stream| parse_call_inner(func, args_stream))
}

fn parse_call_inner(func: Ident, args_stream: ParseStream) -> Result<ExprSpec> {
    let span = func.span();
    let name = func.to_string();

    match name.as_str() {
        // Deprecated bare `arg(name)` alias kept for backwards compatibility (§10 #4).
        "arg" => {
            let arg_name = parse_name_or_str(args_stream)?;
            if !args_stream.is_empty() {
                return Err(args_stream.error("`arg(...)` expects a single argument name"));
            }
            Ok(ExprSpec::Arg { name: arg_name })
        }
        "fragment" => {
            let path: syn::Path = args_stream.parse()?;
            if !args_stream.is_empty() {
                return Err(args_stream.error("expected `fragment(CONST_SQL_FRAGMENT)`"));
            }
            Ok(ExprSpec::Fragment(path, span))
        }
        "custom" => Err(Error::new_spanned(
            func,
            "nested `custom(...)` is not allowed inside expressions; define a separate custom calculation and reference it by name",
        )),
        "exists" => {
            let path = parse_rel_path_prefix(args_stream)?;
            let _: Token![,] = args_stream.parse()?;
            let predicate = parse_expr(args_stream)?;
            if args_stream.peek(Token![,]) {
                let _: Token![,] = args_stream.parse()?;
            }
            if !args_stream.is_empty() {
                return Err(args_stream.error("unexpected token in `exists(path, predicate)`"));
            }
            Ok(ExprSpec::Exists {
                path,
                predicate: Box::new(predicate),
                span,
            })
        }
        "parent" => {
            let inner = parse_expr(args_stream)?;
            if !args_stream.is_empty() {
                return Err(args_stream.error("`parent(...)` expects 1 expression"));
            }
            Ok(ExprSpec::Parent {
                expr: Box::new(inner),
                span,
            })
        }
        "is_nil" => {
            let mut args = parse_arg_list(args_stream)?;
            check_arity(&func, &args, 1, 1)?;
            Ok(ExprSpec::Unary {
                op: UnaryOpSpec::IsNil,
                expr: Box::new(args.remove(0)),
                span,
            })
        }
        "is_distinct_from" => {
            let mut args = parse_arg_list(args_stream)?;
            check_arity(&func, &args, 2, 2)?;
            let right = args.remove(1);
            let left = args.remove(0);
            Ok(ExprSpec::Binary {
                op: BinaryOpSpec::IsDistinctFrom,
                left: Box::new(left),
                right: Box::new(right),
                span,
            })
        }
        "is_not_distinct_from" => {
            let mut args = parse_arg_list(args_stream)?;
            check_arity(&func, &args, 2, 2)?;
            let right = args.remove(1);
            let left = args.remove(0);
            Ok(ExprSpec::Binary {
                op: BinaryOpSpec::IsNotDistinctFrom,
                left: Box::new(left),
                right: Box::new(right),
                span,
            })
        }
        "has" => {
            let mut args = parse_arg_list(args_stream)?;
            check_arity(&func, &args, 2, 2)?;
            let right = args.remove(1);
            let left = args.remove(0);
            Ok(ExprSpec::Binary {
                op: BinaryOpSpec::Has,
                left: Box::new(left),
                right: Box::new(right),
                span,
            })
        }
        "rem" => {
            let mut args = parse_arg_list(args_stream)?;
            check_arity(&func, &args, 2, 2)?;
            let right = args.remove(1);
            let left = args.remove(0);
            Ok(ExprSpec::Binary {
                op: BinaryOpSpec::Rem,
                left: Box::new(left),
                right: Box::new(right),
                span,
            })
        }
        "if_else" => {
            let mut args = parse_arg_list(args_stream)?;
            if args.len() != 3 {
                return Err(Error::new_spanned(
                    func,
                    "if_else expects 3 arguments: (condition, then_expr, else_expr)",
                ));
            }
            let else_expr = args.remove(2);
            let then_expr = args.remove(1);
            let cond = args.remove(0);
            Ok(ExprSpec::If {
                cond: Box::new(cond),
                then_expr: Box::new(then_expr),
                else_expr: Box::new(else_expr),
                span,
            })
        }
        "coalesce" => {
            let args = parse_arg_list(args_stream)?;
            check_arity(&func, &args, 1, usize::MAX)?;
            Ok(ExprSpec::Call {
                func: BuiltinFnSpec::Coalesce,
                args,
                span,
            })
        }
        "lower" | "string_downcase" => {
            let args = parse_arg_list(args_stream)?;
            check_arity(&func, &args, 1, 1)?;
            Ok(ExprSpec::Call {
                func: BuiltinFnSpec::Lower,
                args,
                span,
            })
        }
        "upper" | "string_upcase" => {
            let args = parse_arg_list(args_stream)?;
            check_arity(&func, &args, 1, 1)?;
            Ok(ExprSpec::Call {
                func: BuiltinFnSpec::Upper,
                args,
                span,
            })
        }
        "trim" | "string_trim" => {
            let args = parse_arg_list(args_stream)?;
            check_arity(&func, &args, 1, 1)?;
            Ok(ExprSpec::Call {
                func: BuiltinFnSpec::Trim,
                args,
                span,
            })
        }
        "string_length" => {
            let args = parse_arg_list(args_stream)?;
            check_arity(&func, &args, 1, 1)?;
            Ok(ExprSpec::Call {
                func: BuiltinFnSpec::StringLength,
                args,
                span,
            })
        }
        "length" => {
            let args = parse_arg_list(args_stream)?;
            check_arity(&func, &args, 1, 1)?;
            Ok(ExprSpec::Call {
                func: BuiltinFnSpec::Length,
                args,
                span,
            })
        }
        "concat" => {
            let args = parse_arg_list(args_stream)?;
            check_arity(&func, &args, 1, usize::MAX)?;
            Ok(ExprSpec::Call {
                func: BuiltinFnSpec::Concat,
                args,
                span,
            })
        }
        "string_join" => {
            let mut args = parse_arg_list(args_stream)?;
            check_arity(&func, &args, 1, 2)?;
            let sep = if args.len() == 2 {
                args.remove(1)
            } else {
                ExprSpec::LitString(String::new(), span)
            };
            let items = match args.remove(0) {
                ExprSpec::Array(items, _) => items,
                other => {
                    return Err(Error::new(
                        other.span(),
                        "`string_join` expects an array literal `[a, b, ...]` as its first argument",
                    ));
                }
            };
            let mut call_args = vec![sep];
            call_args.extend(items);
            Ok(ExprSpec::Call {
                func: BuiltinFnSpec::StringJoin,
                args: call_args,
                span,
            })
        }
        "contains" => {
            let args = parse_arg_list(args_stream)?;
            check_arity(&func, &args, 2, 2)?;
            Ok(ExprSpec::Call {
                func: BuiltinFnSpec::Contains,
                args,
                span,
            })
        }
        "starts_with" | "string_starts_with" => {
            let args = parse_arg_list(args_stream)?;
            check_arity(&func, &args, 2, 2)?;
            Ok(ExprSpec::Call {
                func: BuiltinFnSpec::StartsWith,
                args,
                span,
            })
        }
        "ends_with" | "string_ends_with" => {
            let args = parse_arg_list(args_stream)?;
            check_arity(&func, &args, 2, 2)?;
            Ok(ExprSpec::Call {
                func: BuiltinFnSpec::EndsWith,
                args,
                span,
            })
        }
        "like" => {
            let args = parse_arg_list(args_stream)?;
            check_arity(&func, &args, 2, 2)?;
            Ok(ExprSpec::Call {
                func: BuiltinFnSpec::Like,
                args,
                span,
            })
        }
        "ilike" => {
            let args = parse_arg_list(args_stream)?;
            check_arity(&func, &args, 2, 2)?;
            Ok(ExprSpec::Call {
                func: BuiltinFnSpec::ILike,
                args,
                span,
            })
        }
        "now" => {
            let args = parse_arg_list(args_stream)?;
            check_arity(&func, &args, 0, 0)?;
            Ok(ExprSpec::Call {
                func: BuiltinFnSpec::Now,
                args,
                span,
            })
        }
        "today" => {
            let args = parse_arg_list(args_stream)?;
            check_arity(&func, &args, 0, 0)?;
            Ok(ExprSpec::Call {
                func: BuiltinFnSpec::Today,
                args,
                span,
            })
        }
        _ => {
            const KNOWN_FUNCS: &[&str] = &[
                "is_nil",
                "is_distinct_from",
                "is_not_distinct_from",
                "coalesce",
                "if_else",
                "lower",
                "string_downcase",
                "upper",
                "string_upcase",
                "trim",
                "string_trim",
                "string_length",
                "length",
                "concat",
                "string_join",
                "contains",
                "starts_with",
                "string_starts_with",
                "ends_with",
                "string_ends_with",
                "like",
                "ilike",
                "has",
                "rem",
                "now",
                "today",
                "exists",
                "parent",
                "fragment",
                "arg",
            ];
            Err(crate::ast_helpers::unknown_ident_error(
                &func,
                KNOWN_FUNCS,
                "expression function",
            ))
        }
    }
}

fn parse_rel_path_prefix(input: ParseStream) -> Result<Vec<Ident>> {
    if input.peek(syn::token::Bracket) {
        let inner;
        syn::bracketed!(inner in input);
        let mut path = Vec::new();
        while !inner.is_empty() {
            path.push(inner.parse::<Ident>()?);
            if inner.peek(Token![,]) {
                let _: Token![,] = inner.parse()?;
            }
        }
        if path.is_empty() {
            return Err(Error::new(
                input.span(),
                "`exists` requires a non-empty relationship path",
            ));
        }
        Ok(path)
    } else {
        let mut path = vec![input.parse::<Ident>()?];
        while input.peek(Token![.]) {
            let _: Token![.] = input.parse()?;
            path.push(input.parse::<Ident>()?);
        }
        Ok(path)
    }
}

fn parse_arg_list(input: ParseStream) -> Result<Vec<ExprSpec>> {
    let mut args = Vec::new();
    while !input.is_empty() {
        args.push(parse_expr(input)?);
        if input.peek(Token![,]) {
            let _: Token![,] = input.parse()?;
        } else {
            break;
        }
    }
    if !input.is_empty() {
        return Err(input.error("expected `,` between arguments"));
    }
    Ok(args)
}

fn check_arity(func: &Ident, args: &[ExprSpec], min: usize, max: usize) -> Result<()> {
    let got = args.len();
    if got < min || got > max {
        let expected = if min == max {
            format!("{min}")
        } else if max == usize::MAX {
            format!("at least {min}")
        } else {
            format!("{min}..={max}")
        };
        return Err(Error::new_spanned(
            func,
            format!("`{func}` expects {expected} argument(s), got {got}"),
        ));
    }
    Ok(())
}
