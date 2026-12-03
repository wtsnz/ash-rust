use proc_macro::TokenStream;
use syn::{DeriveInput, parse_macro_input};

mod ast_helpers;
mod define;
mod derive;
mod domain;

#[proc_macro_derive(Resource, attributes(ash))]
pub fn derive_resource(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match derive::expand(input) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.into_compile_error().into(),
    }
}

#[proc_macro_derive(AshEnum, attributes(ash))]
pub fn derive_ash_enum(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match derive::ash_enum::expand_ash_enum(input) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.into_compile_error().into(),
    }
}

/// A struct as a map of declared fields, as Ash's `:map` with `fields` constraints.
#[proc_macro_derive(AshTypedMap, attributes(ash))]
pub fn derive_ash_typed_map(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match derive::composite::expand_typed_map(input) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.into_compile_error().into(),
    }
}

/// An enum of one-value variants as a union of typed members, as Ash's `Ash.Type.Union`.
#[proc_macro_derive(AshUnion, attributes(ash))]
pub fn derive_ash_union(input: TokenStream) -> TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match derive::composite::expand_union(input) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.into_compile_error().into(),
    }
}

#[proc_macro]
pub fn domain(input: TokenStream) -> TokenStream {
    domain::expand_dsl(input.into()).into()
}

#[proc_macro]
pub fn resource(input: TokenStream) -> TokenStream {
    define::expand_dsl(input.into()).into()
}

#[proc_macro]
pub fn define(input: TokenStream) -> TokenStream {
    define::expand_dsl(input.into()).into()
}

/// Builds an [`ash_core::Expr`] from Ash expression syntax.
#[proc_macro]
pub fn expr(input: TokenStream) -> TokenStream {
    match syn::parse::Parser::parse2(define::parse::expr::parse_expr, input.into()) {
        Ok(spec) => define::codegen::calculations::expr_to_tokens(&spec).into(),
        Err(err) => err.into_compile_error().into(),
    }
}
