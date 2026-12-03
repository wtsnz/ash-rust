use std::collections::HashMap;
use std::fmt;

use serde::Serialize;
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::resource::{AttrType, ResourceDef};
use crate::value::{ConstValue, Value};

/// An actor's identity: the primary key of the record it acts as, whatever its key type,
/// as Ash's `^actor(:id)` is. Only scalar keys can identify an actor, so a map, list,
/// float, boolean or nil can't become one.
///
/// Serialized tagged with its type: `{"Int": 1}` and `{"String": "1"}` stay distinct.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
pub enum ActorId {
    Uuid(Uuid),
    Int(i64),
    String(String),
}

impl ActorId {
    pub fn as_uuid(&self) -> Option<Uuid> {
        match self {
            Self::Uuid(id) => Some(*id),
            _ => None,
        }
    }

    pub fn as_int(&self) -> Option<i64> {
        match self {
            Self::Int(id) => Some(*id),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(id) => Some(id),
            _ => None,
        }
    }

    pub fn to_value(&self) -> Value {
        self.clone().into()
    }

    /// The name of the key's type, as [`AttrType::name`] names the types an actor key can
    /// have.
    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Uuid(_) => "uuid",
            Self::Int(_) => "integer",
            Self::String(_) => "string",
        }
    }

    /// Whether an attribute of type `ty` can hold an actor's key: a UUID, integer or
    /// string. No other type is a key type, so `relates_to_actor` never compares a
    /// case-insensitive, date-like or other string-backed field, and `relate_actor`
    /// refuses to write one.
    pub fn supports_key_type(ty: AttrType) -> bool {
        matches!(ty, AttrType::Uuid | AttrType::Integer | AttrType::String)
    }

    /// The id as a value of an attribute of type `ty`: `None` where the attribute holds
    /// another type of key, so a UUID actor relates to no integer column, and no actor
    /// relates to a `CiString` or `Date` field.
    pub fn value_for(&self, ty: AttrType) -> Option<Value> {
        match (ty, self) {
            (AttrType::Uuid, Self::Uuid(id)) => Some(Value::Uuid(*id)),
            (AttrType::Integer, Self::Int(id)) => Some(Value::Int(*id)),
            (AttrType::String, Self::String(id)) => Some(Value::String(id.clone())),
            _ => None,
        }
    }

    /// A record's primary key as an actor id, where the resource's key type can identify
    /// an actor: a UUID, integer or string. Any other key type is an error, so a token
    /// subject or actor is never built from a key [`Self::value_for`] could not read
    /// back.
    pub fn from_primary_key(resource: &ResourceDef, key: Value) -> Result<Self> {
        let pk = resource
            .primary_key()
            .ok_or(Error::NoPrimaryKey(resource.name))?;
        if !Self::supports_key_type(pk.ty) {
            return Err(Error::TypeMismatch {
                field: pk.name.to_string(),
                expected: "a uuid, integer or string primary key".into(),
                got: pk.ty.name().into(),
            });
        }
        let id = Self::try_from(key)?;
        if id.value_for(pk.ty).is_none() {
            return Err(Error::TypeMismatch {
                field: pk.name.to_string(),
                expected: pk.ty.name().into(),
                got: id.type_name().into(),
            });
        }
        Ok(id)
    }

    /// Reads a key of type `ty` from its canonical text, as [`ActorId`]'s `Display`
    /// writes it: a lowercase hyphenated UUID, a decimal integer without padding, or the
    /// text itself. `None` for any other spelling or key type.
    pub fn parse(ty: AttrType, text: &str) -> Option<Self> {
        let id = match ty {
            AttrType::Uuid => Self::Uuid(Uuid::parse_str(text).ok()?),
            AttrType::Integer => Self::Int(text.parse().ok()?),
            AttrType::String => Self::String(text.to_string()),
            _ => return None,
        };
        (id.to_string() == text).then_some(id)
    }
}

impl fmt::Display for ActorId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Uuid(id) => write!(f, "{id}"),
            Self::Int(id) => write!(f, "{id}"),
            Self::String(id) => f.write_str(id),
        }
    }
}

impl From<Uuid> for ActorId {
    fn from(id: Uuid) -> Self {
        Self::Uuid(id)
    }
}

impl From<i64> for ActorId {
    fn from(id: i64) -> Self {
        Self::Int(id)
    }
}

