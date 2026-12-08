# Objective DB Engine
A GraphQL engine for Objective DB
## Warning:
Fully developed using Claude as I don't know regular expressions really well. Rewritten by Deepseek.
## Hope
A fully manual rewrite by a highly skilled programmer
## Objective
To make it easier to interact with objective_db

## Installation
Requires Rust 1.95 or newer.

```toml
[dependencies]
objective_db_engine = "0.0.1"
easy_bson = "0.1.4"
```

## Quick start
```rust
use easy_bson::{Dynamic, Map};
use objective_db_engine::ObjectiveDbEngine;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let schema = r#"
        enum Kind { OFFICE STUDIO }
        type Facility { location: String!  kind: Kind }
        type Query { company_name: String  facilities: [Facility!]! }
    "#;
    let engine = ObjectiveDbEngine::new(schema, "./database")?;

    // Write
    engine.execute(r#"mutation {
        name: set(field: "company_name", value: "Hypomanic Studios")
        places: set(field: "facilities", value: [{location: "Aguadilla", kind: STUDIO}])
    }"#, Map::new())?;

    // Write using variables
    let mut facility = Map::new();
    facility.insert("location".to_string(), Dynamic::String("Utuado".to_string()));
    let mut variables = Map::new();
    variables.insert("new".to_string(), Dynamic::Map(facility));
    engine.execute(
        r#"mutation($new: Facility!) { push(field: "facilities", value: $new) }"#,
        variables,
    )?;

    // Read
    let mut data = engine.execute(
        "{ company_name facilities { id location kind } }",
        Map::new(),
    )?;
    if let Dynamic::String(name) = data.get("company_name".to_string()) {
        println!("{name}");
    }

    // Change one object using its id
    if let Dynamic::List(facilities) = data.get("facilities".to_string()) {
        if let Some(Dynamic::Map(mut first)) = facilities.into_iter().next() {
            if let Dynamic::String(id) = first.get("id".to_string()) {
                let mut variables = Map::new();
                variables.insert("id".to_string(), Dynamic::String(id));
                engine.execute(
                    r#"mutation($id: ID!) { set(id: $id, field: "location", value: "Ponce") }"#,
                    variables.clone(),
                )?;

                // Delete it, along with all of its children
                engine.execute(r#"mutation($id: ID!) { delete(id: $id) }"#, variables)?;
            }
        }
    }
    Ok(())
}
```

`execute` returns the contents of GraphQL's `data` as an `easy_bson::Map`, so you can call `save_as_bytes()` on it to get BSON. Failures return a `GraphQLError` with a `message`.

## Variables
The second argument of `execute` is the variables map. It carries values that your program only knows while running, such as user input or an `id` from an earlier query.

You could build them into the query text with `format!`, but a quote in the value would break the query, and user input could change what the query does. Variables are passed as data and are never parsed as GraphQL.

To use a variable:

1. Declare it after `query` or `mutation`: `mutation($name: String!)`.
2. Use it in place of a value: `value: $name`.
3. Insert it into the map under the same name, **without** the `$`.

```rust
use easy_bson::{Dynamic, Map};
use objective_db_engine::ObjectiveDbEngine;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let engine = ObjectiveDbEngine::new("type Query { company_name: String }", "./database")?;

    let typed_by_user = r#"The "Best" Studio"#; // quotes are safe
    let mut variables = Map::new();
    variables.insert("name".to_string(), Dynamic::String(typed_by_user.to_string()));

    engine.execute(
        r#"mutation($name: String!) { set(field: "company_name", value: $name) }"#,
        variables,
    )?;

    // No variables? Pass an empty map.
    engine.execute("{ company_name }", Map::new())?;
    Ok(())
}
```

| GraphQL type | Value to insert |
|---|---|
| `String`, `ID`, enums | `Dynamic::String` |
| `Int` | `Dynamic::Integer` |
| `Float` | `Dynamic::Float` |
| `Boolean` | `Dynamic::Boolean` |
| An object type | `Dynamic::Map` |
| A list | `Dynamic::List` |

- A `!` variable must be present. Otherwise a missing or `Dynamic::Null` variable uses its default (`$n: Int = 1`), or is null.
- Values are checked against the schema type of the field they are written to.
- Keys in the map that the operation does not declare are ignored.

## IDs
A GraphQL `id` is the object's `objective_db` uuid. It is created automatically and can never be changed: writing `id` or `uuid` is an error. Selecting `id` always returns the uuid. Every object has an `id` field, whether or not your schema declares `id: ID!`. The entry object's id is `"entry"`.

## Schema
`type Query` describes the database entry object. Do not declare `type Mutation`; mutations are built in.

| Supported | Not supported |
|---|---|
| `type`, `enum` | `input`, `interface`, `union`, `schema` blocks |
| `String`, `Int`, `Float`, `Boolean`, `ID` | Custom scalars |
| `!` and single lists such as `[Facility!]!` | Nested lists, field arguments |

- `uuid` cannot be used as a field name.
- `Int` is 64-bit (standard GraphQL is 32-bit).
- Reading an empty `!` field is an error. An empty `!` list reads as `[]`.
- When creating an object, all of its `!` fields are required.

## Mutations
| Mutation | What it does |
|---|---|
| `set(field, value)` | Replaces a field |
| `unset(field)` | Deletes a nullable field |
| `push(field, value)` | Appends one item to a list |
| `insertAt(field, index, value)` | Inserts one item at a position |
| `pop(field, index)` | Deletes the item at a position |
| `move(field, from, to)` | Moves a list item |
| `swap(field, from, to)` | Swaps two list items |
| `delete(id)` | Deletes an object |

Except for `delete`, each accepts an optional `id` to change a nested object instead of the entry. Deleting or replacing an object also deletes all of its children.

A mutation returns `true`. Add a selection to read back the object you changed. For `push` that is the object holding the list, and for `delete` it is the parent of the deleted object:

```graphql
mutation {
  push(field: "facilities", value: {location: "Caguas"}) {
    facilities { id location }
  }
}
```

Use aliases to call the same mutation twice:

```graphql
mutation {
  a: push(field: "facilities", value: {location: "Arecibo"})
  b: push(field: "facilities", value: {location: "Mayaguez"})
}
```

## Queries
Aliases, fragments, variables, `@skip`, `@include` and `__typename` are supported. Introspection and subscriptions are not. Send one operation per request.

## Limitations
- No locking: do not write to the same database from several places at once.
- No rollback: requests are validated first, but if a later mutation fails while running (for example, a bad index), earlier ones stay saved.
- If you remove an object field from the schema, the engine no longer deletes the files stored under it.

## Testing
```sh
cargo test
```