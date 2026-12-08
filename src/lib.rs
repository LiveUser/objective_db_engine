//! A small GraphQL engine over `objective_db`.
//!
//! `type Query` in your schema describes the database entry object.
//! The GraphQL `id` of an object is its objective_db uuid. Mutations are built in:
//!   set(id, field, value)            replace a field
//!   unset(id, field)                 delete a nullable field
//!   push(id, field, value)           append to a list
//!   insertAt(id, field, index, value)
//!   pop(id, field, index)
//!   move(id, field, from, to)
//!   swap(id, field, from, to)
//!   delete(id)                       delete an object and all of its children
//! `id` is the object to change (omit it for the entry object; `delete` requires it).

use easy_bson::*;
use graphql_parser::query as q;
use graphql_parser::schema as s;
use objective_db::*;
use std::collections::{HashMap, HashSet};

const ROOT: &str = "Query";
const MAX_DEPTH: usize = 32;

type Result<T> = std::result::Result<T, GraphQLError>;
type SelectionSet<'a> = q::SelectionSet<'a, String>;

#[derive(Debug, Clone)]
pub struct GraphQLError {
    pub message: String,
}

impl std::fmt::Display for GraphQLError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for GraphQLError {}

impl From<DbError> for GraphQLError {
    fn from(e: DbError) -> Self {
        GraphQLError { message: e.message }
    }
}

fn err<T>(message: impl Into<String>) -> Result<T> {
    Err(GraphQLError { message: message.into() })
}

// ---------------------------------------------------------------- schema

#[derive(Debug, Clone)]
struct FieldDef {
    name: String,
    base: String,
    list: bool,
    required: bool,
    item_required: bool,
}

#[derive(Default)]
struct Schema {
    objects: HashMap<String, Vec<FieldDef>>,
    enums: HashMap<String, Vec<String>>,
}

fn field_def(name: &str, ty: &s::Type<'_, String>) -> Result<FieldDef> {
    let (required, ty) = match ty {
        s::Type::NonNullType(inner) => (true, inner.as_ref()),
        other => (false, other),
    };
    let (list, item_required, ty) = match ty {
        s::Type::ListType(inner) => match inner.as_ref() {
            s::Type::NonNullType(item) => (true, true, item.as_ref()),
            item => (true, false, item),
        },
        other => (false, false, other),
    };
    match ty {
        s::Type::NamedType(base) => Ok(FieldDef {
            name: name.to_string(),
            base: base.clone(),
            list,
            required,
            item_required,
        }),
        _ => err(format!("field '{name}': nested lists are not supported")),
    }
}

impl Schema {
    fn parse(source: &str) -> Result<Schema> {
        let document = s::parse_schema::<String>(source)
            .map_err(|e| GraphQLError { message: format!("invalid schema: {e}") })?;
        let mut schema = Schema::default();
        for definition in &document.definitions {
            let duplicate = match definition {
                s::Definition::TypeDefinition(s::TypeDefinition::Object(o)) => {
                    if o.name == "Mutation" {
                        return err("do not declare 'Mutation', mutations are built in");
                    }
                    let mut fields: Vec<FieldDef> = Vec::new();
                    for f in &o.fields {
                        if !f.arguments.is_empty() {
                            return err(format!("field '{}': arguments are not supported", f.name));
                        }
                        let def = field_def(&f.name, &f.field_type)?;
                        // `id` is built into every object: it is the objective_db uuid.
                        if def.name == "id" {
                            if def.base != "ID" || def.list {
                                return err("'id' must be of type ID");
                            }
                            continue;
                        }
                        // objective_db treats a map with a 'uuid' key as a reference.
                        if def.name == "uuid" {
                            return err("'uuid' is reserved by objective_db, use 'id'");
                        }
                        if fields.iter().any(|x| x.name == def.name) {
                            return err(format!("duplicate field '{}'", def.name));
                        }
                        fields.push(def);
                    }
                    schema.enums.contains_key(&o.name)
                        || schema.objects.insert(o.name.clone(), fields).is_some()
                }
                s::Definition::TypeDefinition(s::TypeDefinition::Enum(e)) => {
                    let values = e.values.iter().map(|v| v.name.clone()).collect();
                    schema.objects.contains_key(&e.name)
                        || schema.enums.insert(e.name.clone(), values).is_some()
                }
                _ => return err("only 'type' and 'enum' definitions are supported"),
            };
            if duplicate {
                return err("duplicate type name in schema");
            }
        }
        if !schema.objects.contains_key(ROOT) {
            return err("schema needs a 'type Query'");
        }
        for f in schema.objects.values().flatten() {
            let scalar = matches!(f.base.as_str(), "String" | "Int" | "Float" | "Boolean" | "ID");
            if !scalar && !schema.objects.contains_key(&f.base) && !schema.enums.contains_key(&f.base) {
                return err(format!("field '{}': unknown type '{}'", f.name, f.base));
            }
        }
        Ok(schema)
    }

