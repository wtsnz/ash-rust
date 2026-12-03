# Advanced Capabilities

`ash-rust` includes enterprise-grade primitives for complex business workflows, concurrency control, pagination, authorization, and transactional pipelines.

---

## 1. Ash.Multi & Atomic Transactions

Inspired by Elixir's `Ash.Multi` and `Ecto.Multi`, `ash_core::Multi` lets you compose multi-step write pipelines that execute inside an atomic database transaction.

### Features
- Named steps (`create`, `update`, `destroy`, `run`, `run_async`).
- Dynamic steps receive a `MultiResult` containing results of prior steps.
- If any step fails or returns an `Err`, the entire transaction is rolled back.
- Supports nested savepoints in SQLite.

```rust
use ash_core::Multi;

let result = Multi::new()
    .create("create_workspace", Workspace::create(&ctx).name("Acme Corp"))
    .run("add_admin", |ctx, results| {
        let ws: &Workspace = results.get("create_workspace")?;
        Member::create(ctx)
            .workspace_id(ws.id)
            .role("admin")
            .commit()
    })
    .run_async("audit_log", |ctx, results| Box::pin(async move {
        // Asynchronous side-effect or notification step
        Ok(results.get::<Workspace>("create_workspace")?.id)
    }))
    .run_transaction(&ctx)
    .await?;

let workspace: &Workspace = result.get("create_workspace")?;
let member: &Member = result.get("add_admin")?;
```

---

## 2. Declarative State Machines

Implemented via `ash-state-machine` using Pattern 2 (Transformative Macro Decorator):

```rust
use ash_state_machine::state_machine;

#[state_machine]
resource! {
    Order {
        table "orders";

        attributes {
            id: Uuid [pk];
            amount: i64;
            // `status: String` is auto-injected by #[state_machine]!
        }

        state_machine {
            state_attribute status;
            initial: "pending";
            transition submit, from: ["pending"], to: "submitted";
            transition pay, from: ["submitted"], to: "paid";
            transition cancel, from: ["pending", "submitted"], to: "cancelled";
        }

        actions {
            create create { primary; accept [amount]; }
            read read { primary; }
            update submit {}
            update pay {}
            update cancel {}
        }
    }
}
```

### Runtime Checks & Error Handling
```rust
let order = Order::create(&ctx).amount(100).await?;
assert_eq!(order.current_state(), "pending");

// Valid transitions succeed:
let submitted = order.submit().await?;
assert_eq!(submitted.current_state(), "submitted");

// Invalid transitions return typed Error::Extension:
let err = submitted.submit().await.unwrap_err();
match err {
    Error::Extension(e) => {
        let inv = e.downcast_ref::<InvalidTransition>().unwrap();
        println!("Cannot transition from {} to {} via {}", inv.current_state, inv.target_state, inv.action);
    }
    _ => unreachable!(),
}
```

---

## 3. Optimistic Locking

As in Ash's `optimistic_lock(:version)` change, an action that locks writes only if the record
still holds the version it was read at, so a concurrent update can't be overwritten:

```rust
resource! {
    BankAccount {
        table "bank_accounts";

        attributes {
            id: Uuid [pk];
            holder: String;
            balance: i64;
            version: i64 [default: 1];
        }

        actions {
            create open { primary; accept [holder, balance]; }
            update deposit { change optimistic_lock(version); accept [balance]; }
            update rename { accept [holder]; } // no lock: leaves the version alone
            destroy close { change optimistic_lock(version); }
        }
    }
}
```

### How it behaves:
1. The lock is the action's, not the attribute's: give the attribute a default, and add
   `change optimistic_lock(version);` to each update or destroy that should lock.
2. A locking update adds one to the version; actions without the lock leave it alone.
3. The write is filtered to the version the record was read at:
   ```sql
   UPDATE bank_accounts SET balance = ?, version = version + 1 WHERE id = ? AND version = ?
   ```
4. If another process changed the record in the meantime, nothing matches and it returns:
   ```rust
   Error::StaleRecord { resource: "BankAccount", id: account.id }
   ```
5. The lock guards the write however the action runs: as one statement, after a
   `before_action` hook, as a (soft) destroy, and in bulk. An update or destroy by id
   (`update_dynamic`, a GraphQL or RPC mutation) can't run over a query, so it reads the
   record first and writes at the version it read, as Ash does; a record changed between
   the two is `NotFound`, as AshGraphql answers it. In bulk, a stale record is left out
   rather than failing the batch, as in Ash.

---

## 3b. Atomic Updates

As in Ash, an update runs as one statement in the data layer rather than read, changed in
memory and written back. Each part of the action says how it runs there:

- **Changes** become values computed from the record as stored: `set`, `set_new`,
  `set_from_arg`, `relate_actor`, an optimistic lock's version (`version + 1`), and `updated_at`, which
  moves only when a value does. A custom change implements `CustomChange::atomic`, as an
  Ash change implements `atomic/3`; a state machine's transition sets the target state.
- **Validations, write policies and transitions** become conditions checked in the same
  statement, against the record as stored, each with the error it fails with: a built-in
  validation's, `Forbidden`, `StaleRecord`, or the state machine's `InvalidTransition`. A
  value the update sets outright is validated before the statement runs.

On Postgres the update locks the record (`FOR UPDATE`) and raises a failed condition's
error from the statement through an `ash_raise_error` function, created with the tables,
as AshPostgres does:

```sql
UPDATE "cabs" AS t SET "status" = s.new_status, ...
FROM (SELECT "id", $1 AS new_status, ...,
        CASE WHEN NOT ("status" = ANY($2)) THEN ash_raise_error(...) END AS check
      FROM "cabs" WHERE "id" = $3 LIMIT 1 FOR UPDATE) AS s
WHERE t."id" = s."id" AND s.check IS NULL
RETURNING t.*
```

