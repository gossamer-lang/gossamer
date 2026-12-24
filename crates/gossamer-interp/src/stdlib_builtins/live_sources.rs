use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::{Arc, Weak};

use smallvec::SmallVec;

use crate::value::{FloatArrayInner, PackedBytes, Value, VariantInner};

/// A sequence place some iterator walks, named the same however often a
/// write replaces the place's buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct SourceId(u64);

/// What an iterator over a place needs to know of the writes that reached the
/// place since the iterator was made.
struct LiveSource {
    /// Iterators that walk the place.
    borrowers: usize,
    /// Raised by every write that changes how many elements there are.
    generation: u64,
    /// Elements written since, by position.
    replaced: HashMap<usize, Value>,
    /// The buffer the place holds now.
    buffer: Buffer,
}

/// Names the buffer of a sequence. The weak handle keeps the address from
/// naming another sequence once the place gives the buffer up.
struct Buffer {
    address: usize,
    _handle: BufferHandle,
}

#[expect(
    dead_code,
    reason = "a handle is held for the address it reserves, never read"
)]
enum BufferHandle {
    Values(Weak<Vec<Value>>),
    Floats(Weak<FloatArrayInner>),
    Ints(Weak<Vec<i64>>),
    Packed(Weak<PackedBytes>),
    Inline(Weak<SmallVec<[u8; 1024]>>),
    Bytes(Weak<Vec<u8>>),
    F64s(Weak<Vec<f64>>),
    Chars(Weak<Vec<char>>),
    Bools(Weak<Vec<bool>>),
}

#[derive(Default)]
struct LiveSources {
    next: u64,
    by_id: HashMap<SourceId, LiveSource>,
    by_address: HashMap<usize, SourceId>,
}

thread_local! {
    /// How many sources are live, read before every sequence write.
    static LIVE: Cell<usize> = const { Cell::new(0) };
    static SOURCES: RefCell<LiveSources> = RefCell::new(LiveSources::default());
}

/// Whether any iterator walks a place that can still be written.
#[inline]
pub(crate) fn any_live_source() -> bool {
    LIVE.with(|live| live.get() != 0)
}

fn address(value: &Value) -> Option<usize> {
    Some(match value {
        Value::Array(items) => Arc::as_ptr(items) as usize,
        Value::FloatArray(items) => Arc::as_ptr(items) as usize,
        Value::IntArray(items) => Arc::as_ptr(items) as usize,
        Value::ByteArray(items) => Arc::as_ptr(items) as usize,
        Value::InlineByteArray(items) => Arc::as_ptr(items) as usize,
        Value::ByteVec(items) => Arc::as_ptr(items) as usize,
        Value::FloatVec(items) => Arc::as_ptr(items) as usize,
        Value::CharVec(items) => Arc::as_ptr(items) as usize,
        Value::BoolVec(items) => Arc::as_ptr(items) as usize,
        _ => return None,
    })
}

fn buffer(value: &Value) -> Option<Buffer> {
    let handle = match value {
        Value::Array(items) => BufferHandle::Values(Arc::downgrade(items)),
        Value::FloatArray(items) => BufferHandle::Floats(Arc::downgrade(items)),
        Value::IntArray(items) => BufferHandle::Ints(Arc::downgrade(items)),
        Value::ByteArray(items) => BufferHandle::Packed(Arc::downgrade(items)),
        Value::InlineByteArray(items) => BufferHandle::Inline(Arc::downgrade(items)),
        Value::ByteVec(items) => BufferHandle::Bytes(Arc::downgrade(items)),
        Value::FloatVec(items) => BufferHandle::F64s(Arc::downgrade(items)),
        Value::CharVec(items) => BufferHandle::Chars(Arc::downgrade(items)),
        Value::BoolVec(items) => BufferHandle::Bools(Arc::downgrade(items)),
        _ => return None,
    };
    Some(Buffer {
        address: address(value)?,
        _handle: handle,
    })
}