    fn is_object(&self, name: &str) -> bool {
        self.objects.contains_key(name)
    }

    fn field(&self, type_name: &str, name: &str) -> Result<&FieldDef> {
        match self.objects.get(type_name).and_then(|f| f.iter().find(|f| f.name == name)) {
            Some(f) => Ok(f),
            None => err(format!("type '{type_name}' has no field '{name}'")),
        }
    }

    // ------------------------------------------------------------ validation

    /// Checks a scalar or enum and returns it in its canonical form.
    fn scalar(&self, base: &str, value: Dynamic) -> Result<Dynamic> {
        use Dynamic as D;
        Ok(match (base, value) {
            ("String" | "ID", D::String(v)) => D::String(v),
            ("ID", D::Integer(v)) => D::String(v.to_string()),
            ("Int", D::Integer(v)) => D::Integer(v),
            ("Int", D::UnsignedInteger(v)) if v <= i64::MAX as u64 => D::Integer(v as i64),
            ("Float", D::Float(v)) if v.is_finite() => D::Float(v),
            ("Float", D::Integer(v)) => D::Float(v as f64),
            ("Float", D::UnsignedInteger(v)) => D::Float(v as f64),
            ("Boolean", D::Boolean(v)) => D::Boolean(v),
            (_, D::String(v)) if self.enums.get(base).is_some_and(|e| e.contains(&v)) => D::String(v),
            (_, other) => return err(format!("expected {base}, got {other:?}")),
        })
    }

    /// Validates a value for a whole field (including list wrappers).
    fn input(&self, def: &FieldDef, value: Dynamic) -> Result<Dynamic> {
        match value {
            Dynamic::Null if def.required => err(format!("'{}' is required", def.name)),
            Dynamic::Null => Ok(Dynamic::Null),
            Dynamic::List(items) if def.list => Ok(Dynamic::List(
                items.into_iter().map(|i| self.input_item(def, i)).collect::<Result<_>>()?,
            )),
            other if def.list => err(format!("'{}' expects a list, got {other:?}", def.name)),
            other => self.input_item(def, other),
        }
    }

    /// Validates one value of the field's base type.
    fn input_item(&self, def: &FieldDef, value: Dynamic) -> Result<Dynamic> {
        let required = if def.list { def.item_required } else { def.required };
        match value {
            Dynamic::Null if required => err(format!("'{}' cannot be null", def.name)),
            Dynamic::Null => Ok(Dynamic::Null),
            Dynamic::Map(mut map) if self.is_object(&def.base) => {
                let present = keys(&map)?;
                if present.iter().any(|k| k == "id") {
                    return err("'id' is assigned by objective_db and cannot be written");
                }
                for key in &present {
                    self.field(&def.base, key)?;
                }
                let mut out = Map::new();
                for f in &self.objects[&def.base] {
                    let checked = self.input(f, map.get(f.name.clone()))?;
                    if present.contains(&f.name) {
                        out.insert(f.name.clone(), checked);
                    }
                }
                Ok(Dynamic::Map(out))
            }
            other if self.is_object(&def.base) => {
                err(format!("'{}' expects a {} object, got {other:?}", def.name, def.base))
            }
            other => self.scalar(&def.base, other).map_err(|e| GraphQLError {
                message: format!("'{}': {}", def.name, e.message),
            }),
        }
    }
}

/// `easy_bson::Map` cannot be iterated, so walk the top level of its saved bytes.
fn keys(map: &Map) -> Result<Vec<String>> {
    let bytes = map.save_as_bytes().map_err(|e| GraphQLError { message: e.message })?;
    let length = |at: usize| i32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]) as usize;
    let mut keys = Vec::new();
    let mut at = 4; // skip the document length
    while bytes[at] != 0 {
        let kind = bytes[at];
        let name: Vec<u8> = bytes[at + 1..].iter().copied().take_while(|&b| b != 0).collect();
        at += name.len() + 2;
        keys.push(String::from_utf8_lossy(&name).into_owned());
        // These are the only types easy_bson writes.
        at += match kind {
            0x01 | 0x12 => 8,         // float, int64
            0x02 => 4 + length(at),   // string
            0x03 | 0x04 => length(at), // map, list
            0x08 => 1,                // boolean
            0x0A => 0,                // null
            other => return err(format!("unsupported BSON type {other}")),
        };
    }
    Ok(keys)
}

