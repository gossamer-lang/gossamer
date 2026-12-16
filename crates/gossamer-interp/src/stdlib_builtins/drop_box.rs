//! The box a `Frozen<T>` value, and an `impl Drop` type's record, is shared
//! through, for the bytecode VM: the value behind a lock, shared by every copy
//! of the handle. The compiled tiers hold the same value in a counted node and
//! read its fields where they lie.
//!
//! A box that crosses into a JIT body gets that node too. A `Frozen` value
//! never changes, so its node is a copy built once and kept beside the value.
//! A drop type's record can change on either side, so from its first crossing
//! the node is the one record, which the VM reads and writes as well.
//!
//! A drop type's box carries the name of its drop glue. When the last copy of
//! the box goes, its record moves to a fresh box without one, and the glue is
//! queued to run over that box at the next cleanup point, as the compiled
//! tiers run it.

use std::sync::Arc;

use crate::builtins::BuiltinFnPub;
use crate::value::{RuntimeResult, Value};

/// The shared value: a `Frozen` value as it was given, or a drop type's record
/// as a tuple of its fields.
struct DropBox {
    value: parking_lot::Mutex<Value>,
    /// The record laid out as the compiled tiers hold it, once the box has
    /// crossed into a JIT body.
    native: parking_lot::Mutex<Option<NativeRecord>>,
    /// The function that runs the type's `drop` over the box, until it is
    /// queued.
    glue: parking_lot::Mutex<Option<String>>,
    /// The order the box was made in, which a collection that finds boxes in
    /// a dead cycle drops them in.
    stamp: u64,
}

/// Boxes made so far, the next one's [`DropBox::stamp`].
static STAMPS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Every live box of an `impl Drop` type and the handle made with it, for
/// `runtime::collect_cycles` to find the ones in dead cycles.
type LiveBox = (
    std::sync::Weak<DropBox>,
    std::sync::Weak<crate::value::StructInner>,
);
static LIVE: std::sync::LazyLock<parking_lot::Mutex<Vec<LiveBox>>> =
    std::sync::LazyLock::new(|| parking_lot::Mutex::new(Vec::new()));

/// A box's record as the compiled tiers lay it out.
struct NativeRecord {
    /// The counted node the record lies in; the box holds a share of it.
    node: i64,
    shape: Arc<crate::value::NativeStructShape>,
    /// Whether the node is the record itself, which both tiers read and write,
    /// rather than a copy of a value that never changes.
    shared: bool,
}

impl Drop for DropBox {
    fn drop(&mut self) {
        if let Some(glue) = self.glue.get_mut().take() {
            let native = self.native.get_mut().take();
            if let Some(record) = native.as_ref().filter(|record| record.shared)
                // SAFETY: the box holds a share of the node, so it is live.
                && unsafe { gossamer_runtime::c_abi::rc_strong_count(record.node as *mut u8) } > 1
            {
                hand_over(record, glue);
                // SAFETY: the box's own share of the node, given back once.
                unsafe { gossamer_runtime::c_abi::gos_rt_rc_release(record.node as *mut u8) };
                return;
            }
            let last = DropBox {
                value: parking_lot::Mutex::new(std::mem::replace(
                    self.value.get_mut(),
                    Value::Unit,
                )),
                native: parking_lot::Mutex::new(native),
                glue: parking_lot::Mutex::new(None),
                stamp: self.stamp,
            };
            crate::stdlib_builtins::guard::queue_drop(glue, box_value(last));
            return;
        }
        if let Some(record) = self.native.get_mut().take() {
            // SAFETY: the box's own share of the node, given back once.
            unsafe { gossamer_runtime::c_abi::gos_rt_rc_release(record.node as *mut u8) };
        }
    }
}

/// The drop glue of a node handed over by [`hand_over`], and the shape of
/// the record it holds.
type HandedOver = (String, Arc<crate::value::NativeStructShape>);

/// Each node a JIT body still held when the VM's last copy of its value went.
static HANDED_OVER: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<i64, HandedOver>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(std::collections::HashMap::new()));

/// Whether any value's `drop` has been left to compiled copies.
static HANDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Runs the compiled tier's cleanups queued on this thread, once a value's
/// `drop` has been left to compiled copies: a release in VM code can be the
/// last of such a node, and its glue waits in that queue.
pub(crate) fn run_handed_over() {
    if HANDED.load(std::sync::atomic::Ordering::Relaxed) {
        gossamer_runtime::c_abi::guard::gos_rt_runtime_run_cleanups();
    }
}