/// The same elements in a buffer nothing else holds.
fn own_buffer(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(Arc::new(items.as_ref().clone())),
        Value::FloatArray(items) => Value::FloatArray(Arc::new(items.as_ref().clone())),
        Value::IntArray(items) => Value::IntArray(Arc::new(items.as_ref().clone())),
        Value::ByteArray(items) => Value::ByteArray(Arc::new(items.as_ref().clone())),
        Value::InlineByteArray(items) => Value::InlineByteArray(Arc::new(items.as_ref().clone())),
        Value::ByteVec(items) => Value::ByteVec(Arc::new(items.as_ref().clone())),
        Value::FloatVec(items) => Value::FloatVec(Arc::new(items.as_ref().clone())),
        Value::CharVec(items) => Value::CharVec(Arc::new(items.as_ref().clone())),
        Value::BoolVec(items) => Value::BoolVec(Arc::new(items.as_ref().clone())),
        other => other.clone(),
    }
}

/// The live source whose place holds `value`, if an iterator walks it.
#[inline]
pub(crate) fn live_source(value: &Value) -> Option<LiveWrite> {
    if any_live_source() {
        source_of(value).map(LiveWrite)
    } else {
        None
    }
}

#[cold]
fn source_of(value: &Value) -> Option<SourceId> {
    let address = address(value)?;
    SOURCES.with(|sources| sources.borrow().by_address.get(&address).copied())
}

/// A write to a place an iterator walks: looked up before the write, which
/// may replace the buffer that names the place, and told of its outcome after.
#[derive(Clone, Copy)]
pub(crate) struct LiveWrite(SourceId);

impl LiveWrite {
    /// `place` has a new element at `index`.
    pub(crate) fn element(self, place: &Value, index: i64) {
        let Ok(index) = usize::try_from(index) else {
            return;
        };
        if let Ok(value) = crate::vm::index_get(place, &Value::Int(index as i64)) {
            self.update(place, |source| {
                source.replaced.insert(index, value);
            });
        }
    }

    /// Any element of `place` may have changed, and their number has not.
    pub(crate) fn elements(self, place: &Value) {
        let values = super::collect_array(place);
        self.update(place, |source| {
            source.replaced = values.into_iter().enumerate().collect();
        });
    }

    /// The place gains or loses elements.
    fn length(self) {
        SOURCES.with(|sources| {
            if let Some(source) = sources.borrow_mut().by_id.get_mut(&self.0) {
                source.generation = source.generation.wrapping_add(1);
            }
        });
    }

    fn update(self, place: &Value, change: impl FnOnce(&mut LiveSource)) {
        let Some(buffer) = buffer(place) else {
            return;
        };
        SOURCES.with(|sources| {
            let mut sources = sources.borrow_mut();
            let LiveSources {
                by_id, by_address, ..
            } = &mut *sources;
            let Some(source) = by_id.get_mut(&self.0) else {
                return;
            };
            change(source);
            by_address.remove(&source.buffer.address);
            by_address.insert(buffer.address, self.0);
            source.buffer = buffer;
        });
    }
}

/// Records that `place` is about to gain or lose elements, which stops every
/// iterator that walks it.
#[inline]
pub(crate) fn note_length_change(place: &Value) {
    if let Some(live) = live_source(place) {
        live.length();
    }
}

/// Records that a method answered `new` as what the place holding `old`
/// holds next, with another number of elements when `resized`.
pub(crate) fn note_rewrite(old: &Value, new: &Value, resized: bool) {
    if let Some(live) = live_source(old) {
        if resized {
            live.length();
        } else {
            live.elements(new);
        }
    }
}

