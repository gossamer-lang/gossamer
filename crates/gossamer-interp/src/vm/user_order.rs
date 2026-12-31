//! The `cmp` and `eq` a type declares, as an ordered container and a comparison
//! of values that hold the type reach them on the bytecode tier.
//!
//! A `BTreeMap` or `BTreeSet` whose key type writes its own `cmp` orders by
//! that body, the way the compiled tiers call the comparator the program
//! compiled for the key type. The container holds the comparator's name; the
//! VM running it is reachable here for the length of a run.

use std::cell::Cell;
use std::cmp::Ordering;

use gossamer_ast::{USER_COMPARATOR_PREFIX, USER_EQUALITY_PREFIX};

use super::Vm;
use crate::value::{AggShape, MapKey, RuntimeError, RuntimeResult, TypeTag, Value};

thread_local! {
    /// The VM a comparator call runs in. Null outside a run.
    static HOST: Cell<*const Vm> = const { Cell::new(std::ptr::null()) };

    /// The panic of a hand-written `cmp` or `eq`, held until the operation
    /// that called it is done.
    static PANIC: Cell<Option<RuntimeError>> = const { Cell::new(None) };
}

impl Vm {
    /// Runs `body` with this VM reachable as the host an ordered container
    /// calls a key type's own `cmp` through. Restores the previous host, so a
    /// nested run - a goroutine, a comptime fold - leaves the outer one
    /// standing.
    pub(crate) fn as_comparator_host<R>(&self, body: impl FnOnce() -> R) -> R {
        let previous = HOST.with(|slot| slot.replace(std::ptr::from_ref(self)));
        let out = body();
        HOST.with(|slot| slot.set(previous));
        out
    }

    /// The function under `prefix` for the type `name`, tagged `tag`, when the
    /// program declares one. Looked up once per type.
    fn user_function(&self, prefix: &'static str, name: &str, tag: u64) -> Option<&'static str> {
        if let Some(found) = self.user_comparators.borrow().get(&(prefix, tag)) {
            return *found;
        }
        // A type's function is named for the symbol its module path spells,
        // `module__Name`, whose last segment is the name a value carries at
        // run time.
        let leaf = name.rsplit("::").next().unwrap_or(name);
        let found = self
            .globals
            .keys()
            .filter(|global| global.starts_with(prefix))
            .find(|global| global[prefix.len()..].rsplit("__").next() == Some(leaf))
            .copied();
        self.user_comparators
            .borrow_mut()
            .insert((prefix, tag), found);
        found
    }

    /// Whether any type of the program writes a function under `prefix`.
    fn has_user_functions(&self, prefix: &'static str) -> bool {
        *self
            .user_function_kinds
            .borrow_mut()
            .entry(prefix)
            .or_insert_with(|| self.globals.keys().any(|global| global.starts_with(prefix)))
    }
}

/// Runs `body` on the host VM, or answers `None` outside a run.
fn with_host<R>(body: impl FnOnce(&Vm) -> R) -> Option<R> {
    let vm = HOST.with(Cell::get);
    if vm.is_null() {
        return None;
    }
    // SAFETY: the slot holds a borrow of a VM live for the whole of
    // `as_comparator_host`, which is the only window it is set in.
    Some(body(unsafe { &*vm }))
}

/// The comparator ordering `key`'s type, when that type declares one.
pub(crate) fn comparator_for(key: &MapKey) -> Option<&'static str> {
    let MapKey::Agg(agg) = key else {
        return None;
    };
    // An enum value carries its variant's name, so the type that declares the
    // variant is what names the comparator.
    let name = match agg.shape {
        AggShape::Struct(_) | AggShape::Variant => type_name(&agg.name),
        AggShape::Tuple | AggShape::Array => return None,
    };
    with_host(|vm| vm.user_function(USER_COMPARATOR_PREFIX, name, agg.name.id())).flatten()
}

/// Whether ordering `key` may reach a `cmp` the program writes for a value
/// the key holds.
pub(crate) fn may_hold_user_order(key: &MapKey) -> bool {
    matches!(key, MapKey::Agg(_))
        && with_host(|vm| vm.has_user_functions(USER_COMPARATOR_PREFIX)).unwrap_or(false)
}

/// The type a value tagged `tag` belongs to: an enum's variant names the enum.
fn type_name(tag: &TypeTag) -> &str {
    crate::value::variant_tag_owner(tag)
        .or_else(|| crate::builtins::variant_owner_of(tag.as_str()))
        .unwrap_or_else(|| tag.as_str())
}

/// Orders two values by their type's hand-written `cmp`, or returns `None` when
/// it writes none.
pub(crate) fn user_ordering(a: &Value, b: &Value) -> Option<Ordering> {
    if let (Value::NativeEnum(x), Value::NativeEnum(y)) = (a, b) {
        // A node compiled code built, in the form the program's function takes.
        return with_host(|vm| vm.has_user_functions(USER_COMPARATOR_PREFIX))
            .filter(|has| *has)
            .and_then(|_| {
                user_ordering(
                    &crate::value::native_enum_to_variant(x),
                    &crate::value::native_enum_to_variant(y),
                )
            });
    }
    let comparator = function_for(USER_COMPARATOR_PREFIX, a)?;
    order_values(comparator, a.clone(), b.clone())
}

/// Whether two values are equal by the `eq` their type writes, or `None` when
/// it writes none.
pub(crate) fn user_equality(a: &Value, b: &Value) -> Option<bool> {
    let equality = function_for(USER_EQUALITY_PREFIX, a)?;
    order_values(equality, a.clone(), b.clone()).map(Ordering::is_eq)
}

/// The function under `prefix` the type of `value` writes.
fn function_for(prefix: &'static str, value: &Value) -> Option<&'static str> {
    with_host(|vm| {
        if !vm.has_user_functions(prefix) {
            return None;
        }
        let tag = match value {
            Value::Struct(inner) => &inner.name,
            Value::Variant(inner) => &inner.name,
            _ => return None,
        };
        vm.user_function(prefix, type_name(tag), tag.id())
    })
    .flatten()
}

/// Orders two keys through `comparator`, or returns `None` when no VM hosts
/// the call.
pub(crate) fn order(comparator: &'static str, a: &MapKey, b: &MapKey) -> Option<Ordering> {
    order_values(comparator, a.to_value(), b.to_value())
}

/// Raises the panic a comparison left, if there is one: `__raise_comparison_panic()`,
/// which the compiler places after each operation that may compare values.
pub(crate) fn builtin_raise_comparison_panic(_: &[Value]) -> RuntimeResult<Value> {
    PANIC.take().map_or(Ok(Value::Unit), Err)
}

/// Orders two values through `comparator`. Once one has panicked, the values
/// left to compare count as equal, and no more of the program's code runs.
fn order_values(comparator: &'static str, a: Value, b: Value) -> Option<Ordering> {
    let earlier = PANIC.take();
    if earlier.is_some() {
        PANIC.set(earlier);
        return Some(Ordering::Equal);
    }
    with_host(|vm| {
        // The comparator runs inside the frame that reached this comparison,
        // so the chain above it stays intact for a fault raised in its body.
        let callee = vm.lookup_global(comparator)?;
        match vm.apply(callee, vec![a, b]) {
            Ok(Value::Int(n)) => Some(n.cmp(&0)),
            Ok(_) => None,
            Err(panic) => {
                PANIC.set(Some(panic));
                Some(Ordering::Equal)
            }
        }
    })
    .flatten()
}
