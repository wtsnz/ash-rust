use syn::parse::discouraged::Speculative;
use syn::parse::{Parse, ParseStream};
use syn::{Error, Ident, Result, Token, Type};

use crate::define::ast::{
    ArgumentSpec, BuiltinFnSpec, CalculationBodySpec, CalculationSpec, ExprSpec,
};

use super::expr::parse_expr;
use super::helpers::ident_from_string;

pub fn parse_calculations(input: ParseStream, errors: &mut Vec<Error>) -> Vec<CalculationSpec> {
    let mut calcs = Vec::new();
    while !input.is_empty() {
        if input.peek(Token![,]) || input.peek(Token![;]) {
            let _ = input.parse::<proc_macro2::TokenTree>();
            continue;
        }
        let fork = input.fork();
        match parse_one_calculation(&fork, errors) {
            Ok(calc) => {
                input.advance_to(&fork);
                calcs.push(calc);
            }
            Err(e) => {
                errors.push(e);
                input.advance_to(&fork);
                super::recover::skip_item(input);
            }
        }
    }
    calcs
}

fn parse_one_calculation(input: ParseStream, errors: &mut Vec<Error>) -> Result<CalculationSpec> {
    let outer_attrs = input.call(syn::Attribute::parse_outer)?;
    let ident: Ident = input.parse()?;
    let mut arguments = Vec::new();
    if input.peek(syn::token::Paren) {
        let args_content;
        syn::parenthesized!(args_content in input);
        while !args_content.is_empty() {
            let outer_attrs = args_content.call(syn::Attribute::parse_outer)?;
            let arg_ident: Ident = args_content.parse()?;
            let _: Token![:] = args_content.parse()?;
            let arg_ty: Type = args_content.parse()?;
            arguments.push(ArgumentSpec {
                outer_attrs,
                name: arg_ident,
                ty: arg_ty,
                allow_nil: false,
                default: None,
            });
            if args_content.peek(Token![,]) {
                let _: Token![,] = args_content.parse()?;
            }
        }
    }
    let _: Token![:] = input.parse()?;
    let ty: Type = input.parse()?;
    let mut dependencies = None;
    let mut declassify = false;
    if input.peek(syn::token::Bracket) {
        let options;
        syn::bracketed!(options in input);
        while !options.is_empty() {
            let option: Ident = options.parse()?;
            match option.to_string().as_str() {
                "declassify" if !declassify => declassify = true,
                "depends_on" if dependencies.is_none() => {
                    let fields;
                    syn::bracketed!(fields in options);
                    dependencies = Some(
                        fields
                            .parse_terminated(Ident::parse, Token![,])?
                            .into_iter()
                            .collect(),
                    );
                }
                _ => {
                    return Err(Error::new_spanned(
                        option,
                        "expected `declassify` or `depends_on [fields]`, without duplicates",
                    ));
                }
            }
            if !options.is_empty() {
                let _: Token![,] = options.parse()?;
            }
        }
    }
    let _: Token![=] = input.parse()?;

    let expr = if input.peek(syn::LitStr) {
        // Legacy helpful diagnostic for quoted `"string_length(subject)"`, while still allowing
        // normal string literal expressions like `"hello" <> name`.
        let fork = input.fork();
        let lit: syn::LitStr = fork.parse()?;
        let val = lit.value();
        if (fork.peek(Token![;]) || fork.peek(Token![,]) || fork.is_empty())
            && let Some(stripped) = val
                .strip_prefix("string_length(")
                .and_then(|s| s.strip_suffix(')'))
        {
            input.advance_to(&fork);
            errors.push(Error::new_spanned(
                &lit,
                "use unquoted `string_length(subject)`, not a quoted string",
            ));
            let field = ident_from_string(stripped.trim(), lit.span())?;
            CalculationBodySpec::Expr(ExprSpec::Call {
                func: BuiltinFnSpec::StringLength,
                args: vec![ExprSpec::Ref {
                    path: Vec::new(),
                    field,
                }],
                span: lit.span(),
            })
        } else {
            CalculationBodySpec::Expr(parse_expr(input)?)
        }
    } else if is_top_level_custom(input) {
        let _kw: Ident = input.parse()?;
        let content;
        syn::parenthesized!(content in input);
        let path: syn::Path = content.parse()?;
        if !content.is_empty() {
            return Err(content.error("expected `custom(function_path)`"));
        }
        CalculationBodySpec::Custom(path)
    } else {
        CalculationBodySpec::Expr(parse_expr(input)?)
    };

    if input.peek(Token![,]) {
        errors.push(Error::new(
            input.span(),
            "use `;` after calculation, not `,`",
        ));
        let _: Token![,] = input.parse()?;
    } else if input.peek(Token![;]) {
        let _: Token![;] = input.parse()?;
    } else {
        errors.push(Error::new(input.span(), "expected `;` after calculation"));
    }

    Ok(CalculationSpec {
        outer_attrs,
        ident,
        arguments,
        ty,
        expr,
        dependencies,
        declassify,
    })
}

fn is_top_level_custom(input: ParseStream) -> bool {
    fn check(fork: ParseStream) -> syn::Result<bool> {
        let kw: Ident = fork.parse()?;
        if kw != "custom" || !fork.peek(syn::token::Paren) {
            return Ok(false);
        }
        let _content;
        syn::parenthesized!(_content in fork);
        Ok(fork.peek(Token![;]) || fork.peek(Token![,]) || fork.is_empty())
    }
    check(&input.fork()).unwrap_or(false)
}
