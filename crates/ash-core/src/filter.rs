use crate::expr::{EvalContext, Expr, KeysetExpr, PlanNode, ProjectedExpr, eval_expr};
use crate::read_plan::ClientExpr;
use crate::resource::ResourceDef;
use crate::trusted_nodes::BoundFragment;
use crate::value::{FieldMap, Value};

/// A boolean query or policy predicate wrapping the unified [`Expr`] AST,
/// mirroring Elixir Ash's `Ash.Filter`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Filter(Expr);

impl Filter {
    pub fn true_() -> Self {
        Self(Expr::true_())
    }

    pub fn false_() -> Self {
        Self(Expr::false_())
    }

    pub fn from_expr(expr: Expr) -> Self {
        Self(expr)
    }

    pub fn into_expr(self) -> Expr {
        self.0
    }

    pub fn as_expr(&self) -> &Expr {
        &self.0
    }

    pub fn is_true(&self) -> bool {
        self.0.is_true()
    }

    pub fn is_false(&self) -> bool {
        self.0.is_false()
    }

    pub(crate) fn data_layer(fragment: BoundFragment) -> Self {
        Self(Expr::fragment(fragment))
    }

    pub(crate) fn keyset(inner: Filter) -> Self {
        Self(Expr::Plan(Box::new(PlanNode::Keyset(KeysetExpr::new(
            inner.0,
        )))))
    }

    pub(crate) fn projected(inner: Filter) -> Self {
        Self(Expr::Plan(Box::new(PlanNode::Projected(
            ProjectedExpr::new(inner.0),
        ))))
    }

    pub(crate) fn client(client: ClientExpr<Filter>) -> Self {
        Self(Expr::Plan(Box::new(PlanNode::Client(ClientExpr::new(
            client.0.0,
        )))))
    }

    pub fn related(relationship: impl Into<String>, filter: Filter) -> Self {
        Self(Expr::exists([relationship.into()], filter.0))
    }

    /// The list `field` holds `value`, as Ash's `has/2`.
    pub fn has(field: impl Into<String>, value: impl Into<Value>) -> Self {
        Self(Expr::field(field).has(Expr::lit(value)))
    }

    pub fn eq(field: impl Into<String>, value: impl Into<Value>) -> Self {
        Self(Expr::field(field).eq(Expr::lit(value)))
    }

    pub fn ne(field: impl Into<String>, value: impl Into<Value>) -> Self {
        Self(Expr::field(field).ne(Expr::lit(value)))
    }

    pub fn is_nil(field: impl Into<String>) -> Self {
        Self(Expr::field(field).is_nil())
    }

    pub fn gt(field: impl Into<String>, value: impl Into<Value>) -> Self {
        Self(Expr::field(field).gt(Expr::lit(value)))
    }

    pub fn gte(field: impl Into<String>, value: impl Into<Value>) -> Self {
        Self(Expr::field(field).gte(Expr::lit(value)))
    }

    pub fn lt(field: impl Into<String>, value: impl Into<Value>) -> Self {
        Self(Expr::field(field).lt(Expr::lit(value)))
    }

    pub fn lte(field: impl Into<String>, value: impl Into<Value>) -> Self {
        Self(Expr::field(field).lte(Expr::lit(value)))
    }

    pub fn contains(field: impl Into<String>, substring: impl Into<String>) -> Self {
        Self(Expr::field(field).contains(Expr::lit(substring.into())))
    }

    pub fn starts_with(field: impl Into<String>, prefix: impl Into<String>) -> Self {
        Self(Expr::field(field).starts_with(Expr::lit(prefix.into())))
    }

    pub fn ends_with(field: impl Into<String>, suffix: impl Into<String>) -> Self {
        Self(Expr::field(field).ends_with(Expr::lit(suffix.into())))
    }

    pub fn like(field: impl Into<String>, pattern: impl Into<String>) -> Self {
        Self(Expr::field(field).like(Expr::lit(pattern.into())))
    }

    pub fn ilike(field: impl Into<String>, pattern: impl Into<String>) -> Self {
        Self(Expr::field(field).ilike(Expr::lit(pattern.into())))
    }

