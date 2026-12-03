# DSL & Modeling Guide

The `resource!` and `domain!` procedural macros in `ash-macros` provide an expressive, declarative domain-specific language for modeling resources, relationships, validations, and operations. `define!` is an alias of `resource!`.

Canonical header is `Name { ... }`. Put `embedded` before the name when the resource is not persisted as its own table. Bind storage with `store Type;`.

Items end with `;`. Inside `[...]` lists, commas separate names and a trailing comma is allowed. Empty sections may be `{}` or omitted. Required create/generic inputs are typestate-gated: omitting them is a compile error.

| Write | Don't write |
| :--- | :--- |
| `Post { ... }` | `resource Post;` / `name Post;` |
| `embedded Address { ... }` | `embedded;` in the body |
| `Blog { ... }` in `domain!` | `domain Blog;` |
| `Ticket;` in `resources` | `resource Ticket` |
| `primary;` | `primary true;` |
| `min: 3` | `min = 3` or positional `string_length(title, 3)` |
| `store SqliteStore;` | `data_layer sqlite;` |
| `change set(status = ...)` | `change set_attribute(...)` |
| `change optimistic_lock(version);` on an action | `version: i64 [version]` / `optimistic_lock version;` on the resource |
| `validate present(title);` | `validation present(title);` |
| `prepare filter(...)` | `preparation filter(...)` |
| `generic ping { ... }` | `action ping { ... }` |
| `define close action: close on: record;` | commas after the name or between options |
| `fk: author_id` | `fk: "author_id"` |
| `has_many comments: Comment` | `has_many comments: Vec<Comment>` |
| `belongs_to author: Author` / `has_one profile: Profile` | `Option<Author>` / `Option<Profile>` |

---

## 1. Defining Resources (`resource!`)

```rust
use ash_core::{resource, AshEnum};
use uuid::Uuid;

#[derive(AshEnum, Copy, Clone, Debug, PartialEq, Eq)]
pub enum PostStatus {
    Draft,
    Published,
}

resource! {
    Post {
        table "posts";
        store PrimaryDb;

        actor {
            role: String;
        }

        attributes {
            id: Uuid [pk];
            title: String;
            content: Option<String>;
            views: i64;
            status: PostStatus [enum, default: PostStatus::Draft];
            version: i64 [default: 1];
        }

        relationships {
            belongs_to author: Author [fk: author_id];
            has_one cover: Cover [fk: post_id];
            has_many comments: Comment [fk: post_id];
            many_to_many tags: Tag [through: PostTag, source_fk: post_id, dest_fk: tag_id];
        }

        calculations {
            title_length: Option<i64> = string_length(title);
            total_price: Option<i64> = price * quantity;
            display_label: Option<String> = coalesce(nickname, title, "Untitled");
            badge: Option<String> = if_else(views >= 1000, "Trending", "Normal");
            custom_rank: Option<String> [depends_on [title]] = custom(my_rank_calculator);
        }

        aggregates {
            comment_count: Option<i64> = count(comments);
            has_tags: Option<bool> = exists(tags);
        }

        policies {
            policy action_type(read) {
                authorize_if always;
            }
            policy action(create) | action(publish) | action(destroy) {
                authorize_if actor_eq(role = "author");
            }
        }

        field_policies {
            field content {
                authorize_if actor_present;
            }
        }

        notifiers [
            &AUDIT_NOTIFIER
        ]

        actions {
            create create {
                primary;
                accept [title, content];
                change set(views = 0);
                validate present(title);
                validate string_length(title, min: 3, max: 255);
            }

            read read {
                primary;
                prepare filter(archived == false);
            }

            read trending {
                prepare filter(views >= 100);
                prepare sort(views, desc);
                prepare limit(10);
            }

            update publish {
                argument notify_subscribers: bool;
                change optimistic_lock(version);
                change set(status = PostStatus::Published);
            }

            destroy destroy {
                primary;
            }
        }
    }
}
```

If any `policies { ... }` block is present, every action must be covered by `policy always`, `policy action(name)`, or `policy action_type(kind)`. Uncovered actions are compile errors.

`prepare` is only valid on `read`. `accept` / `change` / `validate` are not valid on `read`. `persist manual` is only valid on `create`. `returns` / `run` are only valid on `generic`. `relate_actor` is not valid on `generic`. Those errors underline the illegal keyword, not the action name.

Typos get a "Did you mean?" plus the names that belong in that slot, including `prepare filter(archved == false)`. Using a relationship or calculation where an attribute is required is a distinct error (`accept [comments]` says `comments` is a relationship). `prepare filter(comments == ...)` is the same kind of wrong-slot error.

`validate present(title)` on a non-`Option` field, `accept [status]` together with `change set(status = ...)`, and unused `argument`s are rustc **warnings** (via `#[deprecated]`), not errors.

IDE completion inside `accept [...]` (including empty `[]`), `policy action(...)`, aggregates, and identity keys is scoped to the names valid in that slot. `string_length` / `length` / `lower` / `upper` calculations require a string field; arithmetic and string ops are type-checked against the declared calculation type (`Option<T>` may wrap `T`). Action builders are `#[must_use]` until `.await` / `.call()`. A missing `StoreTag` / `HasStore<T>` bound names the store to register.

---

## 2. Attributes & Modifiers

Attributes represent persisted state or fields on the underlying data layer. Each attribute ends with `;`.

