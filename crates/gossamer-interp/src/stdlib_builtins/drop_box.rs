//! The box a `Frozen<T>` value, and an `impl Drop` type's record, is shared
//! through, for the bytecode VM: the value behind a lock, shared by every copy
//! of the handle. The compiled tiers hold the same value in a counted node and
//! read its fields where they lie.

use std::sync::Arc;

use crate::builtins::BuiltinFnPub;
use crate::value::{RuntimeResult, Value};

/// The shared value: a `Frozen` value as it was given, or a drop type's record
/// as a tuple of its fields.
struct DropBox {
    value: parking_lot::Mutex<Value>,
}

const BOX_NAME: &str = "__DropBox";
const BOX_FIELD: &str = "__value";

pub(crate) fn install_drop_box(globals: &mut Vec<(&'static str, Value)>) {
    let plain: &[(&str, BuiltinFnPub)] = &[
        ("__gos_drop_box_new", builtin_drop_box_new),
        ("__gos_drop_get", builtin_drop_read),
        ("__gos_drop_peek", builtin_drop_read),
        ("__gos_drop_take", builtin_drop_take),
        ("__gos_drop_set", builtin_drop_set),
    ];
    for (name, call) in plain {
        globals.push((*name, crate::builtins::builtin_pub(name, *call)));
    }
}

fn drop_box_of(value: &Value) -> Option<Arc<DropBox>> {
    crate::value::handle_state(value, BOX_NAME, BOX_FIELD)
}

/// The integer argument at `at`, as a position.
fn position(args: &[Value], at: usize) -> Option<usize> {
    match args.get(at) {
        Some(Value::Int(n)) => usize::try_from(*n).ok(),
        _ => None,
    }
}

/// The value one path step below `value`: a struct field by its name, a tuple
/// element by its position.
fn step_into(value: &Value, position: usize, name: &str) -> Option<Value> {
    match value {
        Value::Struct(inner) if !name.is_empty() => inner
            .fields
            .iter()
            .find(|entry| {
                let field: &str = entry.0;
                field == name
            })
            .map(|(_, v)| v.clone()),
        Value::Struct(inner) => inner.fields.get(position).map(|(_, v)| v.clone()),
        Value::Tuple(items) => items.get(position).cloned(),
        _ => None,
    }
}

fn builtin_drop_box_new(args: &[Value]) -> RuntimeResult<Value> {
    let value = args.first().cloned().unwrap_or(Value::Unit);
    Ok(crate::value::state_handle(
        BOX_NAME,
        BOX_FIELD,
        Arc::new(DropBox {
            value: parking_lot::Mutex::new(value),
        }),
    ))
}

/// The value at the path the arguments after the box name, as pairs of a
/// position and a name; the whole value for an empty path.
fn builtin_drop_read(args: &[Value]) -> RuntimeResult<Value> {
    let Some(boxed) = args.first().and_then(drop_box_of) else {
        return Ok(Value::Unit);
    };
    let mut current = boxed.value.lock().clone();
    for step in args[1..].chunks(2) {
        let (Some(Value::Int(at)), Some(Value::String(name))) = (step.first(), step.get(1)) else {
            return Ok(Value::Unit);
        };
        let Some(next) = usize::try_from(*at)
            .ok()
            .and_then(|at| step_into(&current, at, name.as_str()))
        else {
            return Ok(Value::Unit);
        };
        current = next;
    }
    Ok(current)
}

/// The field taken out of a drop type's record for a write, which gives it
/// back through `__gos_drop_set`; holding it alone lets the write change it in
/// place.
fn builtin_drop_take(args: &[Value]) -> RuntimeResult<Value> {
    let (Some(boxed), Some(index)) = (args.first().and_then(drop_box_of), position(args, 1)) else {
        return Ok(Value::Unit);
    };
    let mut record = boxed.value.lock();
    let Value::Tuple(items) = &mut *record else {
        return Ok(Value::Unit);
    };
    Ok(Arc::make_mut(items)
        .get_mut(index)
        .map(|field| std::mem::replace(field, Value::Unit))
        .unwrap_or(Value::Unit))
}

fn builtin_drop_set(args: &[Value]) -> RuntimeResult<Value> {
    if let (Some(boxed), Some(index), Some(value)) = (
        args.first().and_then(drop_box_of),
        position(args, 1),
        args.get(2),
    ) {
        let mut record = boxed.value.lock();
        if let Value::Tuple(items) = &mut *record
            && let Some(field) = Arc::make_mut(items).get_mut(index)
        {
            *field = value.clone();
        }
    }
    Ok(Value::Unit)
}
