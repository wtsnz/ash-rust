use proc_macro2::TokenStream;
use quote::{quote, quote_spanned};

use crate::ast_helpers::argument_attr_type;
use crate::define::ast::{BinaryOpSpec, BuiltinFnSpec, ExprSpec, UnaryOpSpec};

/// Emits tokens constructing an owned `::ash_core::Expr`.
pub fn expr_to_tokens(expr: &ExprSpec) -> TokenStream {
    match expr {
        ExprSpec::LitInt(n, span) => {
            quote_spanned! { *span => ::ash_core::Expr::Lit(::ash_core::Value::Int(#n)) }
        }
        ExprSpec::LitFloat(f, span) => {
            quote_spanned! { *span => ::ash_core::Expr::Lit(::ash_core::Value::Float(#f)) }
        }
        ExprSpec::LitString(s, span) => {
            quote_spanned! { *span => ::ash_core::Expr::Lit(::ash_core::Value::String(::std::string::String::from(#s))) }
        }
        ExprSpec::LitBool(b, span) => {
            quote_spanned! { *span => ::ash_core::Expr::Lit(::ash_core::Value::Bool(#b)) }
        }
        ExprSpec::Null(span) => {
            quote_spanned! { *span => ::ash_core::Expr::Lit(::ash_core::Value::Null) }
        }
        ExprSpec::Array(items, span) => {
            // If every item is a literal, emit `Expr::Lit(Value::Array(...))` so SQL `IN`
            // lowering sees a literal array directly.
            let mut lit_items = Vec::with_capacity(items.len());
            let mut all_lit = true;
            for item in items {
                match item {
                    ExprSpec::LitInt(n, s) => {
                        lit_items.push(quote_spanned! { *s => ::ash_core::Value::Int(#n) });
                    }
                    ExprSpec::LitFloat(f, s) => {
                        lit_items.push(quote_spanned! { *s => ::ash_core::Value::Float(#f) });
                    }
                    ExprSpec::LitString(v, s) => {
                        lit_items.push(quote_spanned! { *s => ::ash_core::Value::String(::std::string::String::from(#v)) });
                    }
                    ExprSpec::LitBool(b, s) => {
                        lit_items.push(quote_spanned! { *s => ::ash_core::Value::Bool(#b) });
                    }
                    ExprSpec::Null(s) => {
                        lit_items.push(quote_spanned! { *s => ::ash_core::Value::Null });
                    }
                    ExprSpec::RustValue(path) => {
                        lit_items.push(quote_spanned! { syn::spanned::Spanned::span(path) => ::ash_core::Value::from(#path) });
                    }
                    _ => {
                        all_lit = false;
                        break;
                    }
                }
            }
            if all_lit {
                quote_spanned! { *span => ::ash_core::Expr::Lit(::ash_core::Value::Array(::std::vec![#(#lit_items),*])) }
            } else {
                quote_spanned! { *span => compile_error!("array literals in expressions may only contain literal values") }
            }
        }
        ExprSpec::RustValue(path) => {
            let span = syn::spanned::Spanned::span(path);
            quote_spanned! { span => ::ash_core::Expr::Lit(::ash_core::Value::from(#path)) }
        }
        ExprSpec::Ref { path, field } => {
            let field_str = field.to_string();
            if path.is_empty() {
                quote_spanned! { field.span() => ::ash_core::Expr::field(#field_str) }
            } else {
                let hops: Vec<String> = path.iter().map(ToString::to_string).collect();
                quote_spanned! { field.span() => ::ash_core::Expr::ref_path([#(#hops),*], #field_str) }
            }
        }
        ExprSpec::Actor(path, span) => {
            let hops: Vec<String> = path.iter().map(ToString::to_string).collect();
            quote_spanned! { *span => ::ash_core::Expr::actor_path([#(#hops),*]) }
        }
        ExprSpec::Arg { name, .. } => {
            let arg_str = name.to_string();
            quote_spanned! { name.span() => ::ash_core::Expr::arg(#arg_str) }
        }
        ExprSpec::Context(path, span) => {
            let hops: Vec<String> = path.iter().map(ToString::to_string).collect();
            quote_spanned! { *span => ::ash_core::Expr::context_path([#(#hops),*]) }
        }
        ExprSpec::Tenant(span) => {
            quote_spanned! { *span => ::ash_core::Expr::tenant() }
        }
        ExprSpec::AtomicRef(field, span) => {
            let field_str = field.to_string();
            quote_spanned! { *span => ::ash_core::Expr::atomic_ref(#field_str) }
        }
        ExprSpec::Unary { op, expr, span } => {
            let inner = expr_to_tokens(expr);
            let op_tok = match op {
                UnaryOpSpec::Not => quote! { ::ash_core::UnaryOp::Not },
                UnaryOpSpec::IsNil => quote! { ::ash_core::UnaryOp::IsNil },
                UnaryOpSpec::Neg => quote! { ::ash_core::UnaryOp::Neg },
            };
            quote_spanned! { *span => ::ash_core::Expr::Unary { op: #op_tok, expr: ::std::boxed::Box::new(#inner) } }
        }
        ExprSpec::Binary {
            op,
            left,
            right,
            span,
        } => {
            let l_tok = expr_to_tokens(left);
            let r_tok = expr_to_tokens(right);
            let op_tok = match op {
                BinaryOpSpec::Eq => quote! { ::ash_core::BinaryOp::Eq },
                BinaryOpSpec::Ne => quote! { ::ash_core::BinaryOp::Ne },
                BinaryOpSpec::Lt => quote! { ::ash_core::BinaryOp::Lt },
                BinaryOpSpec::Lte => quote! { ::ash_core::BinaryOp::Lte },
                BinaryOpSpec::Gt => quote! { ::ash_core::BinaryOp::Gt },
                BinaryOpSpec::Gte => quote! { ::ash_core::BinaryOp::Gte },
                BinaryOpSpec::IsDistinctFrom => quote! { ::ash_core::BinaryOp::IsDistinctFrom },
                BinaryOpSpec::IsNotDistinctFrom => {
                    quote! { ::ash_core::BinaryOp::IsNotDistinctFrom }
                }
                BinaryOpSpec::In => quote! { ::ash_core::BinaryOp::In },
                BinaryOpSpec::Has => quote! { ::ash_core::BinaryOp::Has },
                BinaryOpSpec::Add => quote! { ::ash_core::BinaryOp::Add },
                BinaryOpSpec::Sub => quote! { ::ash_core::BinaryOp::Sub },
                BinaryOpSpec::Mul => quote! { ::ash_core::BinaryOp::Mul },
                BinaryOpSpec::Div => quote! { ::ash_core::BinaryOp::Div },
                BinaryOpSpec::Rem => quote! { ::ash_core::BinaryOp::Rem },
                BinaryOpSpec::Concat => quote! { ::ash_core::BinaryOp::Concat },
            };
            quote_spanned! { *span =>
                ::ash_core::Expr::Binary {
                    op: #op_tok,
                    left: ::std::boxed::Box::new(#l_tok),
                    right: ::std::boxed::Box::new(#r_tok),
                }
            }
        }
        ExprSpec::And(parts, span) => {
            let toks: Vec<_> = parts.iter().map(expr_to_tokens).collect();
            quote_spanned! { *span => ::ash_core::Expr::And(::std::vec![#(#toks),*]) }
        }
        ExprSpec::Or(parts, span) => {
            let toks: Vec<_> = parts.iter().map(expr_to_tokens).collect();
            quote_spanned! { *span => ::ash_core::Expr::Or(::std::vec![#(#toks),*]) }
        }
        ExprSpec::Call { func, args, span } => {
            let arg_toks: Vec<_> = args.iter().map(expr_to_tokens).collect();
            let func_tok = match func {
                BuiltinFnSpec::Coalesce => quote! { ::ash_core::BuiltinFn::Coalesce },
                BuiltinFnSpec::Lower => quote! { ::ash_core::BuiltinFn::Lower },
                BuiltinFnSpec::Upper => quote! { ::ash_core::BuiltinFn::Upper },
                BuiltinFnSpec::Trim => quote! { ::ash_core::BuiltinFn::Trim },
                BuiltinFnSpec::StringLength => quote! { ::ash_core::BuiltinFn::StringLength },
                BuiltinFnSpec::Length => quote! { ::ash_core::BuiltinFn::Length },
                BuiltinFnSpec::Concat => quote! { ::ash_core::BuiltinFn::Concat },
                BuiltinFnSpec::StringJoin => quote! { ::ash_core::BuiltinFn::StringJoin },
                BuiltinFnSpec::Contains => quote! { ::ash_core::BuiltinFn::Contains },
                BuiltinFnSpec::StartsWith => quote! { ::ash_core::BuiltinFn::StartsWith },
                BuiltinFnSpec::EndsWith => quote! { ::ash_core::BuiltinFn::EndsWith },
                BuiltinFnSpec::Like => quote! { ::ash_core::BuiltinFn::Like },
                BuiltinFnSpec::ILike => quote! { ::ash_core::BuiltinFn::ILike },
                BuiltinFnSpec::Now => quote! { ::ash_core::BuiltinFn::Now },
                BuiltinFnSpec::Today => quote! { ::ash_core::BuiltinFn::Today },
            };
            quote_spanned! { *span =>
                ::ash_core::Expr::Call {
                    func: #func_tok,
                    args: ::std::vec![#(#arg_toks),*],
                }
            }
        }
        ExprSpec::If {
            cond,
            then_expr,
            else_expr,
            span,
        } => {
            let c_tok = expr_to_tokens(cond);
            let t_tok = expr_to_tokens(then_expr);
            let e_tok = expr_to_tokens(else_expr);
            quote_spanned! { *span =>
                ::ash_core::Expr::If {
                    cond: ::std::boxed::Box::new(#c_tok),
                    then_expr: ::std::boxed::Box::new(#t_tok),
                    else_expr: ::std::boxed::Box::new(#e_tok),
                }
            }
        }
        ExprSpec::Cast { expr, ty, span } => {
            let inner = expr_to_tokens(expr);
            let ty_tok = argument_attr_type(ty);
            quote_spanned! { *span =>
                ::ash_core::Expr::Cast {
                    expr: ::std::boxed::Box::new(#inner),
                    ty: #ty_tok,
                }
            }
        }
        ExprSpec::Exists {
            path,
            predicate,
            span,
        } => {
            let hops: Vec<String> = path.iter().map(ToString::to_string).collect();
            let pred_tok = expr_to_tokens(predicate);
            quote_spanned! { *span => ::ash_core::Expr::exists([#(#hops),*], #pred_tok) }
        }
        ExprSpec::Parent { expr, span } => {
            let inner = expr_to_tokens(expr);
            quote_spanned! { *span => ::ash_core::Expr::parent(#inner) }
        }
        ExprSpec::Fragment(path, span) => {
            quote_spanned! { *span => ::ash_core::Expr::sql_fragment(#path) }
        }
    }
}

/// Emits a `const`-constructible `OnceLock`-cached `::ash_core::ExprSource`.
pub fn expr_source_tokens(expr: &ExprSpec) -> TokenStream {
    let body = expr_to_tokens(expr);
    quote! {
        ::ash_core::ExprSource::cached(|| {
            static CACHE: ::std::sync::OnceLock<::ash_core::StaticExpr> = ::std::sync::OnceLock::new();
            CACHE.get_or_init(|| ::ash_core::StaticExpr::new(#body))
        })
    }
}