macro_rules! actor_id_from_int {
    ($($t:ty),*) => {$(
        impl From<$t> for ActorId {
            fn from(id: $t) -> Self {
                Self::Int(i64::from(id))
            }
        }
    )*};
}
actor_id_from_int!(i8, i16, i32, u8, u16, u32);

impl From<String> for ActorId {
    fn from(id: String) -> Self {
        Self::String(id)
    }
}

impl From<&str> for ActorId {
    fn from(id: &str) -> Self {
        Self::String(id.to_string())
    }
}

impl From<ActorId> for Value {
    fn from(id: ActorId) -> Self {
        match id {
            ActorId::Uuid(id) => Value::Uuid(id),
            ActorId::Int(id) => Value::Int(id),
            ActorId::String(id) => Value::String(id),
        }
    }
}

/// A record's primary key as an actor id, as [`crate::Resource::pk`] gives it.
impl TryFrom<Value> for ActorId {
    type Error = Error;

    fn try_from(value: Value) -> Result<Self> {
        match value {
            Value::Uuid(id) => Ok(Self::Uuid(id)),
            Value::Int(id) => Ok(Self::Int(id)),
            Value::String(id) => Ok(Self::String(id)),
            other => Err(Error::TypeMismatch {
                field: "actor id".into(),
                expected: "uuid, integer or string".into(),
                got: other.type_name().into(),
            }),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Actor {
    /// The primary key of the record the actor acts as.
    pub id: ActorId,
    /// The resource the record belongs to, where the actor was built from one. Policies
    /// compare it with the resource a field relates to, so two actor resources that both
    /// have key `7` don't match each other's ownership checks.
    resource: Option<&'static str>,
    attributes: HashMap<String, Value>,
    system: bool,
}

impl Actor {
    /// An actor with `id`, and no principal resource: policies compare it by key only.
    /// `AuthStrategy::to_actor` and [`Self::of_resource`] give it one, so an ownership
    /// check can tell resources apart.
    pub fn new(id: impl Into<ActorId>) -> Self {
        Self {
            id: id.into(),
            resource: None,
            attributes: HashMap::new(),
            system: false,
        }
    }

    /// The actor acts as a record of `resource`, as [`crate::ResourceDef::name`] names
    /// it: an ownership check on a `belongs_to` foreign key or a primary key then also
    /// requires the actor's resource to be the one the field relates to.
    pub fn of_resource(mut self, resource: &'static str) -> Self {
        self.resource = Some(resource);
        self
    }

    /// The name of the resource the actor acts as, where it is known.
    pub fn resource(&self) -> Option<&'static str> {
        self.resource
    }

    /// System authority comes from the private flag alone, never from the id, so no
    /// actor bound in a request can claim it with any key.
    pub(crate) fn system() -> Self {
        Self {
            system: true,
            ..Self::new(Uuid::nil())
        }
    }

    pub(crate) fn into_request_actor(mut self) -> Self {
        self.system = false;
        self
    }

    pub(crate) fn into_system(mut self) -> Self {
        self.system = true;
        self
    }

    pub(crate) fn is_system(&self) -> bool {
        self.system
    }

    pub(crate) fn cursor_identity(
        &self,
    ) -> (&ActorId, Option<&'static str>, &HashMap<String, Value>) {
        (&self.id, self.resource, &self.attributes)
    }

    pub fn with(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.attributes.insert(key.into(), value.into());
        self
    }

    pub fn with_attr(self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.with(key, value)
    }

    pub fn with_role(self, role: impl Into<String>) -> Self {
        self.with("role", Value::String(role.into()))
    }

    pub fn role(&self) -> Option<&str> {
        match self.attributes.get("role") {
            Some(Value::String(s)) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn attr(&self, key: &str) -> Option<&Value> {
        self.attributes.get(key)
    }

    pub fn attr_eq(&self, key: &str, expected: ConstValue) -> bool {
        match (self.attributes.get(key), expected) {
            (Some(Value::String(value)), ConstValue::Str(expected)) => value == expected,
            (Some(Value::Bool(value)), ConstValue::Bool(expected)) => *value == expected,
            (Some(Value::Int(value)), ConstValue::Int(expected)) => *value == expected,
            (Some(Value::Null), ConstValue::Null) => true,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_of_any_scalar_key_type() {
        let uuid = Uuid::new_v4();
        assert_eq!(Actor::new(uuid).id, ActorId::Uuid(uuid));
        assert_eq!(Actor::new(7_i64).id, ActorId::Int(7));
        assert_eq!(Actor::new(7_i32).id, ActorId::Int(7));
        assert_eq!(Actor::new("alice").id, ActorId::String("alice".into()));
        assert_eq!(ActorId::try_from(Value::Int(7)).unwrap(), ActorId::Int(7));
        for value in [Value::Null, Value::Bool(true), Value::Float(1.5)] {
            assert!(ActorId::try_from(value).is_err());
        }
    }

    #[test]
    fn values_only_for_columns_of_the_same_key_type() {
        let id = ActorId::Int(7);
        assert_eq!(id.value_for(AttrType::Integer), Some(Value::Int(7)));
        assert_eq!(id.value_for(AttrType::Uuid), None);
        assert_eq!(id.value_for(AttrType::String), None);
        let id = ActorId::Uuid(Uuid::nil());
        assert_eq!(id.value_for(AttrType::String), None);
        assert_eq!(id.value_for(AttrType::Integer), None);
        // Only UUID, integer and string are key types: a case-insensitive or date-like
        // field never holds one, though both store text.
        for ty in [
            AttrType::CiString,
            AttrType::Date,
            AttrType::UtcDatetime {
                precision: crate::types::TimePrecision::Second,
            },
        ] {
            assert!(!ActorId::supports_key_type(ty), "{ty:?}");
            assert_eq!(ActorId::String("2026-01-02".into()).value_for(ty), None);
            assert_eq!(ActorId::parse(ty, "2026-01-02"), None);
        }
    }

    #[test]
    fn a_primary_key_of_another_type_is_no_actor_id() {
        const DATED_ATTRIBUTES: &[crate::resource::AttributeDef] =
            &[crate::resource::AttributeDef::pk("id", AttrType::Date)];
        const UUID_ATTRIBUTES: &[crate::resource::AttributeDef] =
            &[crate::resource::AttributeDef::uuid_pk("id")];
        let resource = ResourceDef {
            name: "Dated",
            table: "dated",
            attributes: DATED_ATTRIBUTES,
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
            data_layer: crate::resource::DataLayerKind::Memory,
            timestamps: None,
            store_type_id: crate::store::default_store_type_id,
            store_name: "DefaultStore",
            multitenancy: None,
        };
        let error = ActorId::from_primary_key(&resource, Value::String("2026-01-02".into()))
            .expect_err("a date key identifies no actor");
        assert!(
            matches!(
                error,
                Error::TypeMismatch {
                    ref field,
                    ref expected,
                    ref got,
                } if field == "id" && expected.contains("uuid, integer or string") && got == "date"
            ),
            "{error:?}"
        );

        let uuid_resource = ResourceDef {
            attributes: UUID_ATTRIBUTES,
            ..resource
        };
        let uuid = Uuid::new_v4();
        assert_eq!(
            ActorId::from_primary_key(&uuid_resource, Value::Uuid(uuid)).unwrap(),
            ActorId::Uuid(uuid)
        );
        assert!(ActorId::from_primary_key(&uuid_resource, Value::Int(7)).is_err());
    }

    #[test]
    fn a_principal_resource_identifies_the_actor_beyond_its_key() {
        let actor = Actor::new(7_i64).of_resource("Customer");
        assert_eq!(actor.resource(), Some("Customer"));
        assert_ne!(actor, Actor::new(7_i64).of_resource("Staff"));
        assert_eq!(Actor::new(7_i64).resource(), None);
    }

    #[test]
    fn parses_only_canonical_text() {
        let uuid = Uuid::new_v4();
        let text = uuid.to_string();
        assert_eq!(
            ActorId::parse(AttrType::Uuid, &text),
            Some(ActorId::Uuid(uuid))
        );
        assert_eq!(ActorId::parse(AttrType::Uuid, &text.to_uppercase()), None);
        assert_eq!(
            ActorId::parse(AttrType::Integer, "42"),
            Some(ActorId::Int(42))
        );
        for text in ["042", "+42", " 42", "4.2", ""] {
            assert_eq!(ActorId::parse(AttrType::Integer, text), None, "{text:?}");
        }
        assert_eq!(
            ActorId::parse(AttrType::String, "042"),
            Some(ActorId::String("042".into()))
        );
        assert_eq!(ActorId::parse(AttrType::Boolean, "true"), None);
    }

    #[test]
    fn serializes_tagged_with_its_type() {
        let int = serde_json::to_string(&ActorId::Int(1)).unwrap();
        let text = serde_json::to_string(&ActorId::String("1".into())).unwrap();
        assert_ne!(int, text);
    }
}