/// uuids referenced by a stored value (a reference or a list of references).
fn refs(value: Dynamic) -> Vec<String> {
    match value {
        Dynamic::Map(mut m) => match m.get("uuid".to_string()) {
            Dynamic::String(uuid) => vec![uuid],
            _ => vec![],
        },
        Dynamic::List(list) => list.into_iter().flat_map(refs).collect(),
        _ => vec![],
    }
}

fn list_of(object: &DbObject, key: &str) -> Result<Vec<Dynamic>> {
    match object.view()?.get(key.to_string()) {
        Dynamic::List(list) => Ok(list),
        Dynamic::Null => Ok(vec![]),
        _ => err(format!("stored '{key}' is not a list")),
    }
}

// ---------------------------------------------------------------- request

struct Selected<'q, 'a> {
    key: String,
    field: &'q q::Field<'a, String>,
    sets: Vec<&'q SelectionSet<'a>>,
}

struct Request<'q, 'a> {
    schema: &'q Schema,
    fragments: HashMap<&'q str, &'q q::FragmentDefinition<'a, String>>,
    variables: HashMap<String, Dynamic>,
}

impl<'q, 'a> Request<'q, 'a> {
    fn value(&self, value: &q::Value<'a, String>) -> Result<Dynamic> {
        Ok(match value {
            q::Value::Variable(name) => match self.variables.get(name) {
                Some(v) => v.clone(),
                None => return err(format!("undeclared variable ${name}")),
            },
            q::Value::Int(n) => match n.as_i64() {
                Some(n) => Dynamic::Integer(n),
                None => return err("integer out of range"),
            },
            q::Value::Float(f) => Dynamic::Float(*f),
            q::Value::String(v) | q::Value::Enum(v) => Dynamic::String(v.clone()),
            q::Value::Boolean(b) => Dynamic::Boolean(*b),
            q::Value::Null => Dynamic::Null,
            q::Value::List(l) => Dynamic::List(l.iter().map(|v| self.value(v)).collect::<Result<_>>()?),
            q::Value::Object(o) => {
                let mut map = Map::new();
                for (k, v) in o {
                    map.insert(k.clone(), self.value(v)?);
                }
                Dynamic::Map(map)
            }
        })
    }

