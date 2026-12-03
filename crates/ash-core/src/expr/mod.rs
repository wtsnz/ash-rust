pub(crate) mod ast;
pub(crate) mod bind;
pub(crate) mod builder;
pub(crate) mod eval;
pub(crate) mod source;
pub(crate) mod template;
pub(crate) mod typecheck;

#[cfg(test)]
mod tests;

pub use ast::{
    BinaryOp, BuiltinFn, Expr, ExprRef, KeysetExpr, PlanNode, ProjectedExpr, Template, Traversal,
    TrustLevel, UnaryOp,
};
pub use bind::{
    bind_and_type, bind_expr, bind_filled_and_type, bind_filled_expr, check_literal_null_eq,
};
pub use eval::{EvalContext, EvalHost, RecordHost, SnapshotHost, compare_expr_values, eval_expr};
pub use source::{ExprSource, StaticExpr};
pub use template::{FillReport, TemplateEnv, fill_template};
pub use typecheck::{promote_numeric_types, synth_type, typecheck_expr, unify_branch_types};

use crate::error::{Error, Result};
use crate::resource::{AttrType, ResourceDef};
use crate::value::{FieldMap, Value};

/// How a calculation computes its value: either a pure [`Expr`] (compiled to SQL and
/// evaluated in memory) or a Rust callback.
#[derive(Clone, Copy, Debug)]
pub enum CalculationSource {
    Expr(ExprSource),
    Custom(fn(&FieldMap) -> Result<Value>),
}

#[derive(Clone, Copy, Debug)]
pub struct CalculationDef {
    pub name: &'static str,
    pub ty: AttrType,
    pub source: CalculationSource,
    pub arguments: &'static [crate::action::ArgumentDef],
    /// Required for opaque Rust callbacks. Callbacks receive only these fields and
    /// the expression's statically known dependencies.
    pub dependencies: Option<&'static [&'static str]>,
    /// Reviewed permission to expose a derived value over unreadable dependencies.
    /// Explicit policies on this calculation still apply.
    pub declassify: bool,
}

impl CalculationDef {
    pub const fn new(name: &'static str, ty: AttrType, source: ExprSource) -> Self {
        Self {
            name,
            ty,
            source: CalculationSource::Expr(source),
            arguments: &[],
            dependencies: None,
            declassify: false,
        }
    }

    pub const fn from_expr(name: &'static str, ty: AttrType, expr: fn() -> Expr) -> Self {
        Self::new(name, ty, ExprSource::dynamic(expr))
    }

    pub const fn custom(
        name: &'static str,
        ty: AttrType,
        callback: fn(&FieldMap) -> Result<Value>,
    ) -> Self {
        Self {
            name,
            ty,
            source: CalculationSource::Custom(callback),
            arguments: &[],
            dependencies: None,
            declassify: false,
        }
    }

    pub const fn with_arguments(
        name: &'static str,
        ty: AttrType,
        source: ExprSource,
        arguments: &'static [crate::action::ArgumentDef],
    ) -> Self {
        Self {
            name,
            ty,
            source: CalculationSource::Expr(source),
            arguments,
            dependencies: None,
            declassify: false,
        }
    }

    pub const fn custom_with_arguments(
        name: &'static str,
        ty: AttrType,
        callback: fn(&FieldMap) -> Result<Value>,
        arguments: &'static [crate::action::ArgumentDef],
    ) -> Self {
        Self {
            name,
            ty,
            source: CalculationSource::Custom(callback),
            arguments,
            dependencies: None,
            declassify: false,
        }
    }

    pub const fn is_custom(&self) -> bool {
        matches!(self.source, CalculationSource::Custom(_))
    }

    pub const fn expr_source(&self) -> Option<ExprSource> {
        match self.source {
            CalculationSource::Expr(src) => Some(src),
            CalculationSource::Custom(_) => None,
        }
    }