    pub fn in_list(
        field: impl Into<String>,
        values: impl IntoIterator<Item = impl Into<Value>>,
    ) -> Self {
        Self(Expr::field(field).in_list(values))
    }

    pub(crate) fn collect_trusted_fields<'a>(&'a self, out: &mut Vec<&'a str>) {
        self.0.collect_trusted_fields(out);
    }

    pub fn collect_fields<'a>(&'a self, out: &mut Vec<&'a str>) {
        self.0.collect_fields(out);
    }

    pub fn and(parts: impl IntoIterator<Item = Filter>) -> Self {
        Self(Expr::and(parts.into_iter().map(Filter::into_expr)))
    }

    pub fn or(parts: impl IntoIterator<Item = Filter>) -> Self {
        Self(Expr::or(parts.into_iter().map(Filter::into_expr)))
    }

    /// Evaluates the filter against one record. Without attribute types, text
    /// matching here is case-sensitive even for `CiString` fields; use
    /// [`Filter::matches_on`] when the resource is known. A comparison with a null
    /// field is unknown, as in SQL, so `NOT` over it does not match either.
    pub fn matches(&self, fields: &FieldMap) -> bool {
        eval_expr(&self.0, &EvalContext::untyped(fields)).ok() == Some(Value::Bool(true))
    }

    /// Evaluates the filter against one record of `resource`, so text filters on
    /// `CiString` attributes and calculations ignore case as they do in the data layers.
    pub fn matches_on(&self, resource: &ResourceDef, fields: &FieldMap) -> bool {
        self.snapshot_match(resource, fields) == crate::FilterMatch::Match
    }
}

impl From<Expr> for Filter {
    fn from(expr: Expr) -> Self {
        Self(expr)
    }
}

impl From<Filter> for Expr {
    fn from(filter: Filter) -> Self {
        filter.0
    }
}

/// SQL `AND` over three-valued results: false wins, then unknown.
pub fn all_of(results: impl IntoIterator<Item = Option<bool>>) -> Option<bool> {
    let mut unknown = false;
    for result in results {
        match result {
            Some(false) => return Some(false),
            None => unknown = true,
            Some(true) => {}
        }
    }
    if unknown { None } else { Some(true) }
}

/// SQL `OR` over three-valued results: true wins, then unknown.
pub fn any_of(results: impl IntoIterator<Item = Option<bool>>) -> Option<bool> {
    let mut unknown = false;
    for result in results {
        match result {
            Some(true) => return Some(true),
            None => unknown = true,
            Some(false) => {}
        }
    }
    if unknown { None } else { Some(false) }
}

/// SQL `IN`: unknown for a null value, or when nothing matched but the list holds a null.
pub fn in_list(
    got: Option<&Value>,
    values: &[Value],
    same: impl Fn(&Value, &Value) -> bool,
) -> Option<bool> {
    let got = got.filter(|got| !got.is_null())?;
    if values
        .iter()
        .any(|value| !value.is_null() && same(got, value))
    {
        Some(true)
    } else if values.iter().any(Value::is_null) {
        None
    } else {
        Some(false)
    }
}

/// Whether `text` matches the SQL `LIKE` `pattern`: `%` matches any run of characters,
/// `_` any one character, and `\` makes the next character literal.
pub fn like_matches(text: &str, pattern: &str) -> bool {
    #[derive(Clone, Copy)]
    enum Token {
        Any,
        One,
        Char(char),
    }
    let mut tokens = Vec::new();
    let mut chars = pattern.chars();
    while let Some(ch) = chars.next() {
        tokens.push(match ch {
            '%' => Token::Any,
            '_' => Token::One,
            '\\' => Token::Char(chars.next().unwrap_or('\\')),
            other => Token::Char(other),
        });
    }
    let text: Vec<char> = text.chars().collect();
    let mut matched = vec![false; tokens.len() + 1];
    matched[0] = true;
    for (j, token) in tokens.iter().enumerate() {
        if matches!(token, Token::Any) {
            matched[j + 1] = matched[j];
        }
    }
    for ch in text {
        let mut next = vec![false; tokens.len() + 1];
        for (j, token) in tokens.iter().enumerate() {
            next[j + 1] = match token {
                Token::Any => next[j] || matched[j + 1],
                Token::One => matched[j],
                Token::Char(want) => matched[j] && *want == ch,
            };
        }
        matched = next;
    }
    matched[tokens.len()]
}

