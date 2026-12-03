//! Atomic updates, as Ash runs them: an update written as one statement in the data layer,
//! rather than read, changed in memory and written back. Each change says what it sets as
//! an [`Expr`] over the record as the data layer holds it, and each validation (and the
//! write policies, and a state machine's transition) says when the update must fail. The
//! data layer evaluates all of it in the statement, against the record as it is then, so
//! a concurrent write can't slip between a read and the update.
//!
//! An action runs atomically when everything in it can: `require_atomic` (true by
//! default, as in Ash) makes an update or soft destroy fail with `Error::MustBeAtomic`
//! rather than fall back to reading first whenever either the action or its data layer
//! cannot run it atomically.

use std::fmt;
use std::sync::Arc;

use crate::actor::Actor;
use crate::error::Error;
use crate::expr::{EvalContext, EvalHost, Expr, eval_expr};
use crate::resource::ResourceDef;
use crate::value::{FieldMap, Value};

/// When an atomic update must fail, and the error it fails with.
#[derive(Clone)]
pub struct AtomicCondition {
    /// The update fails when this holds for the record as the data layer holds it.
    pub fails_when: Expr,
    /// Attributes of the record the error reports, read in the same statement.
    pub reports: Vec<String>,
    /// The error, from the reported attributes.
    pub error: Arc<dyn Fn(&FieldMap) -> Error + Send + Sync>,
}

impl AtomicCondition {
    pub fn new(
        fails_when: Expr,
        reports: Vec<String>,
        error: impl Fn(&FieldMap) -> Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            fails_when,
            reports,
            error: Arc::new(error),
        }
    }

    /// A condition whose error doesn't depend on the record.
    pub fn failing_with(
        fails_when: Expr,
        error: impl Fn() -> Error + Send + Sync + 'static,
    ) -> Self {
        Self::new(fails_when, Vec::new(), move |_| error())
    }
}

impl fmt::Debug for AtomicCondition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AtomicCondition")
            .field("fails_when", &self.fails_when)
            .field("reports", &self.reports)
            .finish()
    }
}

/// An update as one statement: what it sets, and when it fails. The data layer checks
/// every condition, in order, against each record the update's query selects, before
/// setting anything; every expression reads the record as it was before the update.
#[derive(Clone, Debug, Default)]
pub struct AtomicUpdate {
    pub set: Vec<(String, Expr)>,
    pub conditions: Vec<AtomicCondition>,
}

impl AtomicUpdate {
    /// What `field` will hold after the update: what it's set to, or what it holds.
    pub fn value_of(&self, field: &str) -> Expr {
        self.set
            .iter()
            .rev()
            .find(|(name, _)| name == field)
            .map(|(_, expr)| expr.clone())
            .unwrap_or_else(|| Expr::field(field))
    }

    /// Sets `field` to `expr`, replacing what an earlier change set it to.
    pub fn set(&mut self, field: impl Into<String>, expr: Expr) {
        let field = field.into();
        self.set.retain(|(name, _)| *name != field);
        self.set.push((field, expr));
    }

    /// Checks the conditions and applies the update to `row`, as a data layer that holds
    /// its records in memory does. On success, returns the updated record.
    pub fn apply(
        &self,
        resource: &ResourceDef,
        row: &FieldMap,
        host: &dyn EvalHost,
    ) -> Result<FieldMap, Error> {
        let ctx = EvalContext::new(resource, row, host);
        for condition in &self.conditions {
            if eval_expr(&condition.fails_when, &ctx)? == Value::Bool(true) {
                return Err((condition.error)(row));
            }
        }
        let mut values = Vec::with_capacity(self.set.len());
        for (name, expr) in &self.set {
            values.push((name.clone(), eval_expr(expr, &ctx)?));
        }
        let mut updated = row.clone();
        updated.extend(values);
        Ok(updated)
    }
}

/// What a change, a validation or a policy contributes to an atomic update.
#[derive(Clone, Debug)]
pub enum Atomic {
    /// It can run in the statement: values to set, and conditions to check.
    Atomic {
        set: Vec<(String, Expr)>,
        conditions: Vec<AtomicCondition>,
    },
    /// It can't: why not.
    NotAtomic(String),
}

impl Atomic {
    /// Contributes nothing: it holds whatever the record.
    pub fn nothing() -> Self {
        Self::Atomic {
            set: Vec::new(),
            conditions: Vec::new(),
        }
    }

    pub fn conditions(conditions: Vec<AtomicCondition>) -> Self {
        Self::Atomic {
            set: Vec::new(),
            conditions,
        }
    }

    pub fn not_atomic(reason: impl Into<String>) -> Self {
        Self::NotAtomic(reason.into())
    }
}

/// What a custom change or validation sees when asked how it runs atomically.
pub struct AtomicContext<'a> {
    pub resource: &'static ResourceDef,
    pub action: &'static crate::action::ActionDef,
    pub actor: Option<&'a Actor>,
    pub tenant: Option<&'a str>,
    pub arguments: &'a FieldMap,
    /// The update as planned so far: what earlier changes set.
    pub update: &'a AtomicUpdate,
}

impl AtomicContext<'_> {
    /// What `field` will hold after the update, as far as the update is planned.
    pub fn value_of(&self, field: &str) -> Expr {
        match self.arguments.get(field) {
            Some(value) if self.resource.attribute(field).is_none() => Expr::Lit(value.clone()),
            _ => self.update.value_of(field),
        }
    }
}