    /// Applies @skip and @include.
    fn included(&self, directives: &[q::Directive<'a, String>]) -> Result<bool> {
        for d in directives {
            let wanted = match d.name.as_str() {
                "include" => true,
                "skip" => false,
                other => return err(format!("unknown directive @{other}")),
            };
            match d.arguments.as_slice() {
                [(name, v)] if name == "if" => match self.value(v)? {
                    Dynamic::Boolean(b) if b == wanted => {}
                    Dynamic::Boolean(_) => return Ok(false),
                    _ => return err("'if' must be a Boolean"),
                },
                _ => return err(format!("@{} needs exactly 'if'", d.name)),
            }
        }
        Ok(true)
    }

    /// Flattens fragments and merges fields that share a response key.
    fn collect(&self, type_name: &str, sets: &[&'q SelectionSet<'a>]) -> Result<Vec<Selected<'q, 'a>>> {
        let mut out = Vec::new();
        for set in sets {
            self.collect_into(type_name, set, &mut Vec::new(), &mut out)?;
        }
        Ok(out)
    }

    fn collect_into(
        &self,
        type_name: &str,
        set: &'q SelectionSet<'a>,
        spreading: &mut Vec<&'q str>,
        out: &mut Vec<Selected<'q, 'a>>,
    ) -> Result<()> {
        for selection in &set.items {
            match selection {
                q::Selection::Field(field) => {
                    if !self.included(&field.directives)? {
                        continue;
                    }
                    let key = field.alias.clone().unwrap_or_else(|| field.name.clone());
                    match out.iter_mut().find(|s| s.key == key) {
                        Some(s) if s.field.name == field.name && s.field.arguments == field.arguments => {
                            s.sets.push(&field.selection_set)
                        }
                        Some(_) => return err(format!("conflicting fields for '{key}', use aliases")),
                        None => out.push(Selected { key, field, sets: vec![&field.selection_set] }),
                    }
                }
                q::Selection::FragmentSpread(spread) => {
                    if !self.included(&spread.directives)? {
                        continue;
                    }
                    let name = spread.fragment_name.as_str();
                    let Some(fragment) = self.fragments.get(name) else {
                        return err(format!("unknown fragment '{name}'"));
                    };
                    if spreading.contains(&name) {
                        return err(format!("fragment cycle at '{name}'"));
                    }
                    let q::TypeCondition::On(on) = &fragment.type_condition;
                    if on != type_name {
                        return err(format!("fragment '{name}' is on {on}, not {type_name}"));
                    }
                    spreading.push(name);
                    self.collect_into(type_name, &fragment.selection_set, spreading, out)?;
                    spreading.pop();
                }
                q::Selection::InlineFragment(inline) => {
                    if !self.included(&inline.directives)? {
                        continue;
                    }
                    if let Some(q::TypeCondition::On(on)) = &inline.type_condition {
                        if on != type_name {
                            return err(format!("inline fragment on {on}, not {type_name}"));
                        }
                    }
                    self.collect_into(type_name, &inline.selection_set, spreading, out)?;
                }
            }
        }
        Ok(())
    }

    /// Validates a selection against the schema without touching the database.
    fn check(&self, type_name: &str, sets: &[&'q SelectionSet<'a>], depth: usize) -> Result<()> {
        if depth > MAX_DEPTH {
            return err("query is too deep");
        }
        for s in self.collect(type_name, sets)? {
            let name = s.field.name.as_str();
            if !s.field.arguments.is_empty() {
                return err(format!("'{name}' takes no arguments"));
            }
            let base = match name {
                "__typename" | "id" => None,
                _ => Some(&self.schema.field(type_name, name)?.base),
            };
            let has_selection = s.sets.iter().any(|x| !x.items.is_empty());
            match base.filter(|b| self.schema.is_object(b)) {
                Some(base) if has_selection => self.check(base, &s.sets, depth + 1)?,
                Some(_) => return err(format!("'{name}' needs a selection of subfields")),
                None if has_selection => return err(format!("'{name}' has no subfields")),
                None => {}
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------ read

    fn read(&self, object: &DbObject, type_name: &str, sets: &[&'q SelectionSet<'a>]) -> Result<Map> {
        self.read_map(object, object.view()?, Some(object.uuid.clone()), type_name, sets)
    }

    fn read_map(
        &self,
        object: &DbObject,
        mut stored: Map,
        uuid: Option<String>,
        type_name: &str,
        sets: &[&'q SelectionSet<'a>],
    ) -> Result<Map> {
        let mut out = Map::new();
        for s in self.collect(type_name, sets)? {
            let value = match s.field.name.as_str() {
                "__typename" => Dynamic::String(type_name.to_string()),
                // The entry object's uuid is "entry".
                // Inline maps have no file, so no id.
                "id" => uuid.clone().map_or(Dynamic::Null, Dynamic::String),
                name => {
                    let def = self.schema.field(type_name, name)?;
                    match stored.get(name.to_string()) {
                        Dynamic::Null if def.list && def.required => Dynamic::List(vec![]),
                        Dynamic::Null if def.required => {
                            return err(format!("{type_name}.{name} is non-null but has no value"));
                        }
                        Dynamic::Null => Dynamic::Null,
                        Dynamic::List(items) if def.list => Dynamic::List(
                            items
                                .into_iter()
                                .map(|i| self.read_item(object, def, i, &s.sets))
                                .collect::<Result<_>>()?,
                        ),
                        _ if def.list => return err(format!("stored '{name}' is not a list")),
                        v => self.read_item(object, def, v, &s.sets)?,
                    }
                }
            };
            out.insert(s.key, value);
        }
        Ok(out)
    }

    fn read_item(
        &self,
        parent: &DbObject,
        def: &FieldDef,
        value: Dynamic,
        sets: &[&'q SelectionSet<'a>],
    ) -> Result<Dynamic> {
        let required = if def.list { def.item_required } else { def.required };
        if matches!(value, Dynamic::Null) {
            return if required { err(format!("'{}' contains null", def.name)) } else { Ok(value) };
        }
        if !self.schema.is_object(&def.base) {
            return self.schema.scalar(&def.base, value).map_err(|e| GraphQLError {
                message: format!("stored '{}': {}", def.name, e.message),
            });
        }
        let Dynamic::Map(mut map) = value else {
            return err(format!("stored '{}' is not an object", def.name));
        };
        Ok(Dynamic::Map(match map.get("uuid".to_string()) {
            // A reference to another file.
            Dynamic::String(uuid) => self.read(&parent.select(uuid), &def.base, sets)?,
            // objective_db keeps maps nested inside an inserted map in the same file.
            _ => self.read_map(parent, map, None, &def.base, sets)?,
        }))
    }

    // ------------------------------------------------------------ write

    /// Creates a child object. objective_db only splits out the top level of a map,
    /// so nested objects are inserted one level at a time.
    fn create(&self, parent: &DbObject, def: &FieldDef, mut value: Map, append: bool) -> Result<()> {
        let present = keys(&value)?;
        let mut shallow = Map::new();
        let mut nested = Vec::new();
        for f in &self.schema.objects[&def.base] {
            if !present.contains(&f.name) {
                continue;
            }
            let v = value.get(f.name.clone());
            if self.schema.is_object(&f.base) && !matches!(v, Dynamic::Null) {
                nested.push((f, v));
            } else {
                shallow.insert(f.name.clone(), v);
            }
        }
        let child = Dynamic::Map(shallow);
        let child = if append { Dynamic::List(vec![child]) } else { child };
        parent.insert(def.name.clone(), child)?;

        let mut stored = parent.view()?.get(def.name.clone());
        if let Dynamic::List(list) = &mut stored {
            stored = list.pop().unwrap_or(Dynamic::Null);
        }
        let Some(uuid) = refs(stored).pop() else {
            return err(format!("failed to store '{}'", def.name));
        };
        let object = parent.select(uuid);
        for (f, v) in nested {
            self.write(&object, f, v)?;
        }
        Ok(())
    }

    fn append(&self, object: &DbObject, def: &FieldDef, item: Dynamic) -> Result<()> {
        match item {
            Dynamic::Map(map) => self.create(object, def, map, true),
            other => Ok(object.insert(def.name.clone(), Dynamic::List(vec![other]))?),
        }
    }

    /// Writes an already validated value into an empty field.
    fn write(&self, object: &DbObject, def: &FieldDef, value: Dynamic) -> Result<()> {
        match value {
            Dynamic::Map(map) => self.create(object, def, map, false),
            Dynamic::List(items) => {
                object.insert(def.name.clone(), Dynamic::List(vec![]))?;
                items.into_iter().try_for_each(|i| self.append(object, def, i))
            }
            other => Ok(object.insert(def.name.clone(), other)?),
        }
    }

    /// Deletes everything *below* an object (objective_db deletes are not recursive).
    fn purge(&self, object: &DbObject, type_name: &str) -> Result<()> {
        for f in &self.schema.objects[type_name] {
            if self.schema.is_object(&f.base) {
                self.clear(object, f)?;
            }
        }
        Ok(())
    }

    fn clear(&self, object: &DbObject, def: &FieldDef) -> Result<()> {
        if self.schema.is_object(&def.base) {
            for uuid in refs(object.view()?.get(def.name.clone())) {
                self.purge(&object.select(uuid), &def.base)?;
            }
        }
        Ok(object.delete_key(def.name.clone())?)
    }

    /// Finds an object by id, only following references the schema knows about.
    fn locate(&self, root: DbObject, id: &str) -> Result<Location> {
        let mut seen = HashSet::new();
        let mut stack = vec![Location { object: root, type_name: ROOT.to_string(), parent: None }];
        while let Some(found) = stack.pop() {
            if found.object.uuid == id {
                return Ok(found);
            }
            let mut stored = found.object.view()?;
            for f in &self.schema.objects[&found.type_name] {
                if self.schema.is_object(&f.base) {
                    for child in refs(stored.get(f.name.clone())) {
                        if seen.insert(child.clone()) {
                            stack.push(Location {
                                object: found.object.select(child),
                                type_name: f.base.clone(),
                                parent: Some((found.object.clone(), found.type_name.clone(), f.clone())),
                            });
                        }
                    }
                }
            }
        }
        err(format!("no object with id '{id}'"))
    }

    // ------------------------------------------------------------ mutations

    /// Resolves and validates one mutation without writing anything.
    fn prepare(&self, root: &DbObject, call: &q::Field<'a, String>) -> Result<Mutation> {
        let name = call.name.as_str();
        let allowed: &[&str] = match name {
            "set" | "push" => &["id", "field", "value"],
            "insertAt" => &["id", "field", "index", "value"],
            "unset" => &["id", "field"],
            "pop" => &["id", "field", "index"],
            "move" | "swap" => &["id", "field", "from", "to"],
            "delete" => &["id"],
            _ => return err(format!("unknown mutation '{name}'")),
        };
        let mut args = HashMap::new();
        for (key, v) in &call.arguments {
            if !allowed.contains(&key.as_str()) || args.insert(key.as_str(), self.value(v)?).is_some() {
                return err(format!("{name}: unexpected argument '{key}'"));
            }
        }
        let text = |key: &str| match args.get(key) {
            Some(Dynamic::String(v)) => Ok(v.clone()),
            // GraphQL allows an ID to be written as an integer.
            Some(Dynamic::Integer(v)) if key == "id" => Ok(v.to_string()),
            _ => err(format!("{name}: '{key}' must be a string")),
        };
        let index = |key: &str| match args.get(key) {
            Some(Dynamic::Integer(v)) if *v >= 0 => Ok(*v as usize),
            Some(Dynamic::UnsignedInteger(v)) => Ok(*v as usize),
            _ => err(format!("{name}: '{key}' must be a non-negative Int")),
        };
        let value = || match args.get("value") {
            Some(v) => Ok(v.clone()),
            None => err(format!("{name}: 'value' is missing")),
        };

        if name == "delete" {
            let id = text("id")?;
            let Some((object, type_name, def)) = self.locate(root.clone(), &id)?.parent else {
                return err("the entry object cannot be deleted");
            };
            if !def.list && def.required {
                return err(format!("'{}' is required", def.name));
            }
            return Ok(Mutation { object, type_name, def, op: Op::Delete(id) });
        }
        let Location { object, type_name, .. } = match args.get("id") {
            None | Some(Dynamic::Null) => self.locate(root.clone(), &root.uuid)?,
            Some(_) => self.locate(root.clone(), &text("id")?)?,
        };
        let def = self.schema.field(&type_name, &text("field")?)?.clone();
        if matches!(name, "push" | "insertAt" | "pop" | "move" | "swap") && !def.list {
            return err(format!("{name}: '{}' is not a list", def.name));
        }
        let op = match name {
            "set" => Op::Set(self.schema.input(&def, value()?)?),
            "push" => Op::Push(None, self.schema.input_item(&def, value()?)?),
            "insertAt" => Op::Push(Some(index("index")?), self.schema.input_item(&def, value()?)?),
            "unset" if def.required => return err(format!("'{}' is required", def.name)),
            "unset" => Op::Unset,
            "pop" => Op::Pop(index("index")?),
            "move" => Op::Move(index("from")?, index("to")?),
            _ => Op::Swap(index("from")?, index("to")?),
        };
        Ok(Mutation { object, type_name, def, op })
    }

    fn apply(&self, m: &Mutation) -> Result<()> {
        let Mutation { object, def, op, .. } = m;
        let key = def.name.clone();
        match op {
            Op::Set(value) => {
                self.clear(object, def)?;
                self.write(object, def, value.clone())?;
            }
            Op::Unset => self.clear(object, def)?,
            Op::Push(at, item) => {
                let len = list_of(object, &key)?.len();
                if at.is_some_and(|i| i > len) {
                    return err("index out of bounds");
                }
                self.append(object, def, item.clone())?;
                if let Some(i) = at {
                    object.move_item(key, len, *i)?;
                }
            }
            Op::Pop(i) => {
                let Some(item) = list_of(object, &key)?.into_iter().nth(*i) else {
                    return err("index out of bounds");
                };
                if self.schema.is_object(&def.base) {
                    for uuid in refs(item) {
                        self.purge(&object.select(uuid), &def.base)?;
                    }
                }
                object.pop(key, *i)?;
            }
            Op::Delete(id) => {
                // objective_db deletes only the object's own file, so purge its children first.
                self.purge(&object.select(id.clone()), &def.base)?;
                object.delete(key, id.clone())?;
            }
            Op::Move(from, to) => object.move_item(key, *from, *to)?,
            Op::Swap(from, to) => object.swap(key, *from, *to)?,
        }
        Ok(())
    }
}

enum Op {
    Set(Dynamic),
    Unset,
    Push(Option<usize>, Dynamic),
    Pop(usize),
    Delete(String),
    Move(usize, usize),
    Swap(usize, usize),
}

struct Location {
    object: DbObject,
    type_name: String,
    /// The object, type and field that reference this one (None for the entry).
    parent: Option<(DbObject, String, FieldDef)>,
}

struct Mutation {
    object: DbObject,
    type_name: String,
    def: FieldDef,
    op: Op,
}

// ---------------------------------------------------------------- engine

pub struct ObjectiveDbEngine {
    schema: String,
    db_path: String,
}

impl ObjectiveDbEngine {
    /// Fails early if the schema is invalid.
    pub fn new(schema: impl Into<String>, db_path: impl Into<String>) -> Result<Self> {
        let engine = ObjectiveDbEngine { schema: schema.into(), db_path: db_path.into() };
        Schema::parse(&engine.schema)?;
        Entry { db_path: engine.db_path.clone() }.init()?;
        Ok(engine)
    }

    /// Runs one query or mutation and returns the contents of `data`.
    pub fn execute(&self, source: &str, mut variables: Map) -> Result<Map> {
        let schema = Schema::parse(&self.schema)?;
        let document = q::parse_query::<String>(source)
            .map_err(|e| GraphQLError { message: format!("invalid query: {e}") })?;

        let mut request = Request { schema: &schema, fragments: HashMap::new(), variables: HashMap::new() };
        let mut operations = Vec::new();
        for definition in &document.definitions {
            match definition {
                q::Definition::Operation(op) => operations.push(op),
                q::Definition::Fragment(f) => {
                    if request.fragments.insert(f.name.as_str(), f).is_some() {
                        return err(format!("duplicate fragment '{}'", f.name));
                    }
                }
            }
        }
        let [operation] = operations.as_slice() else {
            return err("send exactly one operation per request");
        };
        use q::OperationDefinition as O;
        let (mutation, definitions, set) = match operation {
            O::SelectionSet(set) => (false, &[][..], set),
            O::Query(o) => (false, o.variable_definitions.as_slice(), &o.selection_set),
            O::Mutation(o) => (true, o.variable_definitions.as_slice(), &o.selection_set),
            O::Subscription(_) => return err("subscriptions are not supported"),
        };
        for d in definitions {
            let mut value = variables.get(d.name.clone());
            if let (Dynamic::Null, Some(default)) = (&value, &d.default_value) {
                value = request.value(default)?;
            }
            if matches!(value, Dynamic::Null) && matches!(d.var_type, q::Type::NonNullType(_)) {
                return err(format!("variable ${} is required", d.name));
            }
            request.variables.insert(d.name.clone(), value);
        }

        let root = Entry { db_path: self.db_path.clone() }.select();
        if !mutation {
            request.check(ROOT, &[set], 0)?;
            return request.read(&root, ROOT, &[set]);
        }

        let calls = request.collect("Mutation", &[set])?;
        // Validate every call before the first write.
        for call in calls.iter().filter(|c| c.field.name != "__typename") {
            let m = request.prepare(&root, call.field)?;
            if call.sets.iter().any(|s| !s.items.is_empty()) {
                request.check(&m.type_name, &call.sets, 0)?;
            }
        }
        let mut data = Map::new();
        for call in calls {
            if call.field.name == "__typename" {
                data.insert(call.key, Dynamic::String("Mutation".to_string()));
                continue;
            }
            // Prepared again: an earlier call may have removed the target.
            let m = request.prepare(&root, call.field)?;
            request.apply(&m)?;
            let result = if call.sets.iter().any(|s| !s.items.is_empty()) {
                Dynamic::Map(request.read(&m.object, &m.type_name, &call.sets)?)
            } else {
                Dynamic::Boolean(true)
            };
            data.insert(call.key, result);
        }
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCHEMA: &str = r#"
        enum Kind { OFFICE STUDIO }
        type Room { name: String! }
        type Facility { location: String!  kind: Kind  rooms: [Room!] }
        type Query { company_name: String  employees: Int  facilities: [Facility!]!  hq: Facility }
    "#;

    fn engine(name: &str) -> (ObjectiveDbEngine, String) {
        let path = std::env::temp_dir().join(format!("odb_gql_{name}_{}", std::process::id()));
        let path = path.to_string_lossy().replace('\\', "/");
        let _ = std::fs::remove_dir_all(&path);
        (ObjectiveDbEngine::new(SCHEMA, path.clone()).unwrap(), path)
    }

    fn files(path: &str) -> usize {
        std::fs::read_dir(path).unwrap().count()
    }

    fn run(e: &ObjectiveDbEngine, query: &str) -> Map {
        e.execute(query, Map::new()).unwrap()
    }

    fn list(map: &mut Map, key: &str) -> Vec<Map> {
        match map.get(key.to_string()) {
            Dynamic::List(l) => l
                .into_iter()
                .map(|v| match v {
                    Dynamic::Map(m) => m,
                    v => panic!("{v:?}"),
                })
                .collect(),
            v => panic!("{v:?}"),
        }
    }

    fn text(map: &mut Map, key: &str) -> String {
        match map.get(key.to_string()) {
            Dynamic::String(s) => s,
            v => panic!("{v:?}"),
        }
    }

    #[test]
    fn write_query_and_cascade_delete() {
        let (e, path) = engine("crud");
        run(&e, r#"mutation {
            set(field: "company_name", value: "Hypomanic Studios")
            push(field: "facilities", value: {location: "Aguadilla", kind: STUDIO, rooms: [{name: "A"}]})
        }"#);
        assert_eq!(files(&path), 3); // entry + facility + room

        let mut data = run(&e, "{ company_name facilities { ...F } } fragment F on Facility { id location rooms { name } }");
        assert_eq!(text(&mut data, "company_name"), "Hypomanic Studios");
        let mut facility = list(&mut data, "facilities").remove(0);
        assert_eq!(text(&mut facility, "location"), "Aguadilla");
        assert_eq!(text(&mut list(&mut facility, "rooms")[0], "name"), "A");

        // Change a nested object by uuid.
        let id = text(&mut facility, "id");
        run(&e, &format!(r#"mutation {{ push(id: "{id}", field: "rooms", value: {{name: "B"}}) }}"#));
        assert_eq!(files(&path), 4);

        run(&e, &format!(r#"mutation {{ delete(id: "{id}") }}"#));
        assert_eq!(files(&path), 1);
        let _ = std::fs::remove_dir_all(path);
    }

    #[test]
    fn invalid_requests_write_nothing() {
        let (e, path) = engine("invalid");
        for bad in [
            r#"mutation { set(field: "employees", value: "ten") }"#,
            r#"mutation { push(field: "facilities", value: {kind: OFFICE}) }"#,
            r#"mutation { push(field: "facilities", value: {location: "x", color: "red"}) }"#,
            r#"mutation { push(field: "facilities", value: {location: "x", kind: HOUSE}) }"#,
            r#"mutation { a: set(field: "employees", value: 1) b: set(field: "nope", value: 1) }"#,
            r#"mutation { set(field: "employees", value: 1) { nope } }"#,
        ] {
            assert!(e.execute(bad, Map::new()).is_err(), "{bad}");
        }
        assert!(matches!(run(&e, "{ employees }").get("employees".into()), Dynamic::Null));
        assert_eq!(files(&path), 1);
        let _ = std::fs::remove_dir_all(path);
    }

    #[test]
    fn variables_and_list_order() {
        let (e, path) = engine("vars");
        let mut facility = Map::new();
        facility.insert("location".into(), Dynamic::String("Ponce".into()));
        let mut variables = Map::new();
        variables.insert("f".into(), Dynamic::Map(facility));
        e.execute(r#"mutation($f: Facility!) { push(field: "facilities", value: $f) }"#, variables).unwrap();
        run(&e, r#"mutation { insertAt(field: "facilities", index: 0, value: {location: "Utuado"}) }"#);
        run(&e, r#"mutation { set(field: "hq", value: {location: "Old", rooms: [{name: "r"}]}) }"#);
        run(&e, r#"mutation { set(field: "hq", value: {location: "New"}) }"#);
        assert_eq!(files(&path), 4); // replaced hq leaves no orphans

        run(&e, r#"mutation { swap(field: "facilities", from: 0, to: 1) }"#);
        let mut data = run(&e, "{ facilities { location } }");
        assert_eq!(text(&mut list(&mut data, "facilities")[0], "location"), "Ponce");
        run(&e, r#"mutation { pop(field: "facilities", index: 0) unset(field: "hq") }"#);
        assert_eq!(files(&path), 2);
        let _ = std::fs::remove_dir_all(path);
    }

    #[test]
    fn reads_data_written_by_objective_db() {
        let (e, path) = engine("raw");
        let mut room = Map::new();
        room.insert("name".into(), Dynamic::String("Lab".into()));
        let mut hq = Map::new();
        hq.insert("location".into(), Dynamic::String("HQ".into()));
        hq.insert("rooms".into(), Dynamic::List(vec![Dynamic::Map(room)])); // stays inline
        let entry = Entry { db_path: path.clone() }.select();
        entry.insert("hq".into(), Dynamic::Map(hq)).unwrap();

        let mut data = run(&e, "{ hq { id location rooms { name } } }");
        let Dynamic::Map(mut hq) = data.get("hq".into()) else { panic!() };
        assert_eq!(text(&mut hq, "location"), "HQ");
        assert_eq!(text(&mut list(&mut hq, "rooms")[0], "name"), "Lab");
        let _ = std::fs::remove_dir_all(path);
    }

    #[test]
    fn rejects_unknown_keys_in_variables() {
        let (e, path) = engine("keys");
        let mut facility = Map::new();
        facility.insert("location".into(), Dynamic::String("x".into()));
        facility.insert("color".into(), Dynamic::String("red".into()));
        let mut variables = Map::new();
        variables.insert("f".into(), Dynamic::Map(facility));
        let result = e.execute(r#"mutation($f: Facility!) { push(field: "facilities", value: $f) }"#, variables);
        assert!(result.unwrap_err().message.contains("color"));
        let _ = std::fs::remove_dir_all(path);
    }

    #[test]
    fn delete_by_id_removes_every_descendant() {
        let (e, path) = engine("delete");
        run(&e, r#"mutation { set(field: "hq", value: {location: "x", rooms: [{name: "a"}, {name: "b"}]}) }"#);
        let mut data = run(&e, "{ hq { id rooms { id } } }");
        let Dynamic::Map(mut hq) = data.get("hq".into()) else { panic!() };
        let room = text(&mut list(&mut hq, "rooms")[0], "id");

        run(&e, &format!(r#"mutation {{ delete(id: "{room}") }}"#));
        assert_eq!(files(&path), 3);
        run(&e, &format!(r#"mutation {{ delete(id: "{}") }}"#, text(&mut hq, "id")));
        assert_eq!(files(&path), 1);

        assert!(e.execute(r#"mutation { delete(id: "entry") }"#, Map::new()).is_err());
        assert!(e.execute(r#"mutation { delete(id: "missing") }"#, Map::new()).is_err());
        let _ = std::fs::remove_dir_all(path);
    }
}