pub fn text_matches(
    got: Option<&Value>,
    needle: &str,
    case_insensitive: bool,
    test: impl Fn(&str, &str) -> bool,
) -> bool {
    let Some(Value::String(text)) = got else {
        return false;
    };
    if case_insensitive {
        test(&text.to_lowercase(), &needle.to_lowercase())
    } else {
        test(text, needle)
    }
}

impl std::ops::Not for Filter {
    type Output = Self;

    fn not(self) -> Self {
        Self(!self.0)
    }
}

impl std::ops::BitAnd for Filter {
    type Output = Self;

    fn bitand(self, rhs: Self) -> Self {
        Self::and([self, rhs])
    }
}

impl std::ops::BitAnd<&Filter> for Filter {
    type Output = Self;

    fn bitand(self, rhs: &Filter) -> Self {
        Self::and([self, rhs.clone()])
    }
}

impl std::ops::BitAnd<Filter> for &Filter {
    type Output = Filter;

    fn bitand(self, rhs: Filter) -> Filter {
        Filter::and([self.clone(), rhs])
    }
}

impl std::ops::BitAnd<&Filter> for &Filter {
    type Output = Filter;

    fn bitand(self, rhs: &Filter) -> Filter {
        Filter::and([self.clone(), rhs.clone()])
    }
}

impl std::ops::BitOr for Filter {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self::or([self, rhs])
    }
}

impl std::ops::BitOr<&Filter> for Filter {
    type Output = Self;

    fn bitor(self, rhs: &Filter) -> Self {
        Self::or([self, rhs.clone()])
    }
}

impl std::ops::BitOr<Filter> for &Filter {
    type Output = Filter;

    fn bitor(self, rhs: Filter) -> Filter {
        Filter::or([self.clone(), rhs])
    }
}

impl std::ops::BitOr<&Filter> for &Filter {
    type Output = Filter;

    fn bitor(self, rhs: &Filter) -> Filter {
        Filter::or([self.clone(), rhs.clone()])
    }
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::Filter;
    use crate::expr::Expr;
    use crate::fields;
    use crate::value::Value;

    #[test]
    fn eq_and_or() {
        let id = Uuid::nil();
        let open = fields! {
            "id" => id,
            "status" => "open",
        };

        assert!(Filter::eq("status", "open").matches(&open));
        assert!(!Filter::eq("status", "closed").matches(&open));
        assert!(
            Filter::or([Filter::eq("status", "closed"), Filter::eq("status", "open")])
                .matches(&open)
        );
        assert!(
            !Filter::and([Filter::eq("status", "open"), Filter::eq("status", "closed")])
                .matches(&open)
        );
    }

    #[test]
    fn nil_matches_missing_and_null() {
        let empty = fields! {};
        let null = fields! { "assignee_id" => Option::<Uuid>::None };
        let set = fields! { "assignee_id" => Uuid::nil() };

        assert!(Filter::is_nil("assignee_id").matches(&empty));
        assert!(Filter::is_nil("assignee_id").matches(&null));
        assert!(!Filter::is_nil("assignee_id").matches(&set));
    }

    #[test]
    fn ne_matches_sql_null_semantics() {
        let empty = fields! {};
        let null = fields! { "status" => Value::Null };
        let draft = fields! { "status" => "draft" };
        let published = fields! { "status" => "published" };

        let ne_published = Filter::ne("status", "published");

        // SQL: NULL <> 'published' is unknown -> does not match
        assert!(!ne_published.matches(&empty));
        assert!(!ne_published.matches(&null));

        // Non-null unequal matches:
        assert!(ne_published.matches(&draft));

        // Equal does not match:
        assert!(!ne_published.matches(&published));

        // Strict SQL 3VL: `!= null` evaluates to null (never matches); use `!is_nil` instead.
        let ne_null = Filter::ne("status", Value::Null);
        assert!(!ne_null.matches(&draft));
        assert!(!ne_null.matches(&null));

        let not_nil = !Filter::is_nil("status");
        assert!(!not_nil.matches(&empty));
        assert!(!not_nil.matches(&null));
        assert!(not_nil.matches(&draft));
        assert!(not_nil.matches(&published));
    }