/// Names `place` as what one more iterator walks, giving it a buffer of its
/// own first: any other value that holds the same buffer may be written too,
/// and that write must not be taken for a write to this place.
pub(super) fn walk(place: &mut Value) -> Option<(SourceId, u64)> {
    if let Some(LiveWrite(id)) = live_source(place) {
        return retain(id).map(|generation| (id, generation));
    }
    *place = own_buffer(place);
    let buffer = buffer(place)?;
    let id = SOURCES.with(|sources| {
        let mut sources = sources.borrow_mut();
        sources.next += 1;
        let id = SourceId(sources.next);
        sources.by_address.insert(buffer.address, id);
        sources.by_id.insert(
            id,
            LiveSource {
                borrowers: 1,
                generation: 0,
                replaced: HashMap::new(),
                buffer,
            },
        );
        id
    });
    LIVE.with(|live| live.set(live.get() + 1));
    Some((id, 0))
}

/// Counts one more iterator over `id`, answering the source's generation.
pub(super) fn retain(id: SourceId) -> Option<u64> {
    SOURCES.with(|sources| {
        let mut sources = sources.borrow_mut();
        let source = sources.by_id.get_mut(&id)?;
        source.borrowers += 1;
        Some(source.generation)
    })
}

/// Counts one iterator over `id` less; the last one ends the tracking.
pub(super) fn release(id: SourceId) {
    let ended = SOURCES.with(|sources| {
        let mut sources = sources.borrow_mut();
        let source = sources.by_id.get_mut(&id)?;
        source.borrowers -= 1;
        if source.borrowers > 0 {
            return None;
        }
        let source = sources.by_id.remove(&id)?;
        sources.by_address.remove(&source.buffer.address);
        Some(source)
    });
    // The elements it kept may run program code as they go, so they are
    // dropped with the table free.
    if ended.is_some() {
        LIVE.with(|live| live.set(live.get().saturating_sub(1)));
    }
}

/// Whether the source changed its length after `generation` was read.
pub(super) fn resized_since(id: SourceId, generation: u64) -> bool {
    SOURCES.with(|sources| {
        sources
            .borrow()
            .by_id
            .get(&id)
            .is_some_and(|source| source.generation != generation)
    })
}

/// The element a write put at `index` since the walk began.
pub(super) fn replaced(id: SourceId, index: usize) -> Option<Value> {
    SOURCES.with(|sources| {
        let sources = sources.borrow();
        sources.by_id.get(&id)?.replaced.get(&index).cloned()
    })
}

/// Forgets every source, between two programs of one process.
pub(super) fn reset() {
    LIVE.with(|live| live.set(0));
    let old = SOURCES.with(|sources| std::mem::take(&mut *sources.borrow_mut()));
    drop(old);
}

/// `value` with buffers of its own in place of those an iterator's source
/// holds: a copy that is written later is then not taken for the source.
pub(crate) fn detached(value: Value) -> Value {
    if !any_live_source() {
        return value;
    }
    let value = if source_of(&value).is_some() {
        own_buffer(&value)
    } else {
        value
    };
    match value {
        Value::Array(items) if items.iter().any(holds_source) => {
            Value::Array(Arc::new(items.iter().cloned().map(detached).collect()))
        }
        Value::Tuple(items) if items.iter().any(holds_source) => {
            Value::Tuple(Arc::new(items.iter().cloned().map(detached).collect()))
        }
        Value::Struct(mut inner) if inner.fields.iter().any(|(_, v)| holds_source(v)) => {
            for (_, field) in Arc::make_mut(&mut inner).fields.iter_mut() {
                *field = detached(std::mem::replace(field, Value::Void));
            }
            Value::Struct(inner)
        }
        Value::Variant(inner) if inner.fields.iter().any(holds_source) => {
            Value::Variant(Arc::new(VariantInner {
                name: inner.name.clone(),
                fields: inner.fields.iter().cloned().map(detached).collect(),
            }))
        }
        other => other,
    }
}

fn holds_source(value: &Value) -> bool {
    if source_of(value).is_some() {
        return true;
    }
    match value {
        Value::Array(items) | Value::Tuple(items) => items.iter().any(holds_source),
        Value::Struct(inner) => inner.fields.iter().any(|(_, v)| holds_source(v)),
        Value::Variant(inner) => inner.fields.iter().any(holds_source),
        _ => false,
    }
}
