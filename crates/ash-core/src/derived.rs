//! Derived-value transport shared with data layers. Only the presenter exposes values.

use crate::{Actor, FieldMap, ResourceDef, Result, Sort, TemplateEnv, Value};

const PREFIX: &str = "__ash_projected_";

/// Private query-result column carrying a projected derived value alongside its
/// trusted value. The presenter ignores undeclared columns.
pub fn projected_name(field: &str) -> String {
    format!("{PREFIX}{field}")
}

/// SQL aliases use the aggregate's ordinal to stay below database identifier limits.
pub fn projected_column(resource: &ResourceDef, field: &str) -> String {
    let index = resource
        .aggregates
        .iter()
        .position(|aggregate| aggregate.name == field)
        .expect("projected aggregate belongs to its resource");
    format!("{PREFIX}{index}")
}

pub fn projected_value<'a>(fields: &'a FieldMap, field: &str) -> Option<&'a Value> {
    fields
        .get(&projected_name(field))
        .or_else(|| fields.get(field))
}

pub fn sort_value<'a>(fields: &'a FieldMap, sort: &Sort) -> Option<&'a Value> {
    if sort.projected {
        projected_value(fields, &sort.field)
    } else {
        fields.get(&sort.field)
    }
}

pub fn projected_fields(fields: &FieldMap) -> FieldMap {
    into_projected_fields(fields.clone())
}

pub fn into_projected_fields(mut fields: FieldMap) -> FieldMap {
    let values: Vec<_> = fields
        .iter()
        .filter_map(|(name, value)| {
            name.strip_prefix(PREFIX)
                .map(|field| (field.to_string(), value.clone()))
        })
        .collect();
    for (name, value) in values {
        fields.remove(&projected_name(&name));
        if let Some(field) = fields.get_mut(&name) {
            *field = value;
        }
    }
    fields
}

/// An opaque callback declaring a whole composite needs every nested field visible.
/// This prevents a declaration of `profile` from granting its hidden child fields.
pub fn calculation_visible(
    resource: &ResourceDef,
    actor: Option<&Actor>,
    row: &FieldMap,
    name: &str,
) -> Result<bool> {
    let env = TemplateEnv::empty().with_actor(actor);
    calculation_visible_with_env(resource, &env, row, name)
}