    #[test]
    fn and_or_collapse_true_false() {
        assert_eq!(
            Filter::and([Filter::true_(), Filter::eq("a", "b")]),
            Filter::eq("a", "b")
        );
        assert_eq!(
            Filter::and([Filter::false_(), Filter::eq("a", "b")]),
            Filter::false_()
        );
        assert_eq!(
            Filter::or([Filter::false_(), Filter::eq("a", "b")]),
            Filter::eq("a", "b")
        );
        assert_eq!(
            Filter::or([Filter::true_(), Filter::eq("a", "b")]),
            Filter::true_()
        );
    }

    #[test]
    fn gt_skips_null_and_compares_ints() {
        let row = fields! { "n" => 10_i64 };
        assert!(Filter::gt("n", 5_i64).matches(&row));
        assert!(!Filter::gt("n", 10_i64).matches(&row));
        assert!(Filter::gte("n", 10_i64).matches(&row));
        assert!(!Filter::gt("missing", 1_i64).matches(&row));
    }

    #[test]
    fn text_matching_is_case_sensitive_and_skips_null() {
        let row = fields! { "title" => "Printer on fire", "notes" => Value::Null };

        assert!(Filter::contains("title", "on fi").matches(&row));
        assert!(!Filter::contains("title", "ON FI").matches(&row));
        assert!(Filter::starts_with("title", "Printer").matches(&row));
        assert!(!Filter::starts_with("title", "fire").matches(&row));
        assert!(Filter::ends_with("title", "fire").matches(&row));
        assert!(!Filter::ends_with("title", "Printer").matches(&row));
        assert!(Filter::contains("title", "").matches(&row));
        assert!(!Filter::contains("notes", "").matches(&row));
        assert!(!Filter::contains("missing", "").matches(&row));
    }

    #[test]
    fn matches_on_ignores_case_for_ci_string_attributes() {
        use crate::resource::{AttrType, AttributeDef, ResourceDef};

        static ATTRS: &[AttributeDef] = &[
            AttributeDef::uuid_pk("id"),
            AttributeDef::required("email", AttrType::CiString),
            AttributeDef::required("name", AttrType::String),
        ];
        static CONTACT: ResourceDef = ResourceDef {
            name: "Contact",
            table: "contacts",
            attributes: ATTRS,
            relationships: &[],
            actions: &[],
            policies: &[],
            field_policies: &[],
            calculations: &[],
            aggregates: &[],
            extensions: &[],
            notifiers: &[],
            identities: &[],
            indexes: &[],
            checks: &[],
            statements: &[],
            embedded: false,
            data_layer: crate::DataLayerKind::Memory,
            timestamps: None,
            store_type_id: || std::any::TypeId::of::<()>(),
            store_name: "memory",
            multitenancy: None,
        };
        let row = fields! { "email" => "Ada@Example.com", "name" => "Ada" };

        let email = Filter::ends_with("email", "EXAMPLE.COM");
        assert!(!email.matches(&row));
        assert!(email.matches_on(&CONTACT, &row));
        assert!(!Filter::contains("name", "ADA").matches_on(&CONTACT, &row));
        assert!((!Filter::contains("name", "ADA")).matches_on(&CONTACT, &row));
    }

    #[test]
    fn operator_overloading() {
        let open = Filter::eq("status", "open");
        let active = Filter::eq("active", true);
        let closed = Filter::eq("status", "closed");

        let and_filter = open.clone() & active.clone();
        assert_eq!(and_filter, Filter::and([open.clone(), active.clone()]));

        let or_filter = open.clone() | closed.clone();
        assert_eq!(or_filter, Filter::or([open.clone(), closed.clone()]));

        let complex = (open & active) | closed;
        assert!(matches!(complex.as_expr(), Expr::Or(_)));
    }
}