/// Leaves the `drop` of a value whose last VM copy went to the compiled copies
/// still holding its node: the node runs [`drop_handed_over`] when its last
/// share goes, which queues `glue` over a fresh box of the record.
fn hand_over(record: &NativeRecord, glue: String) {
    HANDED.store(true, std::sync::atomic::Ordering::Relaxed);
    HANDED_OVER
        .lock()
        .insert(record.node, (glue, Arc::clone(&record.shape)));
    let run = (drop_handed_over as unsafe extern "C-unwind" fn(*const u8)) as *const () as usize;
    // SAFETY: the box holds a share of the node, which nothing has armed: a
    // node a crossing builds carries no glue.
    unsafe {
        gossamer_runtime::c_abi::arm_drop_box(
            record.node as *mut u8,
            run,
            gossamer_runtime::c_abi::NO_DROP_STAMP,
        );
    }
}

/// The glue of a node handed over by [`hand_over`]: queues the value's own
/// glue over a box of the node, to run at this thread's next cleanup point.
unsafe extern "C-unwind" fn drop_handed_over(node: *const u8) {
    let Some((glue, shape)) = HANDED_OVER.lock().remove(&(node as i64)) else {
        return;
    };
    // SAFETY: the cleanup queue holds a share of the node while this runs;
    // the box takes one of its own.
    unsafe { gossamer_runtime::c_abi::gos_rt_rc_retain(node.cast_mut()) };
    let last = DropBox {
        value: parking_lot::Mutex::new(Value::Unit),
        native: parking_lot::Mutex::new(Some(NativeRecord {
            node: node as i64,
            shape,
            shared: true,
        })),
        glue: parking_lot::Mutex::new(None),
        stamp: u64::MAX,
    };
    crate::stdlib_builtins::guard::queue_drop(glue, box_value(last));
}

impl DropBox {
    /// The node and shape of a record both tiers share, if this box has one.
    fn shared_record(&self) -> Option<(i64, Arc<crate::value::NativeStructShape>)> {
        self.native
            .lock()
            .as_ref()
            .filter(|record| record.shared)
            .map(|record| (record.node, Arc::clone(&record.shape)))
    }
}

/// The node a `Frozen` value's record lies in, for a JIT body to read: built
/// the first time the box crosses and kept, since the value never changes.
/// `None` when the value does not fit the record's shape.
pub(crate) fn frozen_node(
    boxed: &Value,
    shape: u32,
    wrapped: bool,
    meta: &'static [i64],
) -> Option<i64> {
    record_node(boxed, shape, wrapped, meta, false)
}

/// The node a drop value's record lies in: from the box's first crossing it
/// is the one record, which the VM reads and writes too.
pub(crate) fn drop_node(boxed: &Value, shape: u32, meta: &'static [i64]) -> Option<i64> {
    record_node(boxed, shape, false, meta, true)
}

fn record_node(
    boxed: &Value,
    shape: u32,
    wrapped: bool,
    meta: &'static [i64],
    shared: bool,
) -> Option<i64> {
    let boxed = drop_box_of(boxed)?;
    let mut native = boxed.native.lock();
    if let Some(record) = native.as_mut() {
        if record.shape.index != shape {
            return None;
        }
        record.shared |= shared;
        return Some(record.node);
    }
    let shape = crate::value::native_struct_shape(shape)?;
    let value = boxed.value.lock().clone();
    let fields: Vec<Value> = if wrapped {
        vec![value]
    } else {
        match value {
            Value::Struct(inner) => inner.fields.iter().map(|(_, v)| v.clone()).collect(),
            Value::Tuple(items) => items.to_vec(),
            _ => return None,
        }
    };
    let node = crate::jit_call::build_record_node(&fields, &shape, meta)?;
    *native = Some(NativeRecord {
        node,
        shape,
        shared,
    });
    Some(node)
}