The memory data layer runs it under its lock. SQLite counts as atomic-capable
(`can_update_atomically() == true`) and runs atomic updates by emulating write policies and
optimistic lock versions as `WHERE` filters (as AshSqlite does); an update whose validations
must check the stored record cannot raise from SQLite's statement (`can_raise_atomically() ==
false`) and fails with `Error::MustBeAtomic` unless `require_atomic false` is set. (In Elixir
Ash, `Ash.Actions.Update` requires both `:update_query` and `:expr_error` before raising
`MustBeAtomic`, so AshSqlite falls back silently.)

An update by id (`update_dynamic`, and a GraphQL update mutation) needs no read at all,
unless its action has an optimistic lock, which needs the version the record was read at.
One of a record in hand (`update_existing`, or an instance action such as
`cab.recall_on(&ctx)`) with an optimistic lock checks the record hasn't changed since,
failing with `StaleRecord` if it has.

Following Elixir Ash (`Ash.Actions.Update`), `require_atomic` is on by default for updates
and soft destroys, and is a no-op on data layers that do not support atomic updates
(`can_update_atomically() == false`), which keep the read-then-write fallback. On an
atomic-capable data layer (Postgres, Memory, SQLite), an update or soft destroy that cannot
run as one statement—because the action needs the record in memory (manual persistence, a
`before_action` hook, a change or validation function, a custom change or validation without
an `atomic` implementation, managed relationships, or a stored-record validation on SQLite)—never
falls back silently: it fails with `Error::MustBeAtomic` before any read, write, change
callback, validation callback, hook, or notification runs, unless the action opts out:

```rust
update rename {
    accept [title];
    change before_action(clean_title);
    require_atomic false; // reads the record first
}
```

Compared with Elixir Ash, `ash-rust` is intentionally stricter in three places on
atomic-capable data layers: SQLite counts as atomic-capable (raising `MustBeAtomic` on
stored-record validations while emulating write policies and optimistic locks via guards),
`bulk_update` and soft `bulk_destroy` enforce `require_atomic` (where Ash defaults to
`strategy: [:atomic, :stream]`), and `DynamicChangeset::for_update` / `for_destroy_with`
pre-check action-level atomicity before running changes or validations so rejected actions
produce zero callback side effects.

> **Upgrade note (breaking behavior change):** Previously, updates and soft destroys with
> `require_atomic` (the default) on atomic-capable data layers silently fell back to
> read-then-write during `bulk_update` and for nullable optimistic lock versions, and
> by-record changesets ran `Change::Func` / `Validation::Func` before rejecting with
> `MustBeAtomic`. Every update and soft destroy path (by-id, by-record, bulk, and archival)
> now enforces `require_atomic` strictly on atomic-capable data layers before any side
> effect. Data layers with `can_update_atomically() == false` keep the read-then-write
> fallback, matching Ash. Add `require_atomic false;` to any update or soft destroy action
> on an atomic-capable data layer that intentionally uses non-atomic changes, validations,
> hooks, or managed relationships.

## 3c. Atomic Destroys

Destroys follow Ash too. A soft destroy (including `#[archival]` destroys) is an update, so
it runs as one, atomically, with strict `require_atomic` enforcement across by-id,
by-record, and `bulk_destroy` paths and `atomic_upgrade_with` as an update has them, and
archives its `cascade_destroy` children after.