    pub const fn dependencies(mut self, fields: &'static [&'static str]) -> Self {
        self.dependencies = Some(fields);
        self
    }

    pub const fn declassify(mut self) -> Self {
        self.declassify = true;
        self
    }

    pub fn dependency_fields(&self) -> Result<Vec<String>> {
        if self.is_custom() && self.dependencies.is_none() {
            return Err(Error::Invalid(format!(
                "custom calculation `{}` must declare dependencies",
                self.name
            )));
        }
        let mut fields = Vec::new();
        if let CalculationSource::Expr(src) = self.source {
            fields.extend(src.get().local_fields.iter().cloned());
        }
        fields.extend(
            self.dependencies
                .unwrap_or_default()
                .iter()
                .map(|s| (*s).to_string()),
        );
        fields.sort_unstable();
        fields.dedup();
        Ok(fields)
    }

    /// Match the DSL's stored-input contract for handwritten definitions too.
    pub fn validate_dependencies(&self, resource: &ResourceDef) -> Result<Vec<String>> {
        let fields = self.dependency_fields()?;
        for field in &fields {
            if resource.attribute(field).is_none() && resource.calculation(field).is_none() {
                return Err(Error::Invalid(format!(
                    "calculation `{}` dependency `{field}` must be a stored attribute",
                    self.name
                )));
            }
            if self.is_custom() && resource.attribute(field).is_none() {
                return Err(Error::Invalid(format!(
                    "calculation `{}` dependency `{field}` must be a stored attribute",
                    self.name
                )));
            }
        }
        Ok(fields)
    }
}

pub fn apply_named(resource: &ResourceDef, row: &mut FieldMap, name: &str) -> Result<()> {
    apply_named_with_args(resource, row, name, &FieldMap::new())
}

pub fn apply_named_with_args(
    resource: &ResourceDef,
    row: &mut FieldMap,
    name: &str,
    args: &FieldMap,
) -> Result<()> {
    let env = TemplateEnv::empty().with_arguments(args);
    apply_named_with_env(resource, row, name, &env)
}

pub fn apply_named_with_env(
    resource: &ResourceDef,
    row: &mut FieldMap,
    name: &str,
    env: &TemplateEnv<'_>,
) -> Result<()> {
    let mut visiting = Vec::new();
    apply_named_inner(resource, row, name, env, &mut visiting)
}

fn apply_named_inner(
    resource: &ResourceDef,
    row: &mut FieldMap,
    name: &str,
    env: &TemplateEnv<'_>,
    visiting: &mut Vec<&'static str>,
) -> Result<()> {
    let Some(calc) = resource.calculation(name) else {
        return Ok(());
    };
    if visiting.contains(&calc.name) {
        return Err(Error::Invalid(format!(
            "cyclic calculation reference `{}` on {}",
            calc.name, resource.name
        )));
    }
    visiting.push(calc.name);
    let result = (|| -> Result<Value> {
        let dependencies = calc.validate_dependencies(resource)?;
        match calc.source {
            CalculationSource::Custom(callback) => {
                let inputs = dependencies
                    .iter()
                    .filter_map(|dep| row.get(dep).map(|value| (dep.clone(), value.clone())))
                    .collect();
                callback(&inputs)
            }
            CalculationSource::Expr(src) => {
                check_literal_null_eq(&src.get().expr)?;
                // Sibling calculations inherit actor/tenant/context from `env`, but NOT
                // the outer calculation's arguments.
                let empty_args = FieldMap::new();
                let sibling_env = TemplateEnv {
                    actor: env.actor,
                    tenant: env.tenant,
                    arguments: &empty_args,
                    argument_defs: &[],
                    context: env.context,
                    atomic_update: None,
                    now: env.now.clone(),
                };
                for dep in &dependencies {
                    if resource.calculation(dep).is_some() && !row.contains_key(dep) {
                        apply_named_inner(resource, row, dep, &sibling_env, visiting)?;
                    }
                }
                let calc_env = TemplateEnv {
                    actor: env.actor,
                    tenant: env.tenant,
                    arguments: env.arguments,
                    argument_defs: calc.arguments,
                    context: env.context,
                    atomic_update: env.atomic_update,
                    now: env.now.clone(),
                };
                let resolved = src.resolve(&calc_env)?;
                eval_expr(&resolved, &EvalContext::record(resource, row))
            }
        }
    })();
    visiting.pop();
    let value = result?;
    row.insert(calc.name.to_string(), value);
    Ok(())
}
