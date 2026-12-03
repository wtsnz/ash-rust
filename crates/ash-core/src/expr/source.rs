use std::borrow::Cow;
use std::fmt;

use crate::error::Result;

use super::ast::Expr;
use super::bind::check_literal_null_eq;
use super::template::{FillReport, TemplateEnv, fill_template};

/// Immutable, pre-analyzed expression cached once per process in a `static OnceLock`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaticExpr {
    pub expr: Expr,
    /// True if any `Expr::Template(_)`, `BuiltinFn::Now`/`Today`, or unbound `Fragment` appears.
    pub has_templates: bool,
    /// True if any `Expr::Fragment(_)` appears anywhere.
    pub has_fragments: bool,
    /// True if any `Expr::Exists`, `Expr::Parent`, or non-empty `ExprRef::path` appears.
    pub has_relations: bool,
    /// True if the raw, unfilled expression compares against a literal `Null` via `==` or `!=`.
    pub has_literal_null_eq: bool,
    /// Deduplicated, sorted local field names referenced across all branches
    /// (including `SqlFragment` field parts and unused `Coalesce`/`If` branches).
    pub local_fields: Vec<String>,
}

impl StaticExpr {
    pub fn new(expr: Expr) -> Self {
        let has_templates = expr.has_templates();
        let has_fragments = expr.contains_fragment();
        let has_relations = expr.has_relations();
        let has_literal_null_eq = check_literal_null_eq(&expr).is_err();
        let mut raw_fields = Vec::new();
        expr.collect_local_fields(&mut raw_fields);
        let mut local_fields: Vec<String> = raw_fields.into_iter().map(str::to_owned).collect();
        local_fields.sort_unstable();
        local_fields.dedup();
        Self {
            expr,
            has_templates,
            has_fragments,
            has_relations,
            has_literal_null_eq,
            local_fields,
        }
    }
}

/// `const`-constructible, `Copy` handle stored inside `ResourceDef` metadata.
#[derive(Clone, Copy)]
pub enum ExprSource {
    /// Zero-allocation borrow after first initialization (emitted by `ash-macros`
    /// and `ash_core::static_expr!`).
    Cached(fn() -> &'static StaticExpr),
    /// Convenience fallback for ad-hoc handwritten `ResourceDef` test fixtures.
    Dynamic(fn() -> Expr),
}

impl fmt::Debug for ExprSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cached(func) => f
                .debug_tuple("ExprSource::Cached")
                .field(&func().expr)
                .finish(),
            Self::Dynamic(func) => f.debug_tuple("ExprSource::Dynamic").field(&func()).finish(),
        }
    }
}

impl ExprSource {
    pub const fn cached(f: fn() -> &'static StaticExpr) -> Self {
        Self::Cached(f)
    }

    pub const fn dynamic(f: fn() -> Expr) -> Self {
        Self::Dynamic(f)
    }

    /// Borrow without allocation when cached; build once if `Dynamic`.
    pub fn get(&self) -> Cow<'static, StaticExpr> {
        match self {
            Self::Cached(f) => Cow::Borrowed(f()),
            Self::Dynamic(f) => Cow::Owned(StaticExpr::new(f())),
        }
    }

    /// Fast-path template fill: returns `Cow::Borrowed(&expr)` with zero allocations
    /// when `Cached` and `has_templates == false`.
    pub fn resolve(&self, env: &TemplateEnv<'_>) -> Result<Cow<'static, Expr>> {
        let (expr, _) = self.resolve_with_report(env)?;
        Ok(expr)
    }

    /// Template fill returning both the resolved expression and the [`FillReport`].
    /// Validates literal-null equality comparisons on the raw expression prior to filling
    /// so filled `Null` template values never trigger false positives.
    pub fn resolve_with_report(
        &self,
        env: &TemplateEnv<'_>,
    ) -> Result<(Cow<'static, Expr>, FillReport)> {
        match self {
            Self::Cached(f) => {
                let static_expr = f();
                if static_expr.has_literal_null_eq {
                    check_literal_null_eq(&static_expr.expr)?;
                }
                if !static_expr.has_templates {
                    return Ok((Cow::Borrowed(&static_expr.expr), FillReport::default()));
                }
                let (filled, report) = fill_template(&static_expr.expr, env)?;
                Ok((Cow::Owned(filled), report))
            }
            Self::Dynamic(f) => {
                let expr = f();
                check_literal_null_eq(&expr)?;
                if !expr.has_templates() {
                    return Ok((Cow::Owned(expr), FillReport::default()));
                }
                let (filled, report) = fill_template(&expr, env)?;
                Ok((Cow::Owned(filled), report))
            }
        }
    }
}