pub fn calculation_visible_with_env(
    resource: &ResourceDef,
    env: &TemplateEnv<'_>,
    row: &FieldMap,
    name: &str,
) -> Result<bool> {
    if crate::policy::field_read_condition_with_env(resource, name, env)?
        .is_some_and(|condition| !condition.matches_on(resource, row))
    {
        return Ok(false);
    }
    if let Some(calc) = resource.calculation(name)
        && calc.is_custom()
        && !calc.declassify
    {
        for dependency in calc.validate_dependencies(resource)? {
            let attribute = resource
                .attribute(&dependency)
                .expect("validated dependency");
            let value = row.get(&dependency).cloned().unwrap_or(Value::Null);
            if crate::presentation::project_value_with_env(attribute.ty, env, value)?
                .has_forbidden()
            {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Do not invoke a hidden calculation merely to discard its result. A callback error
/// or an overflowing expression would otherwise expose a hidden operand.
pub fn apply_calculation(
    resource: &ResourceDef,
    actor: Option<&Actor>,
    row: &mut FieldMap,
    name: &str,
    args: &FieldMap,
    trusted: bool,
) -> Result<()> {
    let env = TemplateEnv::empty().with_actor(actor).with_arguments(args);
    apply_calculation_with_env(resource, &env, row, name, trusted)
}

/// Evaluates `name` with full [`TemplateEnv`] (actor, tenant, context, arguments) and
/// writes both its raw and reader-projected values onto `row`.
pub fn apply_calculation_with_env(
    resource: &ResourceDef,
    env: &TemplateEnv<'_>,
    row: &mut FieldMap,
    name: &str,
    trusted: bool,
) -> Result<()> {
    let visible = calculation_visible_with_env(resource, env, row, name)?;
    if trusted || visible {
        crate::apply_named_with_env(resource, row, name, env)?;
    } else {
        row.insert(name.to_string(), Value::Null);
    }
    let projected = if visible {
        row.get(name).cloned().unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    row.insert(projected_name(name), projected);
    Ok(())
}

/// A calculation pre-resolved once per query (dependencies validated, templates filled with
/// query-anchored `now()`, and visibility filter compiled) so multi-row reads only evaluate
/// the expression per row.
pub struct PreparedCalculation<'a> {
    resource: &'a ResourceDef,
    name: &'static str,
    projected_name: String,
    trusted: bool,
    visibility: Option<crate::Filter>,
    body: PreparedCalcBody,
    env: TemplateEnv<'a>,
}

enum PreparedCalcBody {
    Missing,
    Expr {
        expr: std::borrow::Cow<'static, crate::Expr>,
        siblings: Vec<PreparedSibling>,
    },
    Custom {
        callback: fn(&FieldMap) -> Result<Value>,
        dependencies: Vec<String>,
        composite_deps: Vec<(String, crate::AttrType)>,
    },
}

struct PreparedSibling {
    name: &'static str,
    body: PreparedSiblingBody,
}

enum PreparedSiblingBody {
    Expr(std::borrow::Cow<'static, crate::Expr>),
    Custom {
        callback: fn(&FieldMap) -> Result<Value>,
        dependencies: Vec<String>,
    },
}

impl<'a> PreparedCalculation<'a> {
    /// Pre-resolves calculation `name` on `resource` using `env` (caller should anchor `now`
    /// once per query on `env`).
    pub fn prepare(
        resource: &'a ResourceDef,
        env: TemplateEnv<'a>,
        name: &str,
        trusted: bool,
    ) -> Result<Self> {
        let Some(calc) = resource.calculation(name) else {
            return Ok(Self {
                resource,
                name: "",
                projected_name: projected_name(name),
                trusted,
                visibility: None,
                body: PreparedCalcBody::Missing,
                env,
            });
        };
        let visibility = crate::policy::field_read_condition_with_env(resource, calc.name, &env)?;
        let dependencies = calc.validate_dependencies(resource)?;
        let body = match calc.source {
            crate::CalculationSource::Custom(callback) => {
                let mut composite_deps = Vec::new();
                if !calc.declassify {
                    for dep in &dependencies {
                        let attr = resource.attribute(dep).expect("validated dependency");
                        if crate::presentation::is_composite_attr_type(attr.ty) {
                            composite_deps.push((dep.clone(), attr.ty));
                        }
                    }
                }
                PreparedCalcBody::Custom {
                    callback,
                    dependencies,
                    composite_deps,
                }
            }
            crate::CalculationSource::Expr(src) => {
                let mut visiting = vec![calc.name];
                let mut siblings = Vec::new();
                // Sibling calculations inherit actor/tenant/context/now, NOT outer calculation args.
                let sibling_env = TemplateEnv::from_parts(env.actor, env.tenant, env.context);
                let sibling_env = match env.now.clone() {
                    Some(now) => sibling_env.with_now(now),
                    None => sibling_env,
                };
                for dep in &dependencies {
                    if let Some(dep_calc) = resource.calculation(dep) {
                        prepare_sibling(
                            resource,
                            dep_calc,
                            &sibling_env,
                            &mut visiting,
                            &mut siblings,
                        )?;
                    }
                }
                let calc_env = env.clone().with_argument_defs(calc.arguments);
                let resolved = src.resolve(&calc_env)?;
                PreparedCalcBody::Expr {
                    expr: resolved,
                    siblings,
                }
            }
        };
        Ok(Self {
            resource,
            name: calc.name,
            projected_name: projected_name(calc.name),
            trusted,
            visibility,
            body,
            env,
        })
    }

    /// Evaluates this prepared calculation against `row` using `host` (e.g. `MemoryHost` or
    /// `RecordHost`) and writes both its raw and reader-projected values onto `row`.
    pub fn apply(&self, row: &mut FieldMap, host: &dyn crate::EvalHost) -> Result<()> {
        if matches!(self.body, PreparedCalcBody::Missing) {
            return Ok(());
        }
        let mut visible = self
            .visibility
            .as_ref()
            .is_none_or(|cond| cond.matches_on(self.resource, row));
        if visible && let PreparedCalcBody::Custom { composite_deps, .. } = &self.body {
            for (dep, ty) in composite_deps {
                let value = row.get(dep).cloned().unwrap_or(Value::Null);
                if crate::presentation::project_value_with_env(*ty, &self.env, value)?
                    .has_forbidden()
                {
                    visible = false;
                    break;
                }
            }
        }
        if self.trusted || visible {
            let value = match &self.body {
                PreparedCalcBody::Missing => unreachable!(),
                PreparedCalcBody::Custom {
                    callback,
                    dependencies,
                    ..
                } => {
                    let inputs = dependencies
                        .iter()
                        .filter_map(|dep| row.get(dep).map(|value| (dep.clone(), value.clone())))
                        .collect();
                    callback(&inputs)?
                }
                PreparedCalcBody::Expr { expr, siblings } => {
                    for sibling in siblings {
                        if !row.contains_key(sibling.name) {
                            let val = match &sibling.body {
                                PreparedSiblingBody::Expr(expr) => crate::eval_expr(
                                    expr,
                                    &crate::EvalContext::new(self.resource, row, host),
                                )?,
                                PreparedSiblingBody::Custom {
                                    callback,
                                    dependencies,
                                } => {
                                    let inputs = dependencies
                                        .iter()
                                        .filter_map(|dep| {
                                            row.get(dep).map(|value| (dep.clone(), value.clone()))
                                        })
                                        .collect();
                                    callback(&inputs)?
                                }
                            };
                            row.insert(sibling.name.to_string(), val);
                        }
                    }
                    crate::eval_expr(expr, &crate::EvalContext::new(self.resource, row, host))?
                }
            };
            row.insert(self.name.to_string(), value);
        } else {
            row.insert(self.name.to_string(), Value::Null);
        }
        let projected = if visible {
            row.get(self.name).cloned().unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        row.insert(self.projected_name.clone(), projected);
        Ok(())
    }
}

fn prepare_sibling(
    resource: &ResourceDef,
    calc: &crate::CalculationDef,
    env: &TemplateEnv<'_>,
    visiting: &mut Vec<&'static str>,
    out: &mut Vec<PreparedSibling>,
) -> Result<()> {
    if visiting.contains(&calc.name) {
        return Err(crate::Error::Invalid(format!(
            "cyclic calculation reference `{}` on {}",
            calc.name, resource.name
        )));
    }
    if out.iter().any(|existing| existing.name == calc.name) {
        return Ok(());
    }
    visiting.push(calc.name);
    let dependencies = calc.validate_dependencies(resource)?;
    let body = match calc.source {
        crate::CalculationSource::Custom(callback) => PreparedSiblingBody::Custom {
            callback,
            dependencies,
        },
        crate::CalculationSource::Expr(src) => {
            for dep in &dependencies {
                if let Some(dep_calc) = resource.calculation(dep) {
                    prepare_sibling(resource, dep_calc, env, visiting, out)?;
                }
            }
            let calc_env = env.clone().with_argument_defs(calc.arguments);
            let resolved = src.resolve(&calc_env)?;
            PreparedSiblingBody::Expr(resolved)
        }
    };
    visiting.pop();
    out.push(PreparedSibling {
        name: calc.name,
        body,
    });
    Ok(())
}