| Syntax | Description |
| :--- | :--- |
| `id: Uuid [pk];` | Primary key for the resource (`[pk]` also marks it generated) |
| `field: String;` | Non-nullable string attribute |
| `field: Option<i64>;` | Nullable integer attribute |
| `priority: i32;` | Integer attribute (`i8`/`u32`/… store as `Integer`) |
| `version: i64 [default: 1];` | A version for `change optimistic_lock(version);` |
| `status: String = "draft";` | Default static value on create |
| `views: i64 [default: 0];` | Bracket syntax for defaults |
| `token: String [default_fn: gen_token];` | Dynamic default generated by a function |
| `status: PostStatus;` | Typed enum via `#[derive(AshEnum)]`. `[enum]` is optional |

Do not use `[atom: "a,b"]`. Model closed sets as a Rust enum with `#[derive(AshEnum)]`. `[enum]` is optional when the field type already implements `AshEnum`; `[enum]` on a builtin scalar is an error. `one_of` is invalid on enum fields — variants already constrain the value.

### Timestamps Shorthand

Add `timestamps;` to inject `created_at: String` and `updated_at: String` ISO-8601 attributes. Rename them with `timestamps [inserted_at, modified_at];`. Either form may sit in the resource body or inside `attributes { ... }`.

```rust
resource! {
    Article {
        table "articles";
        timestamps;

        attributes {
            id: Uuid [pk];
            title: String;
        }
    }
}
```

---

## 2b. Identities & Unique Constraints

```rust
resource! {
    User {
        table "users";

        attributes {
            id: Uuid [pk];
            organization_id: Uuid;
            email: String;
        }

        identities {
            identity unique_email: [email], message: "Email is already taken";
            identity org_email: [organization_id, email];
        }
    }
}
```

### Auto-Generated Identity Lookups & Upserts

```rust
let user = User::get_by_unique_email(&ctx, "alice@example.com").await?;
let user_opt = User::find_by_unique_email(&ctx, "alice@example.com").await?;
let user = User::get_by_org_email(&ctx, org_id, "alice@example.com").await?;

let user = User::create(&ctx)
    .email("alice@example.com")
    .upsert_on(User::unique_email, &["name"])
    .call()
    .await?;
```

### Partial identities and null keys

`where:` makes the identity a partial unique index. Only rows matching the SQL predicate must be unique. `nils_distinct: false` makes two `NULL` keys collide (`NULLS NOT DISTINCT`; Postgres 15+).

```rust
identities {
    identity live_email: [email], where: "deleted_at IS NULL";
    identity one_nickname: [nickname], nils_distinct: false;
}
```

A partial identity can still be an upsert target; the conflict clause repeats its predicate. It gets the `User::live_email` constant but no `get_by_` or `find_by_` lookup, because the key alone does not pick one row. The memory data layer cannot evaluate the predicate: it does not enforce partial identities and rejects upserts on them.

---

## 2b2. Non-unique indexes

Indexes speed lookups. They do not enforce uniqueness. Identities remain the unique upsert path.

```rust
resource! {
    LabeledNote {
        table "labeled_notes";

        attributes {
            id: Uuid [pk];
            title: String;
            status: String;
        }

        identities {
            identity unique_title: [title];
        }

        indexes {
            index by_status: [status];
        }
    }
}
```

`where:` makes a partial index. `using:` picks the Postgres access method: `btree` (the default), `hash`, `gin`, `gist`, `brin`, or `spgist`. SQLite ignores it and builds a B-tree. GIN and GiST need an operator class for the column type: they work on `JSONB` and arrays, but a plain text column needs an extension such as `pg_trgm`, so declare that index in a `statements` block instead.

`include: [title]` stores extra columns in the index for index-only scans. Postgres supports it on `btree`, `gist`, and `spgist` indexes only; SQLite keeps a plain index.

```rust
indexes {
    index open_by_status: [status], where: "status <> 'closed'";
    index by_title: [title], using: hash;
    index by_owner: [owner_id], include: [title];
}
```

---

## 2b3. Check constraints

A check is a row predicate. It is not an index. Indexes speed lookups. Checks reject rows.

```rust
resource! {
    BoundedNote {
        table "bounded_notes";

        attributes {
            id: Uuid [pk];
            title: String;
        }

        checks {
            check titled: "title <> ''";
        }
    }
}
```

Codegen names each check `ck_{table}_{name}` and emits it inside `CREATE TABLE`. Enum attributes get a generated `ck_{table}_{attr}_one_of` check, so a user check with that name is a codegen error.

---

## 2c. Embedded Resources

```rust
resource! {
    embedded Address {
        attributes {
            street: String;
            city: String;
            postal_code: String;
        }

        actions {
            create create {
                primary;
                accept [street, city, postal_code];
                validate present(street);
            }
        }
    }
}
```

Every create action gets `Resource::build_<action>()`, and every update action `record.build_<action>()`. `.build()` returns the record the action would store without saving it: like Ash's `apply_attributes`, it sets the primary key, lock version, defaults, and timestamps and runs the action's changes and validations, but checks no policies, sets no tenant, and manages no relationships. Embedded resources are built this way, and it works for resources with a table too.

```rust
let address = Address::build_create().street("221B Baker Street").city("London").postal_code("NW1").build()?;
let draft = Ticket::build_open().title("Printer on fire").build()?; // has an id, not saved
```

