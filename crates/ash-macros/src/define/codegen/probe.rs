use proc_macro2::TokenStream;
use quote::{quote, quote_spanned};
use syn::Ident;

use crate::ast_helpers::{
    is_bool, is_integer, is_string, is_uuid, option_inner, pascal_case, snake_case,
};
use crate::define::ast::{
    ActionKind, AggregateKindSpec, BinaryOpSpec, BuiltinFnSpec, CalculationBodySpec, ChangeSpec,
    ExprSpec, PolicyCheckExpr, PolicyEffectSpec, PolicyWhenSpec, PreparationSpec, RelType,
    ResourceDefinition, UnaryOpSpec, ValidationSpec,
};
use quote::format_ident;
use syn::spanned::Spanned;

fn record_has_field(def: &ResourceDefinition, name: &Ident) -> bool {
    def.attributes.iter().any(|a| a.ident == *name)
        || def.calculations.iter().any(|c| c.ident == *name)
        || def.aggregates.iter().any(|a| a.ident == *name)
        || def.relationships.iter().any(|r| r.ident == *name)
}

fn ns_field_probe(target: &Ident, name: &Ident) -> TokenStream {
    quote_spanned! { name.span() =>
        let _ = &#target.#name;
    }
}

/// Completion namespaces so `accept [...]`, relationship slots, and
/// `policy action(...)` offer only the names valid in that slot — not every
/// method and field on the resource struct.
fn expand_completion_namespaces(def: &ResourceDefinition) -> TokenStream {
    let attr_fields = def.attributes.iter().map(|a| {
        let id = &a.ident;
        let ty = &a.ty;
        quote! { pub #id: #ty }
    });
    let readable_fields: Vec<_> = def
        .attributes
        .iter()
        .map(|field| (&field.ident, &field.ty))
        .chain(
            def.calculations
                .iter()
                .map(|field| (&field.ident, &field.ty)),
        )
        .chain(def.aggregates.iter().map(|field| (&field.ident, &field.ty)))
        .map(|(id, ty)| quote! { pub #id: #ty })
        .collect();
    let rel_fields: Vec<_> = def
        .relationships
        .iter()
        .map(|r| {
            let id = &r.ident;
            let dest = &r.dest;
            quote! { pub #id: #dest }
        })
        .collect();
    let field_policy_fields = readable_fields.iter().chain(&rel_fields);
    let action_fields = def.actions.iter().map(|a| {
        let id = &a.name;
        quote! { pub #id: () }
    });
    let actor_fields = def.actor.iter().flat_map(|actor| {
        actor.fields.iter().map(|f| {
            let id = &f.name;
            let ty = &f.ty;
            quote! { pub #id: #ty }
        })
    });
    let actor_struct = if def.actor.is_some() {
        quote! {
            #[allow(dead_code, non_camel_case_types)]
            struct __AshActorFields {
                #(#actor_fields,)*
            }
        }
    } else {
        quote! {}
    };

    quote! {
        #[allow(dead_code, non_camel_case_types)]
        struct __AshAcceptFields {
            #(#attr_fields,)*
        }
        #[allow(dead_code, non_camel_case_types)]
        struct __AshReadableFields {
            #(#readable_fields,)*
        }
        #[allow(dead_code, non_camel_case_types)]
        struct __AshRelFields {
            #(#rel_fields,)*
        }
        #[allow(dead_code, non_camel_case_types)]
        struct __AshFieldPolicyFields {
            #(#field_policy_fields,)*
        }
        #[allow(dead_code, non_camel_case_types)]
        struct __AshActionNames {
            #(#action_fields,)*
        }
        #actor_struct
    }
}

pub fn expand_ide_probe(def: &ResourceDefinition) -> TokenStream {
    let resource = &def.resource;
    let namespaces = expand_completion_namespaces(def);
    let has_actor = def.actor.is_some();
    let actor_bind = if has_actor {
        quote! {
            let __ash_actor: &__AshActorFields = loop {};
        }
    } else {
        quote! {}
    };

    let mut action_probes = Vec::new();

    for action in &def.actions {
        let mut field_probes = Vec::new();

        // 1. Action arguments declared as local variables in probe scope.
        // Using `loop {}` allows type coercion from `!` without calling unwrap/panic.
        // Bind owned values so `__ash_assert_assignable(..., &#argument)` checks `Arg: Into<Target>`.
        for arg in &action.arguments {
            let arg_name = &arg.name;
            let arg_ty = &arg.ty;
            field_probes.push(quote_spanned! { arg_name.span() =>
                let #arg_name: #arg_ty = loop {};
                let _ = &#arg_name;
            });
        }

        // 2. Accept fields: attribute namespace on CRUD, locals on generic actions.
        for acc in &action.accept {
            let name = &acc.name;
            if action.kind == ActionKind::Generic {
                let ty = &acc.ty;
                field_probes.push(quote_spanned! { name.span() =>
                    let #name: #ty = loop {};
                    let _ = &#name;
                });
            } else {
                field_probes.push(ns_field_probe(
                    &Ident::new("__ash_accept", name.span()),
                    name,
                ));
            }
        }
        if action.accept.is_empty()
            && let Some(span) = action.accept_span
        {
            let dummy = Ident::new("__ash_slot", span);
            field_probes.push(quote! {
                #[cfg(rust_analyzer)]
                {
                    let _ = &__ash_accept.#dummy;
                }
            });
        }

        // 3. Validation fields: attribute namespace, or the argument local.
        for val in &action.validations {
            match val {
                ValidationSpec::Present { field }
                | ValidationSpec::StringLength { field, .. }
                | ValidationSpec::OneOf { field, .. }
                | ValidationSpec::Numericality { field, .. } => {
                    let is_arg = action.arguments.iter().any(|a| a.name == *field)
                        || (action.kind == ActionKind::Generic
                            && action.accept.iter().any(|a| a.name == *field));
                    if is_arg {
                        field_probes.push(quote_spanned! { field.span() =>
                            let _ = &#field;
                        });
                    } else {
                        field_probes.push(ns_field_probe(
                            &Ident::new("__ash_accept", field.span()),
                            field,
                        ));
                    }
                }
                ValidationSpec::Custom(expr) => {
                    field_probes.push(quote_spanned! { expr.span() =>
                        let _: &'static dyn ::ash_core::CustomValidation = #expr;
                    });
                }
                ValidationSpec::Func(expr) => {
                    field_probes.push(quote_spanned! { expr.span() =>
                        let _: fn(&::ash_core::ValidationContext<'_>) -> ::ash_core::Result<()> =
                            #expr;
                    });
                }
            }
        }

        // 4. Change fields
        for chg in &action.changes {
            match chg {
                ChangeSpec::Set { field, value } => {
                    let attr = def.attributes.iter().find(|a| a.ident == *field);
                    match attr {
                        Some(attr) if option_inner(&attr.ty).is_some() => {
                            field_probes.push(quote_spanned! { value.span() =>
                                __ash_assert_assignable_optional(&__ash_record.#field, &#value);
                            });
                        }
                        Some(_) => {
                            field_probes.push(quote_spanned! { value.span() =>
                                __ash_assert_assignable(&__ash_record.#field, &#value);
                            });
                        }
                        _ => {
                            field_probes.push(quote_spanned! { field.span() =>
                                let _ = &__ash_record.#field;
                            });
                        }
                    }
                }
                ChangeSpec::SetNew { field, value } => {
                    field_probes.push(quote_spanned! { value.span() =>
                        __ash_assert_assignable(&__ash_record.#field, &#value);
                    });
                }
                ChangeSpec::SetFromArg { field, argument } => {
                    field_probes.push(quote_spanned! { argument.span() =>
                        __ash_assert_assignable(&__ash_record.#field, &#argument);
                    });
                }
                ChangeSpec::RelateActor { field }
                | ChangeSpec::AtomicUpdate { field, .. }
                | ChangeSpec::OptimisticLock { field } => {
                    field_probes.push(quote_spanned! { field.span() =>
                        let _ = &__ash_record.#field;
                    });
                }
                ChangeSpec::ManageRelationship { relationship, .. } => {
                    field_probes.push(ns_field_probe(
                        &Ident::new("__ash_rel", relationship.span()),
                        relationship,
                    ));
                }
                ChangeSpec::BeforeAction(expr) => {
                    field_probes.push(quote_spanned! { expr.span() =>
                        let _: ::ash_core::BeforeActionFn = #expr;
                    });
                }
                ChangeSpec::AfterAction(expr) => {
                    field_probes.push(quote_spanned! { expr.span() =>
                        let _: ::ash_core::AfterActionFn = #expr;
                    });
                }
                ChangeSpec::AfterTransaction(expr) => {
                    field_probes.push(quote_spanned! { expr.span() =>
                        let _: ::ash_core::AfterTransactionFn = #expr;
                    });
                }
                ChangeSpec::Custom(expr) => {
                    field_probes.push(quote_spanned! { expr.span() =>
                        let _: &'static dyn ::ash_core::CustomChange = #expr;
                    });
                }
                ChangeSpec::Func(expr) => {
                    field_probes.push(quote_spanned! { expr.span() =>
                        let _: fn(&mut ::ash_core::ChangeContext<'_>) -> ::ash_core::Result<()> =
                            #expr;
                    });
                }
            }
        }

        // 5. Preparation fields (sort + filter)
        for prep in &action.preparations {
            match prep {
                PreparationSpec::Sort { field, .. } => {
                    field_probes.push(ns_field_probe(
                        &Ident::new("__ash_readable", field.span()),
                        field,
                    ));
                }
                PreparationSpec::Filter { expr } => {
                    let expr_tokens = super::calculations::expr_to_tokens(expr);
                    collect_expr_readable_probes(expr, &mut field_probes);
                    field_probes.push(quote! {
                        let _: ::ash_core::Filter = ::ash_core::Filter::from_expr(#expr_tokens);
                    });
                }
                PreparationSpec::TrustedFilter(_)
                | PreparationSpec::Limit(_)
                | PreparationSpec::Offset(_)
                | PreparationSpec::AfterAction(_) => {}
            }
        }

        if let Some(run_expr) = &action.run_expr {
            let input_struct_name =
                format_ident!("{}{}Input", resource, pascal_case(&action.name.to_string()));
            let returns_ty = action
                .returns
                .clone()
                .unwrap_or_else(|| syn::parse_quote!(()));
            field_probes.push(quote! {
                if false {
                    fn __ash_probe_run<'a, F, Fut>(_: F)
                    where
                        F: ::std::ops::FnOnce(
                            #input_struct_name<'a, ::ash_core::NoDataLayer>,
                        ) -> Fut,
                        Fut: ::std::future::Future<Output = ::ash_core::Result<#returns_ty>>,
                    {
                    }
                    __ash_probe_run(#run_expr);
                }
            });
        }

        action_probes.push(quote! {
            {
                #(#field_probes)*
            }
        });
    }

    let section_probes = expand_cross_section_probes(def);
    let needs_ash_type = def.attributes.iter().any(|a| a.uses_ash_type_storage());
    let needs_enum = def.attributes.iter().any(|a| a.is_enum);
    let ash_type_helper = if needs_ash_type {
        quote! {
            #[allow(dead_code)]
            fn __ash_assert_ash_type<T: ::ash_core::AshType>() {}
        }
    } else {
        quote! {}
    };
    let enum_helper = if needs_enum {
        quote! {
            #[allow(dead_code)]
            fn __ash_assert_enum<T: ::ash_core::AshEnum>() {}
        }
    } else {
        quote! {}
    };

    let calc_mod = format_ident!("__ash_{}_calc_probe", snake_case(&resource.to_string()));
    let calc_helpers = if def.calculations.is_empty() {
        quote! {}
    } else {
        quote! {
            #[doc(hidden)]
            #[allow(dead_code, non_camel_case_types)]
            mod #calc_mod {
                pub trait __AshStrLen {
                    fn __ash_str_len(&self) -> i64;
                }
                impl __AshStrLen for ::std::string::String {
                    fn __ash_str_len(&self) -> i64 {
                        self.chars().count() as i64
                    }
                }
                impl __AshStrLen for ::std::option::Option<::std::string::String> {
                    fn __ash_str_len(&self) -> i64 {
                        self.as_ref()
                            .map(|s| s.chars().count() as i64)
                            .unwrap_or(0)
                    }
                }
                impl __AshStrLen for ::ash_core::CiString {
                    fn __ash_str_len(&self) -> i64 {
                        self.as_str().chars().count() as i64
                    }
                }
                impl __AshStrLen for ::std::option::Option<::ash_core::CiString> {
                    fn __ash_str_len(&self) -> i64 {
                        self.as_ref()
                            .map(|s| s.as_str().chars().count() as i64)
                            .unwrap_or(0)
                    }
                }
                impl<T> __AshStrLen for ::std::vec::Vec<T> {
                    fn __ash_str_len(&self) -> i64 {
                        self.len() as i64
                    }
                }
                impl<T> __AshStrLen for ::std::option::Option<::std::vec::Vec<T>> {
                    fn __ash_str_len(&self) -> i64 {
                        self.as_ref().map(|v| v.len() as i64).unwrap_or(0)
                    }
                }
                pub trait __AshStrCase {
                    type Out;
                    fn __ash_lower(self) -> Self::Out;
                    fn __ash_upper(self) -> Self::Out;
                }
                impl __AshStrCase for ::std::string::String {
                    type Out = ::std::string::String;
                    fn __ash_lower(self) -> Self::Out {
                        self.to_lowercase()
                    }
                    fn __ash_upper(self) -> Self::Out {
                        self.to_uppercase()
                    }
                }
                impl __AshStrCase for ::std::option::Option<::std::string::String> {
                    type Out = ::std::option::Option<::std::string::String>;
                    fn __ash_lower(self) -> Self::Out {
                        self.map(|s| s.to_lowercase())
                    }
                    fn __ash_upper(self) -> Self::Out {
                        self.map(|s| s.to_uppercase())
                    }
                }
                impl __AshStrCase for ::ash_core::CiString {
                    type Out = ::ash_core::CiString;
                    fn __ash_lower(self) -> Self::Out {
                        self
                    }
                    fn __ash_upper(self) -> Self::Out {
                        self
                    }
                }
                impl __AshStrCase for ::std::option::Option<::ash_core::CiString> {
                    type Out = ::std::option::Option<::ash_core::CiString>;
                    fn __ash_lower(self) -> Self::Out {
                        self
                    }
                    fn __ash_upper(self) -> Self::Out {
                        self
                    }
                }
                pub trait __AshNumNeg {
                    type Out;
                    fn __ash_neg(self) -> Self::Out;
                }
                impl __AshNumNeg for i64 {
                    type Out = i64;
                    fn __ash_neg(self) -> Self::Out {
                        -self
                    }
                }
                impl __AshNumNeg for f64 {
                    type Out = f64;
                    fn __ash_neg(self) -> Self::Out {
                        -self
                    }
                }
                impl __AshNumNeg for ::ash_core::Float {
                    type Out = ::ash_core::Float;
                    fn __ash_neg(self) -> Self::Out {
                        self
                    }
                }
                impl __AshNumNeg for ::ash_core::Decimal {
                    type Out = ::ash_core::Decimal;
                    fn __ash_neg(self) -> Self::Out {
                        self
                    }
                }
                pub trait __AshNumArith<Rhs> {
                    type Out;
                    fn __ash_arith(self, rhs: Rhs) -> Self::Out;
                }
                impl __AshNumArith<i64> for i64 {
                    type Out = i64;
                    fn __ash_arith(self, _: i64) -> Self::Out {
                        self
                    }
                }
                impl __AshNumArith<::ash_core::Decimal> for i64 {
                    type Out = ::ash_core::Decimal;
                    fn __ash_arith(self, rhs: ::ash_core::Decimal) -> Self::Out {
                        rhs
                    }
                }
                impl __AshNumArith<i64> for ::ash_core::Decimal {
                    type Out = ::ash_core::Decimal;
                    fn __ash_arith(self, _: i64) -> Self::Out {
                        self
                    }
                }
                impl __AshNumArith<::ash_core::Decimal> for ::ash_core::Decimal {
                    type Out = ::ash_core::Decimal;
                    fn __ash_arith(self, _: ::ash_core::Decimal) -> Self::Out {
                        self
                    }
                }
                impl __AshNumArith<f64> for i64 {
                    type Out = f64;
                    fn __ash_arith(self, rhs: f64) -> Self::Out {
                        rhs
                    }
                }
                impl __AshNumArith<i64> for f64 {
                    type Out = f64;
                    fn __ash_arith(self, _: i64) -> Self::Out {
                        self
                    }
                }
                impl __AshNumArith<f64> for f64 {
                    type Out = f64;
                    fn __ash_arith(self, _: f64) -> Self::Out {
                        self
                    }
                }
                impl __AshNumArith<::ash_core::Decimal> for f64 {
                    type Out = f64;
                    fn __ash_arith(self, _: ::ash_core::Decimal) -> Self::Out {
                        self
                    }
                }
                impl __AshNumArith<f64> for ::ash_core::Decimal {
                    type Out = f64;
                    fn __ash_arith(self, rhs: f64) -> Self::Out {
                        rhs
                    }
                }
                impl __AshNumArith<::ash_core::Float> for i64 {
                    type Out = ::ash_core::Float;
                    fn __ash_arith(self, rhs: ::ash_core::Float) -> Self::Out {
                        rhs
                    }
                }
                impl __AshNumArith<i64> for ::ash_core::Float {
                    type Out = ::ash_core::Float;
                    fn __ash_arith(self, _: i64) -> Self::Out {
                        self
                    }
                }
                impl __AshNumArith<::ash_core::Float> for ::ash_core::Float {
                    type Out = ::ash_core::Float;
                    fn __ash_arith(self, _: ::ash_core::Float) -> Self::Out {
                        self
                    }
                }
                impl __AshNumArith<f64> for ::ash_core::Float {
                    type Out = ::ash_core::Float;
                    fn __ash_arith(self, _: f64) -> Self::Out {
                        self
                    }
                }
                impl __AshNumArith<::ash_core::Float> for f64 {
                    type Out = ::ash_core::Float;
                    fn __ash_arith(self, rhs: ::ash_core::Float) -> Self::Out {
                        rhs
                    }
                }
                impl __AshNumArith<::ash_core::Float> for ::ash_core::Decimal {
                    type Out = ::ash_core::Float;
                    fn __ash_arith(self, rhs: ::ash_core::Float) -> Self::Out {
                        rhs
                    }
                }
                impl __AshNumArith<::ash_core::Decimal> for ::ash_core::Float {
                    type Out = ::ash_core::Float;
                    fn __ash_arith(self, _: ::ash_core::Decimal) -> Self::Out {
                        self
                    }
                }
                pub trait __AshCalcFits<Declared> {}
                impl<T> __AshCalcFits<T> for T {}
                impl<T> __AshCalcFits<::std::option::Option<T>> for T {}
                impl __AshCalcFits<::ash_core::Float> for f64 {}
                impl __AshCalcFits<::std::option::Option<::ash_core::Float>> for f64 {}
                impl __AshCalcFits<f64> for ::ash_core::Float {}
                impl __AshCalcFits<::std::option::Option<f64>> for ::ash_core::Float {}
                pub fn __ash_calc_fits<Declared, Inferred: __AshCalcFits<Declared>>(
                    _: &Declared,
                    _: &Inferred,
                ) {
                }
            }
        }
    };
    let calc_use = if def.calculations.is_empty() {
        quote! {}
    } else {
        quote! {
            use #calc_mod::{
                __AshCalcFits, __AshNumArith, __AshNumNeg, __AshStrCase, __AshStrLen,
                __ash_calc_fits,
            };
        }
    };

    quote! {
        #calc_helpers
        #[doc(hidden)]
        const _: () = {
            #[allow(
                dead_code,
                unused_variables,
                unused_imports,
                non_snake_case,
                unreachable_code,
                clippy::all,
                clippy::pedantic
            )]
            fn __ash_assert_assignable<Target, Value: ::std::convert::Into<Target>>(
                _: &Target,
                _: &Value,
            ) {
            }

            #[allow(
                dead_code,
                unused_variables,
                unused_imports,
                non_snake_case,
                unreachable_code,
                clippy::all,
                clippy::pedantic
            )]
            fn __ash_assert_assignable_optional<Inner, Value: ::std::convert::Into<Inner>>(
                _: &::std::option::Option<Inner>,
                _: &Value,
            ) {
            }

            #[allow(
                dead_code,
                unused_variables,
                unused_imports,
                non_snake_case,
                unreachable_code,
                clippy::all,
                clippy::pedantic
            )]
            fn __ash_ide_typecheck(__ash_record: &#resource) {
                #calc_use
                #namespaces
                #[allow(dead_code)]
                fn __ash_assert_resource<T: ::ash_core::Resource>() {}
                #[allow(dead_code)]
                fn __ash_assert_store<T: ::ash_core::StoreTag>() {}
                #ash_type_helper
                #enum_helper

                if false {
                    let __ash_accept: &__AshAcceptFields = loop {};
                    let __ash_rel: &__AshRelFields = loop {};
                    let __ash_readable: &__AshReadableFields = loop {};
                    let __ash_field_policy: &__AshFieldPolicyFields = loop {};
                    let __ash_actions: &__AshActionNames = loop {};
                    #actor_bind
                    #(#action_probes)*
                    #(#section_probes)*
                }
            }
        };
    }
}

fn expand_cross_section_probes(def: &ResourceDefinition) -> Vec<TokenStream> {
    let mut probes = Vec::new();
    let resource = &def.resource;

    for attr in &def.attributes {
        if !attr.uses_ash_type_storage() {
            continue;
        }
        let inner = option_inner(&attr.ty).unwrap_or(&attr.ty);
        probes.push(quote_spanned! { inner.span() =>
            __ash_assert_ash_type::<#inner>();
        });
        if attr.is_enum {
            probes.push(quote_spanned! { inner.span() =>
                __ash_assert_enum::<#inner>();
            });
        }
    }

    for rel in &def.relationships {
        let dest = &rel.dest;
        probes.push(quote_spanned! { dest.span() =>
            __ash_assert_resource::<#dest>();
        });
        if let Some(through) = &rel.through {
            probes.push(quote_spanned! { through.span() =>
                __ash_assert_resource::<#through>();
            });
        }
    }

    if let Some(store_ty) = &def.store {
        probes.push(quote_spanned! { store_ty.span() =>
            __ash_assert_store::<#store_ty>();
        });
    }

    for attr in &def.attributes {
        if let Some(default_fn) = &attr.default_fn {
            let ty = &attr.ty;
            probes.push(quote_spanned! { default_fn.span() =>
                let _: #ty = (#default_fn)();
            });
        }
    }

    for rel in &def.relationships {
        if let Some(fk) = &rel.fk {
            if record_has_field(def, fk) {
                probes.push(quote_spanned! { fk.span() =>
                    let _ = &__ash_record.#fk;
                });
            }
            if matches!(rel.kind, RelType::HasMany | RelType::HasOne) {
                probes.push(dest_field_probe(&rel.dest, fk));
            }
        }
    }

    for agg in &def.aggregates {
        let rel = &agg.relationship;
        probes.push(ns_field_probe(&Ident::new("__ash_rel", rel.span()), rel));
        match &agg.kind {
            AggregateKindSpec::First { field } | AggregateKindSpec::Sum { field } => {
                if let Some(r) = def.relationships.iter().find(|r| r.ident == *rel) {
                    probes.push(dest_field_probe(&r.dest, field));
                }
            }
            AggregateKindSpec::Count | AggregateKindSpec::Exists => {}
        }
        if let Some(filter) = &agg.filter
            && let Some(r) = def.relationships.iter().find(|r| r.ident == *rel)
        {
            let mut fields = Vec::new();
            collect_local_ref_idents(filter, &mut fields);
            for field in fields {
                probes.push(dest_field_probe(&r.dest, field));
            }
        }
    }

    for notifier in &def.notifiers {
        probes.push(quote_spanned! { notifier.span() =>
            let _: &'static dyn ::ash_core::Notifier = #notifier;
        });
    }

    for ext in &def.extensions {
        probes.push(quote_spanned! { ext.span() =>
            let _: &'static dyn ::ash_core::ResourceExtension = #ext;
        });
    }

    for identity in &def.identities {
        for key in &identity.keys {
            probes.push(ns_field_probe(&Ident::new("__ash_accept", key.span()), key));
        }
    }

    for fp in &def.field_policies {
        let field = &fp.field;
        probes.push(ns_field_probe(
            &Ident::new("__ash_field_policy", field.span()),
            field,
        ));
        for check in &fp.checks {
            collect_policy_check_probes(def, resource, check_ref(check), &mut probes);
        }
    }

    for pol in &def.policies {
        for when in &pol.whens {
            if let PolicyWhenSpec::ActionName(name) = when {
                probes.push(ns_field_probe(
                    &Ident::new("__ash_actions", name.span()),
                    name,
                ));
            }
        }
        for check in &pol.checks {
            collect_policy_check_probes(def, resource, check_ref(check), &mut probes);
        }
    }

    for calc in &def.calculations {
        let mut calc_probes = Vec::new();
        for arg in &calc.arguments {
            let name = &arg.name;
            let ty = &arg.ty;
            calc_probes.push(quote_spanned! { name.span() =>
                let #name: #ty = loop {};
                let _ = &#name;
            });
        }
        collect_calc_body_probes(&calc.expr, &mut calc_probes);
        for field in calc.dependencies.iter().flatten() {
            calc_probes.push(ns_field_probe(
                &Ident::new("__ash_accept", field.span()),
                field,
            ));
        }
        if let CalculationBodySpec::Expr(expr) = &calc.expr
            && let Some(typed) = calc_expr_typed(def, expr)
        {
            let ty = &calc.ty;
            calc_probes.push(quote! {
                let __ash_declared: #ty = loop {};
                let __ash_inferred = #typed;
                __ash_calc_fits(&__ash_declared, &__ash_inferred);
            });
        }
        probes.push(quote! {
            {
                #(#calc_probes)*
            }
        });
    }

    probes
}

fn check_ref(effect: &PolicyEffectSpec) -> &PolicyCheckExpr {
    match effect {
        PolicyEffectSpec::AuthorizeIf(c)
        | PolicyEffectSpec::AuthorizeUnless(c)
        | PolicyEffectSpec::ForbidIf(c)
        | PolicyEffectSpec::ForbidUnless(c) => c,
    }
}

fn policy_slot_probe(def: &ResourceDefinition, field: &Ident) -> TokenStream {
    if def.relationships.iter().any(|r| r.ident == *field) {
        ns_field_probe(&Ident::new("__ash_rel", field.span()), field)
    } else if def.calculations.iter().any(|c| c.ident == *field)
        || def.aggregates.iter().any(|a| a.ident == *field)
    {
        ns_field_probe(&Ident::new("__ash_readable", field.span()), field)
    } else {
        ns_field_probe(&Ident::new("__ash_accept", field.span()), field)
    }
}

fn collect_local_ref_idents<'a>(expr: &'a ExprSpec, out: &mut Vec<&'a Ident>) {
    match expr {
        ExprSpec::Ref { path, field } if path.is_empty() => out.push(field),
        ExprSpec::Unary { expr, .. } | ExprSpec::Cast { expr, .. } => {
            collect_local_ref_idents(expr, out);
        }
        ExprSpec::Binary { left, right, .. } => {
            collect_local_ref_idents(left, out);
            collect_local_ref_idents(right, out);
        }
        ExprSpec::And(parts, _)
        | ExprSpec::Or(parts, _)
        | ExprSpec::Call { args: parts, .. }
        | ExprSpec::Array(parts, _) => {
            for part in parts {
                collect_local_ref_idents(part, out);
            }
        }
        ExprSpec::If {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            collect_local_ref_idents(cond, out);
            collect_local_ref_idents(then_expr, out);
            collect_local_ref_idents(else_expr, out);
        }
        _ => {}
    }
}

fn collect_expr_readable_probes(expr: &ExprSpec, probes: &mut Vec<TokenStream>) {
    let mut fields = Vec::new();
    collect_local_ref_idents(expr, &mut fields);
    for field in fields {
        probes.push(ns_field_probe(
            &Ident::new("__ash_readable", field.span()),
            field,
        ));
    }
}

fn expr_lit_tokens(expr: &ExprSpec) -> Option<(proc_macro2::Span, TokenStream)> {
    match expr {
        ExprSpec::LitInt(n, s) => Some((*s, quote_spanned! { *s => #n })),
        ExprSpec::LitFloat(f, s) => Some((*s, quote_spanned! { *s => #f })),
        ExprSpec::LitString(v, s) => Some((*s, quote_spanned! { *s => #v })),
        ExprSpec::LitBool(b, s) => Some((*s, quote_spanned! { *s => #b })),
        _ => None,
    }
}

fn collect_policy_expr_probes(
    def: &ResourceDefinition,
    expr: &ExprSpec,
    probes: &mut Vec<TokenStream>,
) {
    match expr {
        ExprSpec::Ref { path, field } if path.is_empty() => {
            probes.push(policy_slot_probe(def, field));
        }
        ExprSpec::Actor(path, _) => {
            if def.actor.is_some()
                && let Some(attr) = path.first()
                && attr != "id"
            {
                probes.push(ns_field_probe(
                    &Ident::new("__ash_actor", attr.span()),
                    attr,
                ));
            }
        }
        ExprSpec::Binary {
            op: BinaryOpSpec::Eq | BinaryOpSpec::Ne,
            left,
            right,
            ..
        } => {
            collect_policy_expr_probes(def, left, probes);
            collect_policy_expr_probes(def, right, probes);
            if let ExprSpec::Ref { path, field } = left.as_ref()
                && path.is_empty()
                && let Some((span, val_tok)) = expr_lit_tokens(right)
                && let Some(attr) = def.attributes.iter().find(|a| a.ident == *field)
            {
                let inner = option_inner(&attr.ty).unwrap_or(&attr.ty);
                if is_string(inner) || is_integer(inner) || is_bool(inner) || is_uuid(inner) {
                    if option_inner(&attr.ty).is_some() {
                        probes.push(quote_spanned! { span =>
                            __ash_assert_assignable_optional(&__ash_record.#field, &#val_tok);
                        });
                    } else {
                        probes.push(quote_spanned! { span =>
                            __ash_assert_assignable(&__ash_record.#field, &#val_tok);
                        });
                    }
                }
            }
        }
        ExprSpec::Binary { left, right, .. } => {
            collect_policy_expr_probes(def, left, probes);
            collect_policy_expr_probes(def, right, probes);
        }
        ExprSpec::Unary { expr, .. } | ExprSpec::Cast { expr, .. } => {
            collect_policy_expr_probes(def, expr, probes);
        }
        ExprSpec::And(parts, _)
        | ExprSpec::Or(parts, _)
        | ExprSpec::Call { args: parts, .. }
        | ExprSpec::Array(parts, _) => {
            for part in parts {
                collect_policy_expr_probes(def, part, probes);
            }
        }
        ExprSpec::If {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            collect_policy_expr_probes(def, cond, probes);
            collect_policy_expr_probes(def, then_expr, probes);
            collect_policy_expr_probes(def, else_expr, probes);
        }
        _ => {}
    }
}

fn collect_policy_check_probes(
    def: &ResourceDefinition,
    _resource: &Ident,
    check: &PolicyCheckExpr,
    probes: &mut Vec<TokenStream>,
) {
    match check {
        PolicyCheckExpr::RelatesToActor(field) => {
            probes.push(policy_slot_probe(def, field));
        }
        PolicyCheckExpr::Expr(expr) => {
            collect_policy_expr_probes(def, expr, probes);
        }
        PolicyCheckExpr::ActorAttributeEquals { attr, value } => {
            if def.actor.is_some() {
                probes.push(ns_field_probe(
                    &Ident::new("__ash_actor", attr.span()),
                    attr,
                ));
            }
            if let Some(actor) = &def.actor
                && let Some(field) = actor.fields.iter().find(|f| f.name == *attr)
            {
                let ty = &field.ty;
                probes.push(quote_spanned! { value.span() =>
                    let __ash_actor_field: #ty = loop {};
                    __ash_assert_assignable(&__ash_actor_field, &#value);
                });
            }
        }
        PolicyCheckExpr::And(parts) | PolicyCheckExpr::Or(parts) => {
            for part in parts {
                collect_policy_check_probes(def, _resource, part, probes);
            }
        }
        PolicyCheckExpr::Always | PolicyCheckExpr::ActorPresent => {}
    }
}

fn collect_calc_body_probes(body: &CalculationBodySpec, probes: &mut Vec<TokenStream>) {
    match body {
        CalculationBodySpec::Expr(expr) => collect_calc_expr_probes(expr, probes),
        CalculationBodySpec::Custom(path) => {
            probes.push(quote_spanned! { path.span() =>
                let _: fn(&::ash_core::FieldMap) -> ::ash_core::Result<::ash_core::Value> = #path;
            });
        }
    }
}

fn collect_calc_expr_probes(expr: &ExprSpec, probes: &mut Vec<TokenStream>) {
    match expr {
        ExprSpec::Ref { path, field } if path.is_empty() => {
            probes.push(quote_spanned! { field.span() =>
                let _ = &__ash_record.#field;
            });
        }
        ExprSpec::Arg { name, .. } => {
            probes.push(quote_spanned! { name.span() =>
                let _ = &#name;
            });
        }
        ExprSpec::Unary { expr, .. } | ExprSpec::Cast { expr, .. } => {
            collect_calc_expr_probes(expr, probes);
        }
        ExprSpec::Binary { left, right, .. } => {
            collect_calc_expr_probes(left, probes);
            collect_calc_expr_probes(right, probes);
        }
        ExprSpec::And(parts, _)
        | ExprSpec::Or(parts, _)
        | ExprSpec::Call { args: parts, .. }
        | ExprSpec::Array(parts, _) => {
            for part in parts {
                collect_calc_expr_probes(part, probes);
            }
        }
        ExprSpec::If {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            collect_calc_expr_probes(cond, probes);
            collect_calc_expr_probes(then_expr, probes);
            collect_calc_expr_probes(else_expr, probes);
        }
        ExprSpec::Fragment(path, _) => {
            probes.push(quote! { let _: ::ash_core::SqlFragment = #path; });
        }
        _ => {}
    }
}

fn calc_expr_typed(def: &ResourceDefinition, expr: &ExprSpec) -> Option<TokenStream> {
    match expr {
        ExprSpec::Ref { path, field } if path.is_empty() => {
            let is_opt = def
                .attributes
                .iter()
                .find(|a| a.ident == *field)
                .is_some_and(|a| option_inner(&a.ty).is_some())
                || def.calculations.iter().any(|c| c.ident == *field)
                || def.aggregates.iter().any(|a| a.ident == *field);
            if is_opt {
                Some(quote_spanned! { field.span() =>
                    __ash_record.#field.clone().unwrap()
                })
            } else {
                Some(quote_spanned! { field.span() =>
                    __ash_record.#field.clone()
                })
            }
        }
        ExprSpec::Arg { name, .. } => Some(quote_spanned! { name.span() =>
            #name.clone()
        }),
        ExprSpec::LitInt(n, _) => Some(quote! { #n }),
        ExprSpec::LitFloat(f, _) => Some(quote! { #f }),
        ExprSpec::LitString(s, _) => Some(quote! { ::std::string::String::from(#s) }),
        ExprSpec::LitBool(b, _) => Some(quote! { #b }),
        ExprSpec::Unary { op, expr, .. } => match op {
            UnaryOpSpec::Not => {
                let inner = calc_expr_typed(def, expr)?;
                Some(quote! { !(#inner) })
            }
            UnaryOpSpec::IsNil => Some(quote! { true }),
            UnaryOpSpec::Neg => {
                let inner = calc_expr_typed(def, expr)?;
                Some(quote! { __AshNumNeg::__ash_neg(#inner) })
            }
        },
        ExprSpec::Call { func, args, .. } => match func {
            BuiltinFnSpec::StringLength | BuiltinFnSpec::Length => {
                let inner = calc_expr_typed(def, args.first()?)?;
                Some(quote! { __AshStrLen::__ash_str_len(&#inner) })
            }
            BuiltinFnSpec::Lower => {
                let inner = calc_expr_typed(def, args.first()?)?;
                Some(quote! { __AshStrCase::__ash_lower(#inner) })
            }
            BuiltinFnSpec::Upper | BuiltinFnSpec::Trim => {
                let inner = calc_expr_typed(def, args.first()?)?;
                Some(quote! { __AshStrCase::__ash_upper(#inner) })
            }
            BuiltinFnSpec::Concat => {
                let typed: Vec<_> = args
                    .iter()
                    .map(|a| calc_expr_typed(def, a))
                    .collect::<Option<_>>()?;
                let mut typed = typed.into_iter();
                let mut acc = typed.next()?;
                for part in typed {
                    acc = quote! { ::std::format!("{}{}", #acc, #part) };
                }
                Some(acc)
            }
            BuiltinFnSpec::StringJoin => Some(quote! { ::std::string::String::new() }),
            BuiltinFnSpec::Contains
            | BuiltinFnSpec::StartsWith
            | BuiltinFnSpec::EndsWith
            | BuiltinFnSpec::Like
            | BuiltinFnSpec::ILike => Some(quote! { true }),
            BuiltinFnSpec::Coalesce | BuiltinFnSpec::Now | BuiltinFnSpec::Today => None,
        },
        ExprSpec::Binary {
            op, left, right, ..
        } => {
            let l = calc_expr_typed(def, left)?;
            let r = calc_expr_typed(def, right)?;
            match op {
                BinaryOpSpec::Add | BinaryOpSpec::Sub | BinaryOpSpec::Mul | BinaryOpSpec::Div => {
                    Some(quote! { __AshNumArith::__ash_arith(#l, #r) })
                }
                BinaryOpSpec::Rem => Some(quote! { (#l) % (#r) }),
                BinaryOpSpec::Eq
                | BinaryOpSpec::Ne
                | BinaryOpSpec::Gt
                | BinaryOpSpec::Gte
                | BinaryOpSpec::Lt
                | BinaryOpSpec::Lte
                | BinaryOpSpec::IsDistinctFrom
                | BinaryOpSpec::IsNotDistinctFrom
                | BinaryOpSpec::In
                | BinaryOpSpec::Has => Some(quote! { true }),
                BinaryOpSpec::Concat => Some(quote! { ::std::format!("{}{}", #l, #r) }),
            }
        }
        ExprSpec::And(_, _) | ExprSpec::Or(_, _) | ExprSpec::Exists { .. } => Some(quote! { true }),
        ExprSpec::If {
            cond,
            then_expr,
            else_expr,
            ..
        } => {
            let cond = calc_expr_typed(def, cond)?;
            let then_expr = calc_expr_typed(def, then_expr)?;
            let else_expr = calc_expr_typed(def, else_expr)?;
            Some(quote! {
                if #cond {
                    #then_expr
                } else {
                    #else_expr
                }
            })
        }
        _ => None,
    }
}

fn dest_field_probe(dest: &Ident, field: &Ident) -> TokenStream {
    let access = quote_spanned! { field.span() =>
        let _ = &__dest_stub.#field;
    };
    quote! {
        {
            #[allow(dead_code, unreachable_code, clippy::all, clippy::pedantic)]
            fn __ash_probe_dest<Dest: ::ash_core::Resource>(__dest: &Dest) {
                let _ = __dest;
            }
            let __dest_stub: &#dest = loop {};
            __ash_probe_dest(__dest_stub);
            #access
        }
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

    #[test]
    fn test_probe_emits_assignable_assert_for_set() {
        let def = parse_def(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                status: String;
            }
            actions {
                create open {
                    change set(status = "open");
                }
            }
        }});
        let out = expand_ide_probe(&def).to_string();
        assert!(
            out.contains("__ash_assert_assignable"),
            "missing helper: {out}"
        );
        assert!(out.contains("status"), "missing field: {out}");
    }

    #[test]
    fn test_probe_emits_assignable_assert_for_set_from_arg() {
        let def = parse_def(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                reason: String;
            }
            actions {
                create open {
                    argument reason_input: String;
                    change set_from_arg(reason, reason_input);
                }
            }
        }});
        let out = expand_ide_probe(&def).to_string();
        assert!(
            out.contains("__ash_assert_assignable"),
            "missing helper: {out}"
        );
        assert!(out.contains("reason_input"), "missing arg: {out}");
    }

    #[test]
    fn test_probe_covers_relationships_aggregates_identities_and_calculations() {
        let def = parse_def(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                author_id: Uuid;
                title: String;
            }
            relationships {
                belongs_to author: User [fk: author_id];
                has_many comments: Comment;
            }
            aggregates {
                comment_count: i64 = count(comments);
                first_title: Option<String> = first(comments, title);
            }
            identities {
                identity by_title: [title];
            }
            field_policies {
                field title {
                    authorize_if always;
                }
            }
            calculations {
                titled(prefix: String): String = concat(arg(prefix), title);
            }
            actions {
                read read { primary; }
            }
        }});
        let out = expand_ide_probe(&def).to_string();
        assert!(out.contains("author_id"), "missing fk probe: {out}");
        assert!(out.contains("comments"), "missing aggregate rel: {out}");
        assert!(out.contains("title"), "missing identity/field: {out}");
        assert!(out.contains("prefix"), "missing calc arg: {out}");
        assert!(
            out.contains("__ash_assert_resource"),
            "missing relationship resource probe: {out}"
        );
        assert!(out.contains("User"), "missing dest type: {out}");
        assert!(out.contains("Comment"), "missing dest type: {out}");
        assert!(
            out.contains("__ash_probe_dest"),
            "missing destination probe: {out}"
        );
        assert!(out.contains("__dest_stub"), "missing dest stub: {out}");
    }

    #[test]
    fn test_probe_aggregate_filter_on_dest_field() {
        let def = parse_def(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
            }
            relationships {
                has_many tickets: Ticket;
            }
            aggregates {
                open_ticket_count: Option<i64> = count(tickets, filter: status == "open");
            }
            actions {
                read read { primary; }
            }
        }});
        let out = expand_ide_probe(&def).to_string();
        assert!(out.contains("status"), "missing dest filter field: {out}");
        assert!(out.contains("Ticket"), "missing dest type: {out}");
        assert!(
            out.contains("__ash_probe_dest"),
            "missing dest filter probe: {out}"
        );
    }

    #[test]
    fn test_probe_lowers_calculation_types() {
        let def = parse_def(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
                title: String;
                price: i64;
                quantity: i64;
            }
            calculations {
                title_len: Option<i64> = string_length(title);
                total: i64 = price * quantity;
            }
            actions {
                read read { primary; }
            }
        }});
        let out = expand_ide_probe(&def).to_string();
        assert!(
            out.contains("__AshStrLen"),
            "missing string-length trait: {out}"
        );
        assert!(
            out.contains("__ash_calc_fits"),
            "missing declared-type fit: {out}"
        );
        assert!(out.contains("__ash_str_len"), "missing length probe: {out}");
    }

    #[test]
    fn test_probe_emits_dest_fk_for_has_many() {
        let def = parse_def(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
            }
            relationships {
                has_many comments: Comment [fk: ticket_id];
            }
            actions {
                read read { primary; }
            }
        }});
        let out = expand_ide_probe(&def).to_string();
        assert!(out.contains("ticket_id"), "missing dest fk: {out}");
        assert!(out.contains("Comment"), "missing dest type: {out}");
        assert!(
            out.contains("__ash_probe_dest"),
            "missing dest fk probe: {out}"
        );
    }

    #[test]
    fn test_probe_covers_generic_action_inputs_and_run_expr() {
        let def = parse_def(quote! {
            TestResource {
            attributes {
                id: Uuid [pk];
            }
            actions {
                generic summarize {
                    argument notes: String;
                    accept {
                        extra: String,
                    };
                    returns String;
                    run |input| async move { Ok(input.notes) };
                }
            }
        }});
        let out = expand_ide_probe(&def).to_string();
        assert!(out.contains("notes"), "missing generic arg: {out}");
        assert!(out.contains("extra"), "missing generic accept: {out}");
        assert!(
            out.contains("__ash_probe_run"),
            "missing generic run probe: {out}"
        );
        assert!(
            out.contains("TestResourceSummarizeInput"),
            "missing generic input type: {out}"
        );
    }

    #[test]
    fn test_probe_emits_filter_expr_like_set() {
        let def = parse_def(quote! {
            TestResource {
                attributes {
                    id: Uuid [pk];
                    archived: bool;
                }
                actions {
                    read read {
                        primary;
                        prepare filter(archived == false);
                    }
                }
            }
        });
        let out = expand_ide_probe(&def).to_string();
        assert!(out.contains("archived"), "missing filter field: {out}");
        assert!(out.contains("Eq"), "missing Eq operator: {out}");
        assert!(out.contains("Filter"), "missing Filter type: {out}");
        assert!(out.contains("TestResource"), "missing resource path: {out}");
    }

    #[test]
    fn test_probe_policy_eq_is_nil_and_relates_to() {
        let def = parse_def(quote! {
            TestResource {
                attributes {
                    id: Uuid [pk];
                    author_id: Uuid;
                    assignee_id: Option<Uuid>;
                    status: String;
                }
                relationships {
                    belongs_to author: User [fk: author_id];
                }
                actions {
                    read read { primary; }
                }
                policies {
                    policy always {
                        authorize_if relates_to(author);
                        authorize_if is_nil(assignee_id);
                        authorize_if eq(status, "open");
                    }
                }
            }
        });
        let out = expand_ide_probe(&def).to_string();
        assert!(out.contains("author"), "missing relates_to rel: {out}");
        assert!(
            out.contains("__ash_rel"),
            "relates_to should complete from the relationship namespace: {out}"
        );
        assert!(out.contains("assignee_id"), "missing is_nil field: {out}");
        assert!(out.contains("status"), "missing eq field: {out}");
        assert!(
            out.contains("__ash_assert_assignable"),
            "missing eq literal type check: {out}"
        );
        assert!(out.contains("open"), "missing eq literal: {out}");
    }

    #[test]
    fn test_probe_custom_and_before_action_paths() {
        let def = parse_def(quote! {
            TestResource {
                attributes {
                    id: Uuid [pk];
                    title: String;
                }
                calculations {
                    ranked: Option<String> [depends_on []] = custom(my_rank_calculator);
                }
                actions {
                    create open {
                        primary;
                        accept [title];
                        change before_action(normalize_title);
                        change custom(&AuditLogger);
                        change func(audit_logger);
                        validate custom(&MyValidator);
                        validate func(check_title);
                    }
                    read read { primary; }
                }
            }
        });
        let out = expand_ide_probe(&def).to_string();
        assert!(
            out.contains("BeforeActionFn"),
            "missing before_action type: {out}"
        );
        assert!(
            out.contains("normalize_title"),
            "missing before_action path: {out}"
        );
        assert!(
            out.contains("CustomChange"),
            "missing CustomChange bound: {out}"
        );
        assert!(
            out.contains("AuditLogger"),
            "missing custom change path: {out}"
        );
        assert!(
            out.contains("ChangeContext"),
            "missing change func context: {out}"
        );
        assert!(
            out.contains("CustomValidation"),
            "missing CustomValidation bound: {out}"
        );
        assert!(
            out.contains("MyValidator"),
            "missing custom validation path: {out}"
        );
        assert!(
            out.contains("ValidationContext"),
            "missing validation func context: {out}"
        );
        assert!(
            out.contains("my_rank_calculator"),
            "missing calc custom path: {out}"
        );
        assert!(
            out.contains("FieldMap"),
            "missing calc custom signature: {out}"
        );
    }

    #[test]
    fn test_probe_emits_slot_namespaces_not_builder_calls() {
        let def = parse_def(quote! {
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
                actor {
                    role: String;
                }
                actions {
                    create open {
                        primary;
                        accept [title];
                    }
                    read read { primary; }
                    update assign { accept [title]; }
                }
                policies {
                    policy action(open) | action(assign) {
                        authorize_if actor_eq(role = "admin");
                    }
                    policy action_type(read) {
                        authorize_if always;
                    }
                }
            }
        });
        let out = expand_ide_probe(&def).to_string();
        assert!(
            out.contains("__AshAcceptFields"),
            "missing accept namespace: {out}"
        );
        assert!(
            out.contains("__AshRelFields"),
            "missing rel namespace: {out}"
        );
        assert!(
            out.contains("__AshActionNames"),
            "missing action namespace: {out}"
        );
        assert!(
            out.contains("__AshActorFields"),
            "missing actor namespace: {out}"
        );
        assert!(out.contains("__ash_accept"), "missing accept bind: {out}");
        assert!(out.contains("__ash_actions"), "missing action bind: {out}");
        assert!(
            !out.contains("Context < :: ash_core :: NoDataLayer >"),
            "policy action probes should not instantiate builders: {out}"
        );
    }

    #[test]
    fn test_probe_store_through_and_default_fn() {
        let def = parse_def(quote! {
            TestResource {
                store PrimaryDb;
                attributes {
                    id: Uuid [pk];
                    token: String [default_fn: gen_token];
                }
                relationships {
                    many_to_many tags: Tag [through: PostTag, source_fk: post_id, dest_fk: tag_id];
                }
                actions {
                    read read { primary; }
                }
            }
        });
        let out = expand_ide_probe(&def).to_string();
        assert!(out.contains("StoreTag"), "missing store bound: {out}");
        assert!(out.contains("PrimaryDb"), "missing store type: {out}");
        assert!(out.contains("PostTag"), "missing through type: {out}");
        assert!(out.contains("gen_token"), "missing default_fn: {out}");
    }

    #[test]
    fn test_probe_notifiers_and_extensions() {
        let def = parse_def(quote! {
            TestResource {
                attributes {
                    id: Uuid [pk];
                }
                extensions [
                    &STATE_MACHINE
                ]
                notifiers [
                    &AUDIT_LOG_NOTIFIER
                ]
                actions {
                    read read { primary; }
                }
            }
        });
        let out = expand_ide_probe(&def).to_string();
        assert!(out.contains("Notifier"), "missing Notifier bound: {out}");
        assert!(
            out.contains("AUDIT_LOG_NOTIFIER"),
            "missing notifier path: {out}"
        );
        assert!(
            out.contains("ResourceExtension"),
            "missing ResourceExtension bound: {out}"
        );
        assert!(
            out.contains("STATE_MACHINE"),
            "missing extension path: {out}"
        );
    }

    #[test]
    fn test_probe_empty_accept_emits_slot_cursor() {
        let def = parse_def(quote! {
            TestResource {
                attributes {
                    id: Uuid [pk];
                    subject: String;
                }
                actions {
                    create open {
                        accept [];
                    }
                }
            }
        });
        let out = expand_ide_probe(&def).to_string();
        assert!(
            out.contains("__ash_slot"),
            "missing empty accept cursor: {out}"
        );
        assert!(
            out.contains("rust_analyzer"),
            "empty accept cursor must be rust-analyzer only: {out}"
        );
        assert!(
            out.contains("__ash_accept"),
            "empty accept should complete from the attribute namespace: {out}"
        );
    }
}