A hard destroy by id (`destroy_dynamic_by_id`, and a GraphQL destroy mutation, which runs
as AshGraphql's bulk destroy does) is one delete: its validations, write policies and lock
version are conditions checked in the statement, as an update's are, and it returns the
record as it was deleted. On Postgres:

```sql
DELETE FROM "cabs" AS t
USING (SELECT "id", CASE WHEN ... THEN ash_raise_error(...) END AS check
       FROM "cabs" WHERE "id" = $1 LIMIT 1 FOR UPDATE) AS s
WHERE t."id" = s."id" AND s.check IS NULL
RETURNING t.*
```

A hard destroy that needs the record (a change or validation function, a `before_action`
hook, `cascade_destroy`, or a relationship's `on_delete`) reads it first instead. As in
Ash, `require_atomic` doesn't apply to hard destroys, and one of a record in hand isn't
made atomic.

---

## 4. Keyset & Offset Pagination

Ash queries support two high-performance pagination strategies returning a uniform `Page<T>`:

```rust
pub struct Page<T> {
    pub results: Vec<T>,
    pub has_more: bool,
    pub limit: usize,
    pub offset: Option<usize>,
    pub total_count: Option<usize>,
    pub after: Option<String>,
    pub before: Option<String>,
}
```

### Keyset Cursor-Based Pagination (`page_keyset`)
Best for high-volume datasets, feeds, and infinite scrolls. Supports custom sorting across multiple columns with deterministic tie-breaking and bidirectional navigation (`after` and `before`):

```rust
// First page (sorted by views descending):
let page1 = Article::query(&ctx)
    .sort_by(Article::views, true)
    .page_keyset(20, None, None)
    .await?;

// Next page forward (using after cursor):
let page2 = Article::query(&ctx)
    .sort_by(Article::views, true)
    .page_keyset(20, page1.after.as_deref(), None)
    .await?;

// Previous page backward (using before cursor, returns immediately preceding page in original order):
let prev_page = Article::query(&ctx)
    .sort_by(Article::views, true)
    .page_keyset(20, None, page2.before.as_deref())
    .await?;
```

### Offset Pagination (`page_offset`)
Best for traditional page-number navigation:

```rust
let page = Article::query(&ctx)
    .page_offset(10, 20, /* count_total */ true)
    .await?;

println!("Total articles: {:?}", page.total_count());
```

---

## 5. Field-Level Policies & Data Redaction

While resource-level `policies` authorize whole-record access, `field_policies` secure individual attributes:

```rust
resource! {
    Employee {
        table "employees";

        actor {
            role: String;
        }

        attributes {
            id: Uuid [pk];
            user_id: Uuid;
            name: String;
            ssn: Option<String>;
            salary: Option<i64>;
        }

        policies {
            policy authenticated {
                authorize_if actor_present;
            }
        }

        field_policies {
            // ssn visible only to the employee themselves or HR admins
            field ssn {
                authorize_if relates_to_actor(user_id);
                authorize_if actor_attribute_equals(role, "admin");
            }

            // salary visible only to admins
            field salary {
                authorize_if actor_attribute_equals(role, "admin");
            }
        }
    }
}
```

### Behavior:
1. **Ordered Clauses & Default Deny**:
   Field policies use the same clause semantics as resource policies: clauses run in declaration order, the first deciding clause wins, and if no clause decides, the field is hidden. A field policy containing only `forbid_if` or `forbid_unless` always hides the field; for deny-list style, end with `authorize_if always;`.
2. **Redaction on Read**:
   If an unauthorized actor queries or gets an `Employee`, unauthorized fields are redacted to `Value::Null` (`None`).
3. **Reads only**:
   As in Ash, field policies govern what's read, not what's written: an action's policies authorize its writes. To restrict who may set a field, put it in an action only the right actors may run, or validate it.
4. **Safe Partial Updates**:
   Updating non-sensitive fields does not inadvertently erase redacted sensitive fields.

---

## 6. PubSub & Action Notifiers

In the Ash architecture, **Notifiers** run side-effects (e.g. broadcasting events, sending emails, notifying webhooks) **after an action has successfully committed**. They are strictly decoupled from the primary database transaction and never block or invalidate persistence.

### Core Primitives:
- `Notification`: Comprehensive event payload containing `resource`, `action`, `action_kind` (`Create`, `Update`, `Destroy`), `id`, `record: View`, `previous: Option<View>`, tenant and explicitly allowlisted metadata. Action arguments and actor attributes are not exported. See [Events and subscriptions](scoped-access.md#events-and-subscriptions).
- `Notifier`: Asynchronous event consumer trait:
  ```rust
  pub trait Notifier: Send + Sync + Debug + 'static {
      fn notify<'a>(
          &'a self,
          notification: &'a Notification,
      ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;
  }
  ```
- `PubSub`: High-throughput, pattern-matching in-memory event broker:
  - Supports wildcard topics: `"orders:*"`, `"order:create"`, `"*"`, `"order:*:paid"`.
  - Deduplicated delivery: each matching subscription receives an event exactly once per publication, even when matching multiple topic aliases.
- `PubSubNotifier`: Built-in notifier that bridges resource notifications to `PubSub`.

### Example: PubSub Event Subscription

```rust
use std::sync::Arc;
use ash_core::{Resource, Runtime, resource};
use ash_memory::Memory;
use ash_pubsub::{PubSub, PubSubNotifier};

// 1. Initialize PubSub broker and notifier from `ash-pubsub`
let pubsub = Arc::new(PubSub::new());
let notifier = Arc::new(PubSubNotifier::new(Arc::clone(&pubsub)));

// 2. Attach to execution Context (defined in `ash-core`)
let ctx = Runtime::new(Memory::new()).bootstrap().with_notifier(notifier);

// 3. Subscribe to topic patterns
let mut sub_all_orders = pubsub.subscribe(&ctx, &Order::DEF, "order:*")?;
let mut sub_order_creates = pubsub.subscribe(&ctx, &Order::DEF, "order:create")?;

// 4. Execute an action
let order = Order::create(&ctx)
    .customer("Alice")
    .amount(250)
    .await?;

// 5. Asynchronously receive typed notifications
let notif = sub_order_creates.recv().await?;
assert_eq!(notif.action, "create");
assert_eq!(notif.id, order.id);
```

### Transactional Atomicity with `Multi`:
When actions execute inside an atomic `Multi` transaction:
1. Notifications are **buffered in memory** while database mutations take place.
2. If any step fails and the transaction rolls back, **all queued notifications are dropped**—zero events are ever broadcast for uncommitted state.
3. If and only if the transaction commits successfully, all accumulated notifications are sequentially dispatched.

---

## 7. Ergonomic Leaps & Declarative Fluency

`ash-rust` provides declarative syntax improvements that eliminate boilerplate while preserving strict Rust compile-time type safety.

### 1. DRY Action Inputs (`accept [field1, field2]`)
Instead of repeating attribute types in action `accept` blocks, write `accept [field1, field2];`. The macro resolves types directly from `attributes`:

```rust
attributes {
    title: String;
    content: String;
    tag: Option<String>;
}

actions {
    create publish {
        // Types automatically resolved from attributes above!
        accept [title, content, tag];
    }
}
```

Optional field setters also implement `IntoOption`, accepting `&str`, `Some(...)`, and `None` without cumbersome wrapping:
```rust
Post::publish(&ctx)
    .title("Ergonomics")
    .content("Body")
    .tag("rust") // accepts &str directly!
    .await?;
```

### 2. Zero-Import Field Operators (`Resource::field`)
Attributes, calculations, aggregates, and relationships are automatically generated as associated constants directly on the resource struct. You no longer need to import `super::fields as f`:

```rust
// Query filtering with zero imports:
let active = Article::query(&ctx)
    .filter(Article::title.eq("Rust") & Article::views.gte(100))
    .load_rel(Article::comments)
    .load_aggregate(Article::comment_count)
    .all()
    .await?;
```

String and `CiString` attributes also get `contains`, `starts_with`, and `ends_with`. Wildcards in the text match literally, and only `CiString` fields ignore case:

```rust
let rust_posts = Article::query(&ctx)
    .filter(Article::title.contains("Rust"))
    .all()
    .await?;
```

### 3. Typed PubSub Ergonomics
Fluently attach `PubSub` to contexts and subscribe to typed event streams without string topic typos:

```rust
use ash_pubsub::{ContextPubSubExt, PubSub, PubSubResourceExt};

// 1. Fluent context setup:
let ctx = Runtime::new(Memory::new()).bootstrap().with_pubsub(Arc::clone(&pubsub));

// 2. Typed subscription streams:
let mut sub_all = Article::subscribe_all(&pubsub, &ctx)?;              // "article:*"
let mut sub_publish = Article::subscribe_action(&pubsub, &ctx, "publish")?; // "article:publish"
let mut sub_record = article.subscribe(&pubsub, &ctx, Some("archive"))?; // "article:<id>:archive"
```

### 4. Record Lifecycle & On-Demand Loading Helpers
Every `Resource` instance has access to `ResourceExt` helpers, plus typed nested loading via `Load<R>`, `Query::load_rel_with`, `Query::with_load`, and `load_on` (`Ash.load/3` equivalent):

```rust
// Reload the latest state from the database:
let refreshed = article.reload(&ctx).await?;

// Destroy record using primary destroy action:
article.destroy(&ctx).await?;

// Typed, nested, and shaped loads (one batched query per relationship level):
let chirps = Chirp::query(&ctx)
    .aggregate(Chirp::likes_count)
    .calc(Chirp::edited)
    .load_rel_with(Chirp::author, |u| u.aggregate(User::chirps_count))
    .all()
    .await?;

// Load onto already-fetched records (0 root queries when only loading relationships;
// works uniformly for `resource!` and `#[derive(Resource)]`):
let plan = Load::<Chirp>::new()
    .load_rel_with(Chirp::author, |u| u.aggregate(User::chirps_count));
let hydrated = plan.load_on(&ctx, chirps).await?;
let one = plan.load_one(&ctx, chirp).await?;
// With `use ash_core::ResourceExt;` in scope, `chirp.load_with(&ctx, plan)` is also available.
```

> **Upgrade note:** `Resource::attach` now takes `Vec<LoadedRow>` instead of `Vec<FieldMap>` so nested relationships attach recursively via `Resource::from_loaded`. Macro-generated resources update automatically.

### 5. Fluid Multi Pipeline (`ctx.multi()`)
Action builders directly implement `IntoChangeset`. You can pipe action builders directly into `ctx.multi()` without calling `.changeset()` or `.unwrap()`:

```rust
let results = ctx.multi()
    .create("author", Author::create(&ctx).name("Alice"))
    .create("post", Post::create(&ctx).title("First Post").content("Content"))
    .create_from("comment", |ctx, results| {
        let post: &Post = results.get("post").unwrap();
        Comment::create(ctx).post_id(post.id).body("Great post!").changeset()
    })
    .insert("batch_id", 42_i64)
    .commit() // runs atomically inside transaction when supported
    .await?;
```

---

## 8. Query Preparations

Preparations allow read actions to declare default query constraints (filters, sorting, limits, offsets) that run automatically every time the action is invoked.

```rust
resource! {
    Post {
        table "posts";

        attributes {
            id: Uuid [pk];
            title: String;
            status: String = "draft";
            views: i64 = 0;
            archived: bool = false;
        }

        actions {
            // Primary read filters out archived posts by default
            read read {
                primary;
                prepare filter(archived == false);
            }

            // Custom read action with default filter, descending sort, and limit
            read leaderboard {
                prepare filter(status == "published");
                prepare filter(archived == false);
                prepare sort(views, desc);
                prepare limit(10);
            }
        }
    }
}
```

### Usage
```rust
// Invariant: Preparations apply automatically
let active_posts = Post::query(&ctx).all().await?; // archived == false is active!

// Custom action preparations apply seamlessly
let top_ten = Post::leaderboard(&ctx).all().await?;

// Additional user filters chain via AND
let top_rust_posts = Post::leaderboard(&ctx)
    .filter(Post::title.eq("Rust in 2026"))
    .all()
    .await?;
```

---

## 9. Custom & SQL-Executable Calculations

Calculations compute dynamic values from attributes or other expressions. Simple calculations compile directly to SQL in SQLite (`SELECT`, `WHERE`, `ORDER BY`), while custom calculations run through Rust functions in memory:

```rust
fn custom_discount(fields: &FieldMap) -> ash_core::Result<Value> {
    let price = fields.get("price").and_then(|v| v.as_int()).unwrap_or(0);
    Ok(Value::String(if price > 50 { "VIP".into() } else { "NORMAL".into() }))
}

resource! {
    Product {
        table "products";

        attributes {
            id: Uuid [pk];
            name: String;
            code: String;
            price: i64;
            quantity: i64;
            views: i64 = 0;
            nickname: Option<String>;
        }

    calculations {
        // Arithmetic expressions:
        total_price: i64 = price * quantity;
        bonus_views: i64 = views + 100;

        // Built-in string/SQL functions:
        name_length: i64 = length(name);
        upper_code: String = upper(code);
        display_name: String = coalesce(nickname, name, "Product");

        // Conditional branching:
        badge: String = if_else(views >= 500, "Popular", "Regular");

        // Custom Rust function calculation:
        discount_tier: String = custom(custom_discount);

        // Runtime arguments via arg(name), loaded with calc_with_args:
        discounted(discount: i64): i64 = price - arg(discount);
    }
    }
}
```

### Querying, Filtering, & Sorting with Calculations
```rust
let products = Product::query(&ctx)
    .calc(Product::total_price)
    .calc(Product::badge)
    .filter(Product::total_price.gt(500))  // compiles to WHERE (price * quantity) > 500
    .sort_desc(Product::total_price)       // compiles to ORDER BY (price * quantity) DESC
    .all()
    .await?;

assert_eq!(products[0].total_price, Some(2000));
assert_eq!(products[0].badge, Some("Popular".into()));
```

---

## 10. Type-Safe Multi-Store Context Routing (`StoreRegistry` / `StoreTag`)

Resources can explicitly declare a type-level storage target via `store <Type>;` using zero-sized marker structs implementing `StoreTag`. This allows:
1. **Multiple instances of the same database engine** (e.g. `PrimarySqlite` vs. `AuditSqlite`, or primary write database vs. read replica).
2. **First-class third-party data layers** with zero changes to `ash-core`.
3. **Optional compile-time verification** via `HasStore<T>` markers.
4. **Storage-agnostic testing** where a unit test can route everything to `Memory` via `.with_default(memory)` without changing resource code.

```rust
use ash_core::{resource, Runtime, HasStore, StoreRegistry, StoreTag};

// 1. Define type-level store marker tags
pub struct PrimaryDb;
impl StoreTag for PrimaryDb {}

pub struct AuditDb;
impl StoreTag for AuditDb {}

// 2. Tag resources with their target store
resource! {
    User {
        table "users";
        store PrimaryDb; // <--- Type-level store binding

        attributes {
            id: Uuid [pk];
            email: String;
        }

        actions {
            create create { primary; accept [email]; }
            read read { primary; }
        }
    }
}

resource! {
    AuditLog {
        table "audit_logs";
        store AuditDb; // <--- Separate SQLite instance or external store

        attributes {
            id: Uuid [pk];
            action: String;
        }

        actions {
            create create { primary; accept [action]; }
            read read { primary; }
        }
    }
}
```

### Context Setup & Multi-Store Transactions
```rust
// 1. Configure type-safe StoreRegistry
let primary_sqlite = Sqlite::memory().await?;
let audit_sqlite = Sqlite::memory().await?;

let registry = StoreRegistry::new()
    .with_store::<PrimaryDb, _>(primary_sqlite)
    .with_store::<AuditDb, _>(audit_sqlite);

let ctx = Runtime::new(registry).bootstrap();

// 2. Operations automatically route to the right store!
let user = User::create(&ctx).email("alice@example.com").call().await?; // writes to PrimaryDb
let log = AuditLog::create(&ctx).action("UserRegistered").call().await?; // writes to AuditDb

// 3. Multi pipeline crossing stores seamlessly
ctx.multi()
    .create("user", User::create(&ctx).email("bob@example.com"))
    .create_from("log", |ctx, res| {
        let u: &User = res.get("user").unwrap();
        AuditLog::create(ctx).action(format!("Created user {}", u.id)).changeset()
    })
    .commit()
    .await?;
```

`DataLayerRegistry` is a type alias to `StoreRegistry`. Write `store SqliteStore;` / `MemoryStore` / `PostgresStore` (or a custom `StoreTag`); `data_layer sqlite` is an error.

---

## 11. Native Rust Enum Types (`#[derive(AshEnum)]` / `AshType`)

Eliminates stringly-typed attributes for status, category, and state columns. Native enums compile down to strings for SQL / in-memory storage, while giving callers 100% compile-time type safety, exhaustive pattern matching, and typed filter operators.

### Defining an Enum
```rust
use ash_core::AshEnum;

#[derive(AshEnum, Copy, Clone, Debug, PartialEq, Eq)]
pub enum TicketStatus {
    Draft,                       // serializes to "draft" by default
    #[ash(string = "in_progress")]
    InProgress,                  // custom serialized name
    #[ash(rename = "resolved")]
    Resolved,
    Closed,
}
```

### Resource Definition
AshEnum field types are stored as enums without an extra flag. `[enum]` is optional and still requires `AshEnum`:
```rust
resource! {
    Ticket {
        table "tickets";

        attributes {
            id: Uuid [pk];
            subject: String;
            status: TicketStatus [default: TicketStatus::Draft];
            priority: Option<Priority> [enum];
        }

        actions {
            create create {
                accept [subject, status, priority];
            }
        }
    }
}
```

### Type-Safe Queries & Matching
```rust
// Create with typed enum:
let ticket = Ticket::create(&ctx)
    .subject("Network Issue")
    .status(TicketStatus::InProgress)
    .await?;

// Exhaustive pattern matching without string parsing or wildcard fallback:
match ticket.status {
    TicketStatus::Draft => println!("Draft"),
    TicketStatus::InProgress => println!("Active"),
    TicketStatus::Resolved => println!("Done"),
    TicketStatus::Closed => println!("Archived"),
}

// Type-safe filter expressions:
let active = Ticket::query(&ctx)
    .filter(Ticket::status.eq(TicketStatus::InProgress))
    .all()
    .await?;
```

---

## 12. Extended Policy Primitives (`bypass`, `forbid_if`, `authorize_unless`, `forbid_unless`)

Ash policies support expressive negative conditions and bypass blocks that allow privileged actors to skip authorization ladders completely.

### Policy Evaluation & Bypass Position
Policies and their clauses follow Elixir Ash's semantics:

1. **Clauses within a policy run in declaration order**, and the **first clause that decides wins**:
   - `authorize_if`: if the check is true, authorize immediately; otherwise continue.
   - `forbid_if`: if the check is true, forbid immediately; otherwise continue.
   - `authorize_unless`: if the check is false, authorize immediately; otherwise continue.
   - `forbid_unless`: if the check is false, forbid immediately; otherwise continue.
   - If no clause decides (including a policy with only `forbid_if` / `forbid_unless`), the policy **denies**. For deny-list style, end the policy with `authorize_if always;`.
   - A check that cannot be evaluated for the actor and field fails closed: in `authorize_*` it does not decide and evaluation moves to the next clause; in `forbid_*` it decides forbidden.
2. **Policies across a resource also run in declaration order**:
   - Every applicable normal `policy` must authorize.
   - A `bypass` whose clauses authorize skips only the policies declared **after** it and authorizes the request; any normal policies declared **before** the bypass must still pass.
   - A `bypass` that does not authorize is ignored and evaluation continues to the remaining policies. (If only bypasses apply and none authorize, the request is denied.)
   - Put global admin bypasses at the top of the `policies` block so they skip everything that follows:

```rust
policies {
    // Declared first: admins skip all subsequent policies
    bypass {
        authorize_if actor_attribute_equals(role, "admin");
    }

    // Normal policy: clauses run top to bottom, first decision wins
    policy {
        forbid_if actor_attribute_equals(status, "banned");
        authorize_if relates_to_actor(author_id);
    }
}
```

### Actors and their keys
An `Actor`'s `id` is the primary key of the record it acts as, as Ash's `^actor(:id)`
is: `Actor::new(uuid)`, `Actor::new(42_i64)` or `Actor::new("alice")` give an
`ActorId::Uuid`, `Int` or `String`. Only a UUID, integer or string key can identify an
actor; `ash_authentication::AuthStrategy::to_actor` uses the record's `pk()` and
refuses any other primary-key type before it signs a token.

An actor built from a record also carries that record's resource:
`AuthStrategy::to_actor` sets it, and `Actor::new(id).of_resource("Customer")` does by
hand. Ownership checks use it. When `field` is a `belongs_to` foreign key, or the
resource's own primary key, `relates_to_actor(field)` and
`change relate_actor(field)` expect the actor's resource to be the one the field
relates to. Two actor resources with the same key (`Customer` 7 and `Staff` 7) don't
match each other's records, and `relate_actor` refuses the wrong resource. An actor
built with `Actor::new` alone has no resource, so it compares by key only; give it one
when an application binds more than one actor resource. A plain scalar column that is
neither a `belongs_to` foreign key nor the primary key names no principal either, so
its check also compares by key only; declare the relationship when an ownership field
must bind the actor's resource.

`relates_to_actor(field)` compares the field with that key as the field's type, in the
data layer, and `change relate_actor(field)` writes it, on create and on atomic
updates. The supported field types are UUID, integer and string. A field of another
type — `CiString`, `Date`, or any other string-backed type — never holds an actor's
key: `relates_to_actor` matches nothing and fails closed (a `forbid_if` on it denies),
and `relate_actor` returns `TypeMismatch`. An actor whose key has another type than a
supported field (a UUID actor and an integer column) relates to no record.
A field policy can relate the record's own key to the actor:

```rust
field_policies {
    field email {
        authorize_if relates_to_actor(id);
        authorize_if actor_attribute_equals(role, "admin");
    }
}
```

### Expressive Negative Primitives
- `forbid_if(check)`: Decides forbidden and stops if the check is `true`; otherwise moves to the next clause.
- `forbid_unless(check)`: Decides forbidden and stops if the check is `false`; otherwise moves to the next clause.
- `authorize_unless(check)`: Decides authorized and stops if the check is `false`; otherwise moves to the next clause.
- `authorize_if(check)`: Decides authorized and stops if the check is `true`; otherwise moves to the next clause.

Applicable across both resource `policies` and `field_policies` (where field policies govern read visibility and redaction).

> **Upgrade note (breaking behavior change):** Policy evaluation now matches Elixir Ash. Previously, `forbid_*` clauses always ran ahead of `authorize_*`, policies with no `authorize_*` clauses allowed whenever no forbid fired, and `bypass` blocks were lifted ahead of all normal policies. When upgrading:
> - Add `authorize_if always;` at the end of any policy or field policy that only contains `forbid_if` / `forbid_unless` and is meant to allow by default.
> - Place `forbid_if` / `forbid_unless` before `authorize_if` / `authorize_unless` when the forbid should take precedence.
> - Place `bypass` blocks before every policy they are meant to skip.

### Forbidden reads and filtered reads
As in Ash, a read's policies are settled in two steps. What depends on the actor alone is decided before any record is looked at: `actor_present`, `actor_attribute_equals`, and `relates_to_actor` or `authorize_if` over an actor that isn't there are false when they can't hold, and a `forbid_if` that holds forbids. If no policy then lets the reader read, the read is `Forbidden`, not an empty list. What depends on the record (`relates_to_actor(owner_id)` for an actor, `is_nil(field)`) becomes a filter, and the reader finds the rows it holds for.

So a read with no actor, against policies that all ask for one, is `Forbidden`; so is a banned author's read above. A customer reading someone else's tickets finds none. The same holds for a typed read, a GraphQL query, a `get` by id, and a relationship load, which fails the read that asked for it (`forbidden` at the relationship's path) where its destination forbids the reader. Aggregates and relationship filters, which Ash authorizes by narrowing, count and find none. A tenant the resource needs is asked for first: an anonymous read with no tenant is `TenantRequired`.

---

## 13. Changeset Lifecycle Hooks (`before_action`, `after_action`, `after_transaction`)

Ash changesets support granular lifecycle closure hooks directly on `Changeset<R>` and on action invocation builders:

- **`before_action`**: Executes right before data layer persistence. Receives mutable access to `&mut Changeset<R>`, allowing attribute modifications (`cs.change_attribute(...)`, sanitization, slug computation) or aborting the action by returning `Err(Error)`.
- **`after_action`**: Executes immediately after persistence within the transaction. Receives mutable access to the newly saved record `&mut R` (for audit logging, child associations, or in-memory enrichment).
- **`after_transaction`**: Executes after transaction completion (commit or rollback), receiving `Result<&R, &Error>`.

### Usage on Action Builders
Hooks can be chained directly onto fluent action builders:

```rust
let article = Article::create(&ctx)
    .title("Ash Framework in Rust")
    .body("Ad-hoc lifecycle hooks")
    // 1. Run right before database write
    .before_action(|cs| {
        if let Some(Value::String(title)) = cs.get_attribute("title") {
            let slug = title.to_lowercase().replace(' ', "-");
            cs.change_attribute("slug", slug);
        }
        Ok(())
    })
    // 2. Run right after persistence
    .after_action(|record| {
        println!("Persisted article with ID: {}", record.id);
        Ok(())
    })
    // 3. Run after transaction commit or rollback
    .after_transaction(|res| {
        match res {
            Ok(record) => println!("Transaction committed: {}", record.id),
            Err(err) => eprintln!("Transaction rolled back: {err}"),
        }
    })
    .await?;
```

### Usage on `Changeset<R>` Directly
Hooks can also be attached when constructing changesets manually or inside `Multi` pipelines:

```rust
let mut cs = Article::create(&ctx).title("Manual CS").changeset()?;
cs = cs.before_action(|cs| {
    cs.change_attribute("view_count", 0);
    Ok(())
});
let article = cs.commit(&ctx).await?;
```

---

## 14. Cascading Relationship Deletes (`on_delete: cascade | nilify | restrict`)

Relationships declare delete behavior. When a parent entity is destroyed via an Ash destroy action, Ash executes application-layer cascading actions for all dependent child records (ensuring child policies, validations, and notifiers are triggered rather than solely relying on raw database foreign key cascades). This applies to `has_one`, `has_many`, and `many_to_many`:

- **`cascade`**: Recursively finds and destroys all matching child records using their primary destroy actions. Also cascades across join resources in `many_to_many` relationships.
- **`nilify`**: Updates all dependent child records to set their foreign key attribute to `null`.
- **`restrict`**: If any dependent records exist when attempting to delete the parent, immediately aborts with `Error::DeleteRestricted { resource, relationship, count }`.

### Resource Definition
```rust
resource! {
    Author {
        table "authors";

        attributes {
            id: Uuid [pk];
            name: String;
        }

        relationships {
            // Multi-level recursive cascade
            has_many posts: Post [fk: author_id, on_delete: cascade];
        }

        actions {
            create create { accept [name]; }
            destroy destroy { primary; }
        }
    }
}

resource! {
    Department {
        table "departments";

        attributes {
            id: Uuid [pk];
            name: String;
        }

        relationships {
            // Aborts parent deletion if employees still exist
            has_many employees: Employee [fk: dept_id, on_delete: restrict];
        }

        actions {
            create create { accept [name]; }
            destroy destroy { primary; }
        }
    }
}

resource! {
    Team {
        table "teams";

        attributes {
            id: Uuid [pk];
            name: String;
        }

        relationships {
            // Sets player.team_id = null when team is deleted
            has_many players: Player [fk: team_id, on_delete: nilify];
        }

        actions {
            create create { accept [name]; }
            destroy destroy { primary; }
        }
    }
}
```

---

## 15. Managed Relationships (`manage_relationship` / Nested Writes)

Ash allows executing nested writes directly inside create and update actions without manually orchestrating multi-step pipelines. Managed relationships handle inserting children, populating foreign keys, updating existing records, and removing/disassociating omitted records atomically within the action transaction.

### Mutation Modes (`ManagedRelType`)
- **`Create`**: Creates child records with their foreign key pointing to the parent.
- **`Append`**: Adds new child records or links existing ones without removing omitted records.
- **`DirectControl`**: Full synchronization. Matches child inputs against existing records by primary key (`id`):
  - Items matching existing records are updated.
  - Items without an `id` (or with a new `id`) are created.
  - Existing records for this parent omitted from the inputs are deleted (or foreign keys set to `null` if the relationship specifies `on_delete: nilify`).

### Usage on Fluent Action Builders
Action builders generate strongly typed `manage_<rel>` methods as well as generic `.manage_relationship(...)` and `.manage_relationship_one(...)`:

```rust
// 1. Create Order with nested LineItems
let order = Order::create(&ctx)
    .customer("Alice")
    .manage_items(
        vec![
            LineItem::create(&ctx).item("Book").price(25),
            LineItem::create(&ctx).item("Pen").price(5),
        ],
        ManagedRelType::Create,
    )
    .await?;

// 2. Synchronize existing Order via DirectControl
let updated_order = Order::update(&ctx, order.id)
    .customer("Alice Cooper")
    .manage_items(
        vec![
            // Keep and update existing item
            [("id", Value::Uuid(item1.id)), ("price", Value::Int(30))].into_field_map(),
            // Add new item
            LineItem::create(&ctx).item("Bookmark").price(2).into_fields(),
            // Omitted items are destroyed automatically!
        ],
        ManagedRelType::DirectControl,
    )
    .await?;

// 3. Create parent with belongs_to child
let user = User::create(&ctx)
    .username("will")
    .manage_relationship_one(
        "profile",
        Profile::create(&ctx).bio("Software Engineer"),
        ManagedRelType::Create,
    )
    .await?;
```

### Declarative DSL via `change manage_relationship(...)`
Actions can accept arguments and declaratively manage the relationship:

```rust
resource! {
    Order {
        table "orders";

        attributes {
            id: Uuid [pk];
            customer: String;
        }

        relationships {
            has_many items: LineItem [fk: order_id];
        }

        actions {
            create create_with_items {
                primary;
                accept [customer];
                argument items: Vec<FieldMap>;
                change manage_relationship(items, create);
            }
        }
    }
}
```

## 16. Bulk & Batch Operations (`bulk_create`, `bulk_update`, `bulk_destroy`, chunked streaming)

`ash-rust` provides native, optimized bulk data operations directly mirroring Ash Elixir's bulk actions:
- `Resource::bulk_create(&ctx, inputs)`: Validates, sets defaults, checks policies, and inserts records in batched chunks.
- `Resource::bulk_update(&ctx, "action", updates)`: Updates many records, each with its own input, through one update action. Each runs the action's changes, validations, policies and hooks as a single update would, and writes only the attributes it changes. The batch is written together: on Postgres, in one `UPDATE … FROM (VALUES …)` however its rows differ, each row writing only its own columns and leaving the rest as stored. Each row is notified as an update. Ash's `bulk_update` applies one input to every record; this takes one per record, for streams like telemetry where every record reports its own values.
- `Resource::bulk_destroy(&ctx, ids)`: Verifies authorizations, applies cascading relationship deletes, and removes records using optimized multi-id batch deletes (`WHERE id IN (...)`).
- `Query::bulk_destroy(&ctx, "destroy", opts)`: Bulk destroys all records matching any complex query filter.
- `Query::chunked(batch_size, |chunk| ...)`: Streams query results in chunks without exhausting memory.
- `Query::chunked_keyset(batch_size, |chunk| ...)`: Streams keyset-ordered queries across massive tables with constant performance.
- `Multi::bulk_create` & `Multi::bulk_destroy`: Atomic bulk operations inside transactional multi pipelines.

### Bulk Options (`BulkCreateOptions`, `BulkUpdateOptions`, `BulkDestroyOptions`)
- `batch_size(usize)`: Chunk large collections into batches of N rows (default: all at once).
- `return_records(bool)`: Controls whether loaded/redacted records are returned in `BulkResult`.
- `stop_on_error(bool)`: Whether to halt on the first validation/persistence error or collect errors in `BulkResult.errors`.
- `notify(bool)`: Emits lifecycle action notifications to registered notifiers for each record.
- `upsert(identity, update_fields)`: Runs atomic upsert operations on conflict with the specified identity constraint (creates only).
- `transaction(BulkTransaction)`: Ash's `transaction` option. `Batch` (the default, as in Ash) writes each batch in a transaction: its notifications go out once it commits, and a row that fails after its batch is written rolls the batch back and fails every row in it, as Ash rolls back on error. `All` makes the whole action one transaction, its after-transaction hooks running inside it as Ash's do; `Off` writes each row alone, so a failed row fails by itself. A row that fails before its batch is written (a validation, a policy) fails alone either way, unless the action is `All`. A data layer that can't transact (`TransactionSupport::can_transact`) runs without one, as Ash checks `data_layer_can?(resource, :transact)`: ash-memory can't, as Ash's ETS layer can't. Bulk actions need a data layer with `TransactionSupport`, which Postgres, SQLite and memory all have.

### Example Usage
```rust
// 1. Bulk Create with chunking
let items = (1..=1000).map(|i| {
    [
        ("sku", format!("SKU-{i}").into()),
        ("title", format!("Product {i}").into()),
        ("price", 100.into()),
    ]
});

let opts = BulkCreateOptions::new().batch_size(250);
let result = Product::bulk_create_with_opts(&ctx, "create", items, opts).await?;
println!("Inserted {} items with {} errors", result.count, result.error_count);

// 2. Bulk Update: each record its own input, written together
let repriced = products.into_iter().map(|product| {
    let price = product.price * 110 / 100;
    (product, [("price", Value::from(price))])
});
let result = Product::bulk_update(&ctx, "update", repriced).await?;

// 3. Query Bulk Destroy
let del_result = Product::query(&ctx)
    .filter(Product::category.eq("Archived"))
    .bulk_destroy("destroy", BulkDestroyOptions::default())
    .await?;

// 4. Chunked Streaming
Product::query(&ctx)
    .filter(Product::price.gt(50))
    .chunked(100, |chunk| async move {
        for product in chunk {
            process(product);
        }
        Ok(())
    })
    .await?;
```

---

## 17. Declarative Action Hooks & CustomChange Hook Registration

Mirrors Ash Elixir's lifecycle hooks (`before_action`, `after_action`, `after_transaction`), supporting both declarative action-level DSL syntax and runtime registration from `CustomChange` modules:

### Capabilities
- **`before_action`**: Runs before persistence with mutable access to attributes (`&mut FieldMap`). Can mutate attributes, set computed values, or return `Err` to abort the action.
- **`after_action`**: Runs immediately after database persistence with mutable access to persisted attributes. Perfect for triggering dependent workflows, audit entries, or post-save field stamping.
- **`after_transaction`**: Runs once the database transaction commits (`Ok(&FieldMap)`) or rolls back (`Err(&Error)`).
- **Supports all Action Kinds**: Create, Update, and Destroy actions.
- **Dual Syntax**: Available both as direct action statements (`before_action my_fn;`) and wrapped inside Ash-style changes (`change before_action(my_fn);`).
- **Dynamic Hook Registration in `CustomChange`**: Reusable change plugins can attach hooks directly to `ChangeContext` (`ctx.before_action(...)`, `ctx.after_action(...)`, `ctx.after_transaction(...)`).

### Design Tradeoffs & Definition Options

| Approach | Definition Syntax | Needs Struct? | Captures Env? | Best For |
| :--- | :--- | :--- | :--- | :--- |
| **Action DSL hook** | `after_action my_fn;` or `after_action \|fields\| ...;` | No | No (fn pointer) | Simple action-level lifecycle triggers |
| **`change func(...)`** | `change func(my_fn)` or `change func(\|ctx\| ...)` | No | No (fn pointer) | Lightweight changes needing `ChangeContext` without struct ceremony |
| **`change custom(...)`** | `change custom(&MyPlugin)` | Yes (`CustomChange`) | No (`'static`) | Reusable change plugins shared across crates or resources |
| **Builder hooks** | `Post::create(&ctx).after_action(move \|rec\| ...)` | No | Yes (closures) | Request-scoped callbacks capturing HTTP headers, traces, or client handles |
| **Notifiers / PubSub** | `ctx.with_notifier(...)` or `Resource::subscribe_all(...)` | No | Yes (cross-cutting) | Global audit logs, event broadcast, or webhooks across all actions |

> **Note on `const` vs direct reference**: Unit structs like `struct AuditLogger;` can be passed directly as `change custom(&AuditLogger)` without defining a separate `const AUDIT: AuditLogger = AuditLogger;`, as unit struct references promote directly to `'static` in Rust.

### Example Usage
```rust
fn normalize_email(fields: &mut FieldMap) -> Result<()> {
    if let Some(Value::String(email)) = fields.get("email") {
        fields.insert("email".into(), Value::String(email.trim().to_lowercase()));
    }
    Ok(())
}

fn send_welcome_email(fields: &mut FieldMap) -> Result<()> {
    println!("Account created for: {:?}", fields.get("email"));
    Ok(())
}

resource! {
    User {
        table "users";

        attributes {
            id: Uuid [pk];
            email: String;
            status: String = "active";
        }

    actions {
        create register {
            primary;
            accept [email];

            // Shorthand syntax:
            before_action normalize_email;
            after_action send_welcome_email;
            after_transaction |res| {
                if res.is_ok() {
                    metrics::increment("user.registered");
                }
            };
        }

        update update {
            primary;
            accept [email];

            // Ash Elixir change wrapper syntax:
            change before_action(normalize_email);
        }

        destroy destroy {
            primary;
            before_action |fields| {
                if fields.get("status") == Some(&Value::String("protected".into())) {
                    return Err(Error::Constraint {
                        field: "status".into(),
                        message: "protected users cannot be deleted".into(),
                    });
                }
                Ok(())
            };
        }
    }
    }
}
```

---

## 18. Generic Actions (`generic <name>` / `returns` / `run |input|`)

In Ash Elixir, not all actions correspond to database CRUD operations. Generic actions represent arbitrary business workflows, computations, remote API calls, or email dispatches that benefit from the Ash action machinery: strongly-typed arguments, actor policies, input validation, and event notifications.

### Capabilities
- **Declarative Signature**: Defined using `generic <name> { returns <Type>; ... }` or `generic <name>, <Type> { ... }`. `action` is an error. `run` ends with `;`.
- **Strongly Typed Arguments**: Supports `argument <name>: <type>;`, with automatic inference for optional (`Option<T>`) parameters via `IntoOption`.
- **Auto-Generated Input Struct**: Generates a typed `ActionInput<'a, D>` struct giving clean field access (`input.arg`), actor extraction (`input.actor()`), and execution context (`input.context()`).
- **Inline or Dynamic Runner**: Provide business logic inline with `run |input| async move { ... }` or pass a custom runner dynamically using `.run(|input| async move { ... })`.
- **Policy Authorization**: Integrates directly with the resource policy engine; policies are checked against the actor prior to action execution.
- **Event Notifications**: Automatically creates and dispatches a lifecycle `Notification` with `ActionKind::Generic` to all registered notifiers upon completion.

### Example Usage
```rust
resource! {
    Messenger {
        actions {
            generic send_message {
                argument recipient: String;
                argument content: String;
                argument priority: Option<String>;
                returns String;

                run |input| async move {
                    let prio = input.priority.unwrap_or_else(|| "normal".into());
                    let sender = match input.actor() {
                        Some(actor) => format!("user-{}", actor.id),
                        None => "anonymous".into(),
                    };
                    Ok(format!("[{}] From {}: '{}' to {}", prio, sender, input.content, input.recipient))
                };
            }
        }
    }
}

// 1. Fluent Builder Invocation:
let result = Messenger::send_message(&ctx)
    .recipient("alice@example.com")
    .content("System reboot in 5m")
    .priority("high")
    .call()
    .await?;

// 2. Dynamic runner injection (when no inline runner is defined):
let custom_result = Messenger::dynamic_operation(&ctx)
    .argument_x("value")
    .run(|input| async move {
        Ok(42)
    })
    .await?;
```

---

## 19. Tenant and context metadata

`Runtime` binds the actor and tenant at the application boundary. Context clones and
transactions retain that immutable scope. Queries, changesets and generated builders
cannot replace it. See [Scoped access](scoped-access.md) for system scopes,
credential grants, transport binding and cross-scope transaction behavior.

### Capabilities

- `runtime.bind(actor, tenant)` creates a request scope. `ctx.tenant()` borrows its tenant.
- `runtime.system().bind(actor, tenant)` creates an explicit privileged scope that still enforces tenancy.
- `ctx.with_metadata("trace_id", "abc")` adds request metadata. `ctx.get_metadata("trace_id")` borrows it.
- Actions and queries use the tenant bound in their context.
- **ValidationContext & ChangeContext Integration**:
  - `ValidationContext` and `ChangeContext` expose `ctx.tenant: Option<&str>` and `ctx.metadata: &FieldMap`.
  - Custom validations and changes can enforce tenant isolation or automatically populate tenant foreign keys.
- **Notification & Generic Action Propagation**:
  - Committed `Notification` payloads include `.tenant: Option<String>` and expose only explicitly allowlisted metadata.
  - Generic action input structs expose `input.tenant()` and `input.metadata()`.
- **Resource-level `multitenancy`**: `multitenancy { strategy: attribute; attribute: tenant_id; }` stamps the tenant attribute on create and scopes reads. `strategy: context` keeps each tenant's rows apart in the data layer (a Postgres schema per tenant, a memory table per tenant; SQLite refuses) without writing a column. Create without a tenant is `Error::TenantRequired` unless `global: true`.

### Example Usage
```rust
// 1. Bind an execution context with tenant and metadata
let runtime = Runtime::new(data_layer);
let ctx = runtime.bind(None, Some("tenant_acme".into()))
    .with_metadata("request_id", "req-xyz-987")
    .with_metadata("client_ip", "192.168.1.1");

// 2. Resource mutations inherit tenant and metadata
let doc = Document::create(&ctx)
    .title("Quarterly Report")
    .call()
    .await?;

// 3. Trusted application code binds another tenant deliberately
let beta = runtime.bind(None, Some("tenant_beta".into()));
let doc_alt = Document::create(&beta)
    .title("Partner Overview")
    .call()
    .await?;

// 4. Custom validation inspecting tenant
pub struct RequireTenant;
impl CustomValidation for RequireTenant {
    fn validate(&self, ctx: &ValidationContext<'_>) -> Result<()> {
        if ctx.tenant.is_none() {
            return Err(Error::Validation {
                field: "tenant".into(),
                message: "tenant context required".into(),
            });
        }
        Ok(())
    }
}
```