---

## 3. Relationships

Foreign keys are identifiers, not strings. Destination types are the related resource. Wrapping is inferred: `belongs_to` / `has_one` become `Rel<Option<Dest>>`; `has_many` / `many_to_many` become `Rel<Vec<Dest>>`. Writing `Option<Dest>` or `Vec<Dest>` in the DSL is an error.

`fk` is optional. `belongs_to` defaults to `{rel}_id`. `has_one` and `has_many` default to `{parent_resource}_id` on the destination.

### `belongs_to`

```rust
belongs_to author: Author [fk: author_id];
```

### `has_one`

```rust
has_one profile: Profile [fk: user_id, on_delete: cascade];
```

### `has_many`

```rust
has_many comments: Comment [fk: post_id];
```

### `many_to_many`

```rust
many_to_many tags: Tag [through: PostTag, source_fk: post_id, dest_fk: tag_id];
```

### Composite keys

`fk` and `references` take a list. They must name the same number of columns, in order. `references` defaults to the destination primary key; any other target must be a non-partial identity on exactly those columns, or codegen refuses to write the foreign key. `many_to_many` takes single columns only.

```rust
belongs_to project: Project [fk: [tenant_id, project_code], references: [tenant_id, code]];
has_many tasks: Task [fk: [tenant_id, project_code], references: [tenant_id, code]];
```

`on_delete` is `cascade`, `nilify`, `restrict`, or `nothing` (identifiers, not `"cascade"` strings). `on_update` takes the same values and belongs on `belongs_to`, since it acts on the foreign key. `source_attribute_on_join_resource` / `destination_attribute_on_join_resource` are aliases of `source_fk` / `dest_fk`.

---

## 4. Calculations & Aggregates

### Calculations

```rust
calculations {
    title_length: Option<i64> = string_length(title);
    total: i64 = price * quantity;
    discounted(discount: i64): i64 = price - ^arg(discount);
    full_label: String = string_join([first_name, last_name], " ");
}
```

`string_length(title)` is a compile error if `title` is not a string. The struct field is always `Option<inner>`: declaring `i64` or `Option<i64>` both yield `Option<i64>` on the resource.

Calculation arguments use `(name: Type)` after the calculation name and `^arg(name)` in the expression (bare `arg(name)` is kept as a deprecated alias). Load them with `query.calc_with_args(Item::discounted, args)`.

All expression contexts — `calculations`, `aggregates` (`filter:`), `prepare filter(...)`, `change atomic_update(...)`, policy `expr(...)`, and the standalone `expr!(...)` macro — share the same unified `ash_core::Expr` grammar and semantics:

- **Templates**: `^actor(id)` / `^actor(attr)` (missing actor attribute fills to `null`; in policies, a missing actor short-circuits to `false`), `^arg(name)`, `^context(key)`, `^tenant`, `^atomic_ref(field)`.
- **Time functions**: `now()` and `today()` are anchored once at template-fill time so repeated calls within one expression see the same instant.
- **Operators**: arithmetic (`+`, `-`, `*`, `/`, `rem`, unary `-`; `+` is numeric-only, `/` and `rem` by zero yield `null`), string concatenation (`<>`, strict null propagation), comparisons (`==`, `!=`, `<`, `<=`, `>`, `>=`, `in`, `has`, `is_distinct_from`, `is_not_distinct_from`), boolean logic (`&&`/`and`, `||`/`or`, `!`/`not`).
- **Built-in functions**: `is_nil`, `coalesce`, `if(cond, then, else)` / `if_else`, `lower` / `string_downcase`, `upper` / `string_upcase`, `trim` / `string_trim` (strips Unicode whitespace on Memory and Postgres via `REGEXP_REPLACE` — add a functional index if queried hot — and ASCII whitespace on SQLite, matching SQLite's `CiString` ASCII caveat), `string_length`, `length` (character count for strings, element count for arrays), `concat` (null-propagating), `string_join([a, b], sep)` (null-skipping), `contains`, `starts_with` / `string_starts_with`, `ends_with` / `string_ends_with`, `like` (dynamic non-literal case-sensitive `like` returns `UnsupportedPlanNode` on SQLite), `ilike`, `type(expr, Type)`, `exists(rel, predicate)`.
- **Null equality rule**: `==` and `!=` use strict SQL three-valued logic (`null == null` is `null`), and a *literal* `null` operand to `==`/`!=` is rejected at compile/bind time with an error pointing to `is_nil(...)` (use `is_nil(field)` / `!is_nil(field)`, or `is_distinct_from` / `is_not_distinct_from` for null-safe equality).
- **Deliberate departures from Elixir Ash**: `true || null` evaluates to `true` (SQL Kleene three-valued logic), and `contains(null, _)` evaluates to `null` (strict null propagation).
- **Custom calculations**: `custom(callback)` must be the top-level calculation body (moving off `Expr` onto `CalculationSource`). Nested `custom(...)` inside an expression is rejected at parse time; define a separate custom calculation and reference it by name instead.

Trusted SQL calculations use `fragment(PATH_TO_CONST_SQL_FRAGMENT)`. Field parts
supply their dependency list, so hidden inputs hide the result unless it declares
`declassify`. Read actions can use `prepare trusted_filter(callback);`, where
`callback: fn(&FieldMap) -> TrustedExpr` binds a fragment's parameters. Sort by a
fragment calculation with the usual `prepare sort(calculation, desc);`. See
[Trusted data-layer nodes](trusted-data-layer-nodes.md) for bound parameters,
backend tags, locks, distinct reads and a full-text search example.

Quoted `"string_length(title)"` is an error.

### Aggregates

- `count(relationship)`
- `exists(relationship)`
- `sum(relationship, field)`
- `first(relationship, field)`

```rust
aggregates {
    tag_count: Option<i64> = count(tags);
    has_comments: Option<bool> = exists(comments);
    open_ticket_count: Option<i64> = count(tickets, filter: status == "open" && priority >= 2);
}
```

Aggregate `filter:` accepts any unified `Expr` over the destination resource (not just single-field equality).

---

## 5. Actions, Arguments, Validations, and Changes

### Action Kinds

- `create`: Inserts a new record. `persist manual` skips the data layer; the builder exposes `.persist(|ctx, record| async { ... })` instead of writing through the store.
- `read`: Queries records. May use `prepare filter(...)` / `sort` / `limit` / `offset`. Following Ash, the primary read's filters also apply wherever another resource reaches this one: relationship loads, aggregates, and filters through a relationship, including the join resource of a `many_to_many`. Inside its own read filter, a resource's read filter is not applied again, so a filter that leads back to its resource does not recurse.
- `update`: Mutates an existing record. As in Ash, an update runs atomically: as one statement in the data layer, which computes what it sets from the record as stored and checks its validations, write policies, state-machine transition and lock version in the same statement (see [Atomic updates](features.md#3b-atomic-updates)). `require_atomic` is `true` by default: following Elixir Ash (`Ash.Actions.Update`), data layers without atomic update support (`can_update_atomically() == false`) fall back to read-then-write, while atomic-capable data layers (Postgres, Memory, and SQLite) enforce `require_atomic` across by-id, by-record, and bulk updates—failing with `Error::MustBeAtomic` before any read, write, callback, hook, or notification runs whenever the action cannot run atomically (a `before_action` hook, a change or validation function, a custom change/validation without an `atomic` implementation, managed relationships, or a stored-record validation on SQLite) unless it opts out with `require_atomic false;`. `atomic_upgrade_with archived;` makes an atomic update reach records through the read action `archived` rather than the primary read.
- `destroy`: Deletes a record. `soft;` stores the action's changes as an update instead (raising the lock version and `updated_at`), and skips `on_delete` cascades because the row stays. `cascade_destroy [comments];` also destroys related records with their primary destroy action: after a soft destroy it destroys the ones the primary read shows, and before a hard delete it removes all of them with a destroy action that really deletes. Both follow Ash; `ash-archival` builds on them. A soft destroy runs atomically, as an update does, and enforces `require_atomic` on atomic-capable data layers across by-id, by-record, and bulk destroys (taking `require_atomic false;` and `atomic_upgrade_with` likewise). A hard destroy by id runs as one delete when it can and reads the record first when it can't, whatever `require_atomic` says (see [Atomic destroys](features.md#3c-atomic-destroys)).
- `generic`: Custom logic. Typed `accept { name: Type }` is allowed here only. Return type is `generic name, Type { ... }` or `returns Type;` inside the body. May omit `run` when the caller supplies `.run(...)`.

> **Upgrade note (breaking behavior change):** On atomic-capable data layers (Postgres, Memory, SQLite), `require_atomic` is now strictly enforced across every update and soft-destroy path (by-id, by-record, bulk, archival) before any side effect; data layers with `can_update_atomically() == false` keep the read-then-write fallback, matching Ash. Previously, `bulk_update` and nullable optimistic lock versions fell back silently, and by-record changesets ran non-atomic change/validation callbacks before checking atomicity. Add `require_atomic false;` to any update or soft destroy on an atomic-capable data layer that intentionally falls back to non-atomic execution.

### Inputs

Create/update/destroy use DRY lists; types come from attributes. `read` cannot `accept`, `change`, or `validate`.

```rust
actions {
    create create {
        primary;
        accept [title, content];
        change set(status = PostStatus::Draft);
    }

    update publish {
        accept [tag];
        argument notify_subscribers: bool;
        change set(status = PostStatus::Published);
    }
}
```

Required create accept fields and non-`Option` arguments are typestate-required. Update accept fields are never required (partial updates). Optional (`Option<T>`) setters accept a bare value, `Some(...)`, or `None`.

`primary;` is a flag with no boolean. Write `min: 3`, not `min = 3` or positional integers.

`persist manual` is create-only. The generated builder does not write to the store; you supply persistence:

```rust
create intake {
    accept [subject];
    persist manual;
}

let ticket = Ticket::intake(&ctx)
    .subject("Printer jammed")
    .persist(|_ctx, ticket| async move {
        intake_store().lock().unwrap().insert(ticket.id, ticket.clone());
        Ok(ticket)
    })
    .await?;
```

### Built-in Validations

- `validate present(field);`
- `validate string_length(field, min: X, max: Y);`
- `validate numericality(field, min: X, max: Y);`
- `validate one_of(field, ["opt1", "opt2"]);` — not on enum attributes
- `validate custom(&MyValidator);` — `&'static dyn CustomValidation`
- `validate func(|ctx| { ... });`

### Built-in Changes

`set(...)` is real Rust. Literals become `Change::SetAttribute`; paths/enums become `SetAttributeFn`.

- `change set(field = value);`
- `change set_new(field = value);`
- `change relate_actor(field);` — sets `field` to the actor's id, the primary key of any type it acts as; the field must be a UUID, integer or string key, and a `belongs_to` foreign key or the resource's own primary key also requires the actor's principal resource
- `change set_from_arg(field, argument_name);` or `change set(field = arg(name));`
- `change manage_relationship(rel);` or `change manage_relationship(rel, create);` / `manage_relationship(rel, type: create)`
- `change func(my_fn);` — `fn(&mut ChangeContext<'_>) -> Result<()>`
- `change custom(&MyChange);` — `&'static dyn CustomChange`
- `change before_action(my_fn);` / `before_action my_fn;` — `BeforeActionFn`
- `change optimistic_lock(version);` — on an update or destroy: writes only at the version the record was read at (else `StaleRecord`) and adds one to it

### Policies

Every check ends with `;`. `policy action(name)` is go-to-definition on the action. `actor_eq` / `actor_attribute_equals` require an `actor { field: Type; }` block on the resource. `relates_to` / `relates_to_actor` complete relationship or attribute names, and compare the field with the actor's id (a UUID, integer or string key) as the field's type. Only UUID, integer and string fields hold a key: a `CiString`, `Date` or other type never matches, and a `forbid_if` on one fails closed. A `belongs_to` foreign key or the resource's own primary key also requires the actor's principal resource, so two actor resources with the same key don't match each other. An actor built with `Actor::new` alone has no principal resource and compares by key only, as does a plain scalar column that is neither a `belongs_to` foreign key nor the primary key. An actor with another type of key relates to nothing. `expr(...)` accepts any unified Ash expression (including `^actor(...)`, `^tenant`, boolean logic, comparisons, and functions); `is_nil(field)` and `eq(field, value)` remain as DSL sugar desugaring directly to `Check::Expr(...)`. When an `expr(...)` check references `^actor(...)` and no actor is present, it short-circuits to `false`; when an actor is present but lacks the referenced attribute, that attribute fills to `null` and evaluates under strict three-valued logic.

Policy evaluation follows Elixir Ash:

- **Clause order & default deny:** Within each `policy`, `bypass`, or `field` policy, clauses run in declaration order and the first clause that decides wins (`authorize_if` true or `authorize_unless` false authorizes; `forbid_if` true or `forbid_unless` false forbids; otherwise continue). If no clause decides—including a policy with only `forbid_if` or `forbid_unless`—the policy denies (or hides the field). For deny-list style, finish the policy with `authorize_if always;`. An unsupported check (such as `relates_to_actor` on a non-key column) does not decide in `authorize_*` and decides forbidden in `forbid_*`.
- **Policy order & bypass position:** Applicable policies run in declaration order. Every applicable normal `policy` must authorize. A `bypass` that authorizes skips only the policies declared **after** it (policies before it must still have passed); a `bypass` that does not authorize is skipped. Put global bypasses first.

> **Upgrade note (breaking behavior change):** Previously, all `forbid_*` clauses ran before all `authorize_*` clauses, forbid-only policies allowed when no forbid fired, and `bypass` blocks ran ahead of all normal policies. Audit existing policies and field policies: add `authorize_if always;` after deny-list forbids, place forbids before authorizes when they should override them, and place `bypass` blocks ahead of the policies they should skip.

```rust
actor {
    role: String;
}

policies {
    policy action_type(read) {
        authorize_if always;
    }
    policy action(create) {
        authorize_if actor_eq(role = "admin");
    }
}
```

### Notifiers Block

```rust
notifiers [
    &AUDIT_LOG_NOTIFIER,
    &METRICS_NOTIFIER
]
```

Alternatively, attach notifiers per-request via `ctx.with_notifier(...)`. Each entry is type-checked as `&'static dyn Notifier`. `extensions [&STATE_MACHINE]` is `&'static dyn ResourceExtension`. `change optimistic_lock(field);` must name an attribute, on an update or destroy action. Aggregate `filter:` fields are checked on the related resource.

---

## 6. Generated Ergonomic APIs

```rust
let post = Post::create(&ctx)
    .title("My Post")
    .content("Hello World")
    .await?;

let posts = Post::query(&ctx)
    .filter(Post::views.gt(10) & Post::archived.eq(false))
    .load_rel(Post::tags)
    .load_aggregate(Post::tag_count)
    .all()
    .await?;

// Typed nested & shaped relationship loads (breadth-first batched, one query per level):
let chirps = Chirp::query(&ctx)
    .aggregate(Chirp::likes_count)
    .calc(Chirp::edited)
    .load_rel_with(Chirp::author, |u| u.aggregate(User::chirps_count))
    .all()
    .await?;

let orgs = Org::query(&ctx)
    .load_rel_with(Org::projects, |p| {
        p.action("with_archived")
            .filter(Project::priority.gte(10))
            .sort_desc(Project::priority)
            .limit(2)
            .load_rel_with(Project::tasks, |t| {
                t.calc(Task::doubled)
                    .calc_with_args(Task::weighted, fields! { "mult" => 3_i64 })
                    .aggregate(Task::comment_count)
            })
    })
    .all()
    .await?;

// Load onto already-fetched records (`Ash.load/3` equivalent), reusing a `Load<R>` plan
// (works uniformly for `resource!` and `#[derive(Resource)]` without importing `ResourceExt`;
// root `filter`/`sort`/`limit`/`offset` are rejected on `load_on`):
let card_plan = Load::<Chirp>::new()
    .aggregate(Chirp::likes_count)
    .load_rel_with(Chirp::author, |u| u.aggregate(User::chirps_count));
let hydrated = card_plan.load_on(&ctx, chirps).await?;
let single = card_plan.load_one(&ctx, chirp).await?;
// With `use ash_core::ResourceExt;` in scope, `chirp.load_with(&ctx, card_plan)` and
// `Chirp::load_on(&ctx, chirps, card_plan)` are also available.

let reloaded = post.reload(&ctx).await?;
post.destroy(&ctx).await?;

let results = ctx.multi()
    .create("author", Author::create(&ctx).name("Alice"))
    .create("post", Post::create(&ctx).title("First Post").content("Content"))
    .commit()
    .await?;
```

> **Upgrade note (breaking change):** `Resource::attach` now takes `Vec<LoadedRow>` instead of `Vec<FieldMap>` so nested loaded relationships attach recursively via `Resource::from_loaded`. Resources defined with `resource!` or `#[derive(Resource)]` update automatically; manual `Resource` implementations overriding `attach` must update their parameter type to `Vec<LoadedRow>` and materialize child records with `Dest::from_loaded(row)?`.

---

## 7. Defining Domains (`domain!`)

Canonical header is `Name { ... }`, matching `resource!`. Resource entries and code interfaces end with `;`. Code interface options are space-separated (`define open_ticket action: open`), not comma-separated. `action: open` probes `Ticket::open` so F12 goes to the action. If the `domain!` body is incomplete, a first-pass token walk still type-checks resource names and `action:` values so rust-analyzer can complete them.

Options on `define`:

- `action: name` (required)
- `args: [name: Type, ...]`
- `get_by: id` for get-by-primary-key
- `on: record` or `on: id` for update/destroy-style interfaces that take a record or id

```rust
use ash_core::{Runtime, domain};

domain! {
    Blog {
        resources {
            Post {
                define create_post action: create args: [title: String];
                define get_post action: read get_by: id;
                define publish_post action: publish on: record;
            };
            Author;
            Tag;
        }
    }
}

let runtime = Runtime::new(Sqlite::connect("sqlite://blog.db").await?);
Blog::install(&runtime).await?;
let blog = Blog::from_context(runtime.bootstrap());
let posts = blog.query::<Post>().all().await?;
```

---

## 8. Bulk Operations & Streaming

```rust
let items = vec![
    [("title", "Post 1".into()), ("content", "...".into())],
    [("title", "Post 2".into()), ("content", "...".into())],
];
let res = Post::bulk_create(&ctx, items).await?;

let del_res = Post::query(&ctx)
    .filter(Post::archived.eq(true))
    .bulk_destroy("destroy", BulkDestroyOptions::default())
    .await?;

Post::query(&ctx)
    .chunked(100, |batch| async move {
        Ok(())
    })
    .await?;
```

---

## 9. Declarative Action Hooks

```rust
fn normalize_title(fields: &mut FieldMap) -> Result<()> {
    if let Some(Value::String(s)) = fields.get("title") {
        fields.insert("title".into(), Value::String(s.trim().to_string()));
    }
    Ok(())
}

fn emit_metrics(res: std::result::Result<&FieldMap, &Error>) {
    if res.is_ok() {
        println!("Action committed successfully");
    }
}

fn audit_logger(ctx: &mut ChangeContext<'_>) -> Result<()> {
    ctx.after_action(|fields| {
        println!("Saved record: {:?}", fields.get("id"));
        Ok(())
    });
    Ok(())
}

struct AuditLogger;
impl CustomChange for AuditLogger {
    fn apply(&self, ctx: &mut ChangeContext<'_>) -> Result<()> {
        ctx.after_transaction(|res| {
            if res.is_ok() { /* log commit */ }
        });
        Ok(())
    }
}

resource! {
    Article {
        table "articles";

        attributes {
            id: Uuid [pk];
            title: String;
            body: String;
        }

        actions {
            create publish {
                primary;
                accept [title, body];

                before_action normalize_title;
                after_action |fields| {
                    println!("Saved article: {:?}", fields.get("title"));
                    Ok(())
                };
                after_transaction emit_metrics;

                change before_action(normalize_title);
                change func(audit_logger);
                change custom(&AuditLogger);
            }

            destroy archive {
                primary;
                before_action |fields| {
                    Ok(())
                };
            }
        }
    }
}
```

### Runtime Call-Site Hooks

```rust
let article = Article::create(&ctx)
    .title("Hello World")
    .body("...")
    .after_action(move |record| {
        telemetry.record("article_created", record.id, request_id);
        Ok(())
    })
    .after_transaction(move |res| {
        if res.is_ok() {
            metrics.increment("articles.published");
        }
    })
    .await?;
```

---

## 10. Generic Actions

Return type is either `generic name, Type { ... }` or `returns Type;` inside the body. Typed `accept { name: Type }` is for generic actions only. Every item, including `run`, ends with `;`.

```rust
resource! {
    CommunicationService {
        actions {
            generic send_notification {
                argument recipient: String;
                argument body: String;
                argument priority: Option<String>;
                returns String;

                run |input| async move {
                    let priority = input.priority.unwrap_or_else(|| "normal".into());
                    let sender = input.actor().map(|a| a.id.to_string()).unwrap_or_else(|| "system".into());
                    Ok(format!("{}: [{}] sent '{}' to {}", sender, priority, input.body, input.recipient))
                };
            }

            generic analyze_subject {
                accept {
                    text: String,
                };
                returns Analysis;
                run |input| async move {
                    Ok(Analysis {
                        word_count: input.text.split_whitespace().count(),
                        urgent: input.text.contains('!'),
                    })
                };
            }
        }
    }
}

let response = CommunicationService::send_notification(&ctx)
    .recipient("alice@example.com")
    .body("Hello, World!")
    .priority("high")
    .await?;
```

---

## 11. Type-Safe Store Tagging (`store <Type>;`)

```rust
pub struct PrimaryDb;
impl StoreTag for PrimaryDb {}

pub struct AuditDb;
impl StoreTag for AuditDb {}

resource! {
    Order {
        table "orders";
        store PrimaryDb;
        // ...
    }
}

resource! {
    AuditEvent {
        table "audit_events";
        store AuditDb;
        // ...
    }
}

let registry = StoreRegistry::new()
    .with_store::<PrimaryDb, _>(primary_sqlite)
    .with_store::<AuditDb, _>(audit_sqlite);

let ctx = ash_core::Runtime::new(registry).bootstrap();
```

`store SqliteStore` / `MemoryStore` / `PostgresStore` also set `ResourceDef.data_layer`. Do not write `data_layer sqlite`.

---

## 12. Tenant & Request Metadata (`Context`, `ValidationContext`, `ChangeContext`)

Attribute multitenancy stamps and scopes records from `ctx.tenant()`. Create without a tenant returns `Error::TenantRequired`.

```rust
resource! {
    TenantDoc {
        table "tenant_docs";

        multitenancy {
            strategy: attribute;
            attribute: tenant_id;
        }

        attributes {
            id: Uuid [pk];
            tenant_id: String;
            title: String;
        }

        actions {
            create create {
                primary;
                accept [title];
            }
            read read { primary; }
        }
    }
}
```

`strategy: attribute` (the default if omitted) stamps and filters `attribute` from `ctx.tenant()`. `strategy: context` leaves the tenant to the data layer, as Ash does: Postgres keeps each tenant's rows in its own schema, memory keeps a table per tenant, and SQLite, which has no schemas, refuses (use `strategy: attribute` there). `global: true` skips the tenant requirement. `attribute` may be an identifier or a string.

```rust
let runtime = ash_core::Runtime::new(data_layer);
let ctx = runtime.bind(None, Some("tenant_acme".into()))
    .with_metadata("trace_id", "trace-12345");

let post = Post::create(&ctx)
    .title("Tenant Post")
    .await?;

let beta = runtime.bind(None, Some("tenant_beta".into()));
let alt_posts = Post::query(&beta).all().await?;

pub struct CheckTenant;
impl CustomValidation for CheckTenant {
    fn validate(&self, ctx: &ValidationContext<'_>) -> Result<()> {
        if let Some(tenant) = ctx.tenant {
            // validate tenant constraints
        }
        Ok(())
    }
}
```


## Policies on calculated and aggregate fields

`field_policies` accepts attributes, calculations and aggregates. Policies on a
calculation tighten its inherited operand visibility; they do not make hidden
inputs readable. A calculation is null whenever any dependency is hidden, including
coalesce fallbacks and conditional branches.

```rust,ignore
calculations {
    salary_x2: Option<i64> = coalesce(salary, 0) * 2;
    ssn_last_4: Option<String> [depends_on [ssn], declassify] = custom(last_four);
}
aggregates {
    total_salary: Option<i64> = sum(employees, salary);
}
field_policies {
    field salary_x2 { authorize_if actor_attribute_equals(role, "admin"); }
    field total_salary { authorize_if actor_attribute_equals(role, "admin"); }
}
```

`declassify` is an explicit permission to expose a reviewed derived value over
hidden dependencies. It does not bypass a policy on that calculation. Opaque
`custom` expressions require `depends_on [fields]`; callbacks receive only declared
and statically known inputs. An empty list explicitly declares a callback that
needs no record fields. Calculation options go between the type and `=`.
Field names beginning with `__ash_` are reserved for internal query values.

`sum` and `first` project each source field under its source record's field policy.
`first` chooses the first authorized row by ascending primary key before projecting;
it does not search for a visible operand. `count` and `exists` still count or test
row-authorized records. See [Derived values](scoped-access.md#derived-values) for
client comparisons, system scopes and the custom calculation contract.

---

## Upgrade Guide: Unified `Expr` (Breaking Changes)

The five separate expression representations (`expr::Expr`, `Filter` enum variants,
`AtomicExpr`, `AggregateFilter`, and `Check::IsNil`/`Check::Eq`) have been replaced
by one owned `ash_core::Expr` AST, one unified evaluator (`ash_core::eval_expr`), and
one unified SQL compiler (`ash_sql::QueryCompiler::compile_expr_scoped`).

### 1. `CalculationDef` and `Expr` (owned AST & `CalculationSource`)

Custom calculations moved off `Expr` onto `CalculationSource::{Expr, Custom}` and
nested `custom(...)` inside expressions is now rejected at parse time (reference a
named custom calculation instead). Hand-built calculations use `CalculationDef::from_expr`
or `CalculationDef::custom`:

```rust,ignore
// Before
static CALCS: &[CalculationDef] = &[
    CalculationDef::new("len", AttrType::Integer, Expr::StringLength("subject")),
    CalculationDef::new("shout", AttrType::String, Expr::Custom(shout)).dependencies(&["label"]),
];
if calc.expr.is_custom() { /* ... */ }
let v = ash_core::eval(&expr, &fields)?;

// After
static CALCS: &[CalculationDef] = &[
    CalculationDef::from_expr("len", AttrType::Integer, || Expr::field("subject").string_length()),
    CalculationDef::custom("shout", AttrType::String, shout).dependencies(&["label"]),
];
if calc.is_custom() { /* ... */ }
let v = expr.eval_local(&MyResource::DEF, &fields)?; // or ash_core::eval_expr(&expr, &ctx)
```

### 2. `Filter` newtype (`Filter::true_()` / `Filter::false_()` / `impl Into<Filter>`)

`Filter` is now `pub struct Filter(Expr)`. Existing fluent constructors (`Filter::eq`,
`Filter::and`, `&`, `|`, `!`, etc.) are unchanged, and `Query::filter` now accepts any
`impl Into<Filter>` (including `Expr` / `expr!(...)`).

```rust,ignore
// Before
let f = Filter::True;
let g = Filter::And(vec![Filter::Eq("id".into(), id.into()), Filter::IsNil("deleted_at".into())]);
let h = Filter::In("id".into(), ids);
let c = Filter::Client(Box::new(client_expr));
let matched = filter.eval(&fields);

// After
let f = Filter::true_();
let g = Filter::and([Filter::eq("id", id), Filter::is_nil("deleted_at")]);
let h = Filter::in_list("id", ids);
let c = client_expr.into_filter();
let matched = filter.matches_on(&MyResource::DEF, &fields); // or ash_core::eval_expr
```

### 3. `AtomicExpr` deleted

`AtomicExpr` is removed; `AtomicUpdate`, `AtomicCondition`, `Atomic::Atomic`, and
`AtomicContext::value_of` all use `Expr` directly, and `AtomicUpdate::apply` takes
`&dyn EvalHost` (such as `&ash_core::RecordHost`).

```rust,ignore
// Before
Atomic::Atomic {
    set: vec![("count".into(), AtomicExpr::Add(Box::new(AtomicExpr::field("count")), Box::new(AtomicExpr::value(1i64))))],
    conditions: vec![AtomicCondition::new(
        AtomicExpr::DistinctFrom(Box::new(AtomicExpr::field("status")), Box::new(AtomicExpr::value("open"))),
        vec!["status".into()],
        on_err,
    )],
}

// After
Atomic::Atomic {
    set: vec![("count".into(), Expr::field("count").add(Expr::lit(1i64)))],
    conditions: vec![AtomicCondition::new(
        Expr::field("status").is_distinct_from(Expr::lit("open")),
        vec!["status".into()],
        on_err,
    )],
}
```

### 4. `AggregateFilter` deleted

`AggregateFilter` is removed; `AggregateDef::count_where` / `exists_where` / `first_where` / `sum_where`
take `ExprSource`, and DSL `filter:` accepts arbitrary expressions.

```rust,ignore
// Before
AggregateDef::count_where("open_count", "tickets", AggregateFilter::Eq("status", ConstValue::Str("open")))

// After
AggregateDef::count_where(
    "open_count",
    "tickets",
    ExprSource::Dynamic(|| Expr::field("status").eq(Expr::lit("open"))),
)
```

### 5. `Check::IsNil` and `Check::Eq` replaced by `Check::Expr`

DSL syntax `is_nil(field)` and `eq(field, value)` remains supported as sugar, while
hand-written `PolicyDef` uses `Check::Expr`:

```rust,ignore
// Before
PolicyEffect::AuthorizeIf(Check::Eq { field: "name", value: ConstValue::Str("public") })
PolicyEffect::AuthorizeIf(Check::IsNil { field: "archived_at" })

// After
PolicyEffect::AuthorizeIf(Check::Expr(ExprSource::Dynamic(|| Expr::field("name").eq(Expr::lit("public")))))
PolicyEffect::AuthorizeIf(Check::Expr(ExprSource::Dynamic(|| Expr::is_nil(Expr::field("archived_at")))))
```

### 6. Literal-null `==` / `!=` & Template Syntax

- Comparing against a **literal** `null` with `==`/`!=` (`x == null`, `Filter::eq("x", Value::Null)`)
  is now a compile/bind-time error pointing to `is_nil(...)`. Runtime nulls (from nullable
  columns, missing `^actor(attr)`, or optional `^arg(name)`) evaluate via strict SQL 3VL.
  Transport layers (`ash-core::input` and `ash-graphql`) explicitly map client `eq: null`
  to `Filter::is_nil` and `notEq: null` to `!Filter::is_nil`.
- Template references use `^actor(...)`, `^arg(...)`, `^context(...)`, `^tenant`, and
  `^atomic_ref(...)`. Bare `arg(...)` remains accepted as a deprecated alias.
- `ash_sql` removes `compile_filter_node`, `compile_aggregate_filter`, and
  `compile_atomic_expr` in favor of `QueryCompiler::compile_expr_scoped` (keeping
  `compile_expr`, `compile_filter`, and `compile_filter_scoped` as thin entrypoints).