/// A drop type's record read from the node both tiers share, as the tuple of
/// its fields the VM holds it as.
fn shared_record_value(node: i64, shape: &crate::value::NativeStructShape) -> Value {
    Value::Tuple(Arc::new(
        (0..shape.fields.len())
            .map(|index| crate::jit_call::read_record_field(node, shape, index))
            .collect(),
    ))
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

/// The fields of the record behind a value of a type with `impl Drop`, in
/// declaration order, or `None` for any other value. A map or a set keys such
/// a value by these fields, as it keys any other struct.
pub(crate) fn drop_record_fields(value: &Value) -> Option<Vec<Value>> {
    let Value::Struct(inner) = value else {
        return None;
    };
    let mut fields = inner.fields.iter();
    let (Some((box_name, boxed)), None) = (fields.next(), fields.next()) else {
        return None;
    };
    let box_name: &str = box_name;
    if box_name != DROP_BOX_FIELD {
        return None;
    }
    let boxed = drop_box_of(boxed)?;
    let record = match boxed.shared_record() {
        Some((node, shape)) => shared_record_value(node, &shape),
        None => boxed.value.lock().clone(),
    };
    match record {
        Value::Tuple(items) => Some(items.to_vec()),
        other => Some(vec![other]),
    }
}

/// The one field a type with `impl Drop` is rewritten to hold (see
/// `gossamer_hir::drop_types`).
const DROP_BOX_FIELD: &str = "__box";

fn drop_box_of(value: &Value) -> Option<Arc<DropBox>> {
    crate::value::handle_state(value, BOX_NAME, BOX_FIELD)
}

/// A copy of the value the box `value` keeps, or `None` for any other value.
pub(crate) fn boxed_value(value: &Value) -> Option<Value> {
    let boxed = drop_box_of(value)?;
    Some(match boxed.shared_record() {
        Some((node, shape)) => shared_record_value(node, &shape),
        None => boxed.value.lock().clone(),
    })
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

/// `__gos_drop_box_new(record)` for a `Frozen` value, and
/// `__gos_drop_box_new(record, glue)` for an `impl Drop` type's record.
fn builtin_drop_box_new(args: &[Value]) -> RuntimeResult<Value> {
    let value = args.first().cloned().unwrap_or(Value::Unit);
    let glue = match args.get(1) {
        Some(Value::String(glue)) => Some(glue.as_str().to_string()),
        _ => None,
    };
    let has_glue = glue.is_some();
    let boxed = Arc::new(DropBox {
        value: parking_lot::Mutex::new(value),
        native: parking_lot::Mutex::new(None),
        glue: parking_lot::Mutex::new(glue),
        stamp: STAMPS.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
    });
    let weak_box = Arc::downgrade(&boxed);
    let handle = crate::value::state_handle(BOX_NAME, BOX_FIELD, boxed);
    if has_glue && let Value::Struct(inner) = &handle {
        LIVE.lock().push((weak_box, Arc::downgrade(inner)));
    }
    Ok(handle)
}

fn box_value(boxed: DropBox) -> Value {
    crate::value::state_handle(BOX_NAME, BOX_FIELD, Arc::new(boxed))
}

/// Finds the boxes of `impl Drop` types that only a dead cycle of such
/// boxes holds, and queues their `drop`s in the order they were made, as the
/// compiled tiers' collection does, followed by the step that takes the
/// cycles apart once every `drop` has run.
///
/// A value of such a type is a struct over its box's handle, and a copy of
/// the value shares that struct, so what holds a box is counted at both: a
/// box is held from outside its cycle when its handle has a holder besides
/// the values the boxes' records contain, or one of those values has a
/// holder besides the records. A held box keeps every box its record
/// reaches. A box a JIT body shares its record with, or one reached only
/// through a value this walk does not enter (a closure's captures, a
/// `Frozen` value), counts as held.
pub(crate) fn collect_cycles() {
    let (boxes, handles): (Vec<Arc<DropBox>>, Vec<Arc<crate::value::StructInner>>) = {
        let mut live = LIVE.lock();
        live.retain(|(weak, _)| weak.strong_count() > 0);
        live.iter()
            .filter_map(|(b, h)| Some((b.upgrade()?, h.upgrade()?)))
            .unzip()
    };
    if boxes.is_empty() {
        return;
    }
    let index: std::collections::HashMap<*const crate::value::StructInner, usize> = handles
        .iter()
        .enumerate()
        .map(|(i, h)| (Arc::as_ptr(h), i))
        .collect();
    // The values the records hold, each with how many record slots hold it
    // and the box it is over.
    let mut values: std::collections::HashMap<
        *const crate::value::StructInner,
        (Arc<crate::value::StructInner>, usize, usize),
    > = std::collections::HashMap::new();
    let mut edges: Vec<Vec<usize>> = vec![Vec::new(); boxes.len()];
    let mut held = vec![false; boxes.len()];
    for (i, b) in boxes.iter().enumerate() {
        if b.native.lock().is_some() {
            held[i] = true;
            continue;
        }
        let record = b.value.lock();
        values_reached(&record, &mut |value, handle| {
            if let Some(&j) = index.get(&handle) {
                edges[i].push(j);
                values
                    .entry(Arc::as_ptr(value))
                    .or_insert_with(|| (Arc::clone(value), 0, j))
                    .1 += 1;
            }
        });
    }
    let mut wrapped = vec![0usize; boxes.len()];
    for (value, slots, j) in values.values() {
        wrapped[*j] += 1;
        // The map's own share of the value is the one beyond its holders.
        if Arc::strong_count(value) - 1 > *slots {
            held[*j] = true;
        }
    }
    // The walk's own share of each box and handle is the one beyond what
    // holds it; a box with a second handle is held through that one.
    for i in 0..boxes.len() {
        if Arc::strong_count(&boxes[i]) > 2 || Arc::strong_count(&handles[i]) - 1 > wrapped[i] {
            held[i] = true;
        }
    }
    drop(values);
    drop(handles);
    let mut pending: Vec<usize> = (0..boxes.len()).filter(|&i| held[i]).collect();
    while let Some(i) = pending.pop() {
        for &j in &edges[i] {
            if !held[j] {
                held[j] = true;
                pending.push(j);
            }
        }
    }
    let mut dead: Vec<Arc<DropBox>> = boxes
        .into_iter()
        .enumerate()
        .filter(|(i, _)| !held[*i])
        .map(|(_, b)| b)
        .collect();
    if dead.is_empty() {
        return;
    }
    dead.sort_by_key(|b| b.stamp);
    for b in &dead {
        if let Some(glue) = b.glue.lock().take() {
            let shared = crate::value::state_handle(BOX_NAME, BOX_FIELD, Arc::clone(b));
            crate::stdlib_builtins::guard::queue_drop(glue, shared);
        }
    }
    crate::stdlib_builtins::guard::queue_after_drops(Box::new(move || {
        for b in dead {
            let record = std::mem::replace(&mut *b.value.lock(), Value::Unit);
            drop(record);
        }
    }));
}

/// Calls `found` with each value over a box `value` holds, and the handle of
/// its box, through tuples, sequences, enum payloads, struct fields, maps,
/// and cells; a value found is not entered, since its box's record is walked
/// on its own.
fn values_reached(
    value: &Value,
    found: &mut dyn FnMut(&Arc<crate::value::StructInner>, *const crate::value::StructInner),
) {
    match value {
        Value::Struct(inner) => {
            for (_, field) in inner.fields.iter() {
                if let Value::Struct(handle) = field
                    && handle.name == BOX_NAME
                {
                    found(inner, Arc::as_ptr(handle));
                    return;
                }
            }
            for (_, field) in inner.fields.iter() {
                values_reached(field, found);
            }
        }
        Value::Tuple(items) | Value::Array(items) => {
            for item in items.iter() {
                values_reached(item, found);
            }
        }
        Value::Variant(inner) => {
            for field in &inner.fields {
                values_reached(field, found);
            }
        }
        Value::Map(map) => {
            for item in map.lock().values() {
                values_reached(item, found);
            }
        }
        Value::MutCell(cell) => values_reached(&cell.lock(), found),
        _ => {}
    }
}

/// The value at the path the arguments after the box name, as pairs of a
/// position and a name; the whole value for an empty path.
fn builtin_drop_read(args: &[Value]) -> RuntimeResult<Value> {
    let Some(mut current) = args.first().and_then(boxed_value) else {
        return Ok(Value::Unit);
    };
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
    if let Some((node, shape)) = boxed.shared_record() {
        // The node keeps the field until the write gives a new one back.
        return Ok(if index < shape.fields.len() {
            crate::jit_call::read_record_field(node, &shape, index)
        } else {
            Value::Unit
        });
    }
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
        if let Some((node, shape)) = boxed.shared_record() {
            if index < shape.fields.len()
                && !crate::jit_call::write_record_field(node, &shape, index, value)
            {
                return Err(crate::value::RuntimeError::Type(format!(
                    "a {} field takes no such value",
                    shape.struct_name
                )));
            }
            return Ok(Value::Unit);
        }
        let mut record = boxed.value.lock();
        if let Value::Tuple(items) = &mut *record
            && let Some(field) = Arc::make_mut(items).get_mut(index)
        {
            *field = value.clone();
        }
    }
    Ok(Value::Unit)
}
