//! Lazy adapters that serve every element class through one entry: the class a
//! handle carries says how its elements reach a callback, and the class the
//! compiler names says what the result streams.

use super::*;

/// A callback over one element. A float element travels in an SSE register,
/// every other in an integer register.
enum ElemFn<R> {
    Word(unsafe extern "C-unwind" fn(env: *const u8, x: i64) -> R),
    Float(unsafe extern "C-unwind" fn(env: *const u8, x: f64) -> R),
}

/// A callback, its environment, and the class of the elements it takes.
struct ElemCall<R> {
    f: ElemFn<R>,
    env: EnvShare,
    class: u8,
}

impl<R> ElemCall<R> {
    /// The callback `env` names, or `None` when it names none.
    ///
    /// # Safety
    /// `env` is null or a live closure environment whose entry takes an
    /// element of `class` and answers an `R`.
    unsafe fn new(env: *const u8, class: u8) -> Option<Self> {
        let f = if class == lazy_elem_class::FLOAT {
            // SAFETY: the entry takes an element of `class` (caller).
            ElemFn::Float(unsafe { lazy_callback(env) }?)
        } else {
            // SAFETY: as above.
            ElemFn::Word(unsafe { lazy_callback(env) }?)
        };
        // SAFETY: `env` is live (caller) and non-null, since it names an entry.
        let env = unsafe { EnvShare::new(env) };
        Some(Self { f, env, class })
    }

    /// Calls the callback on `x`, which it reads without taking.
    fn call(&self, x: i64) -> R {
        // SAFETY: `f` is the entry of the environment `env` keeps live, and `x`
        // is an element of the class it takes.
        unsafe {
            match self.f {
                ElemFn::Word(f) => f(self.env.ptr(), x),
                ElemFn::Float(f) => f(self.env.ptr(), f64::from_bits(x as u64)),
            }
        }
    }

    /// Calls the callback on `x` and gives the element back.
    fn call_and_release(&self, x: i64) -> R {
        let answer = self.call(x);
        // SAFETY: a pulled element carries a share of the class it was tagged with.
        unsafe { release_pulled(self.class, x) };
        answer
    }
}

/// The tag of a stream of `class` elements `elem_bytes` wide.
fn stream_tag(class: u8, elem_bytes: i64) -> LazyElemTag {
    if class != lazy_elem_class::AGGR_COUNTED {
        return LazyElemTag::scalar(class);
    }
    let elem_bytes = mapped_stride(elem_bytes);
    LazyElemTag {
        class,
        elem_bytes,
        // An aggregate one word wide is still addressed, which only its kind
        // tells a rebuilt vec; a wider one is inline by its width.
        elem_kind: if elem_bytes <= 8 {
            crate::c_abi::vec::vec_elem_kind::AGGR_FLAT
        } else {
            crate::c_abi::vec::vec_elem_kind::PRIMITIVE
        },
        source: 0,
    }
}

/// The class compiled code named for a stream it builds: any class whose
/// elements the puller may keep.
fn stream_class(word: i64) -> u8 {
    match u8::try_from(word) {
        Ok(class) if class != lazy_elem_class::AGGR && class <= lazy_elem_class::JSON => class,
        _ => crate::c_abi::panic::panic_text("lazy iterator: unknown element class"),
    }
}

/// Lazy `filter_map(f)` whose callback answers an `Option` of an element of
/// `class`, `elem_bytes` wide.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_filter_map(
    env: *const u8,
    iter: *mut GosLazyIterI64,
    class: i64,
    elem_bytes: i64,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        let out = stream_tag(stream_class(class), elem_bytes);
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (upstream, tag) = unsafe { take_lazy_tagged(iter) };
        // SAFETY: `env` is this shim's closure environment over `iter`'s elements (C-ABI contract).
        let Some(call) = (unsafe { ElemCall::<i128>::new(env, tag.class) }) else {
            return lazy_tagged(out, std::iter::empty());
        };
        lazy_tagged(
            out,
            upstream.filter_map(move |x| {
                let answer = call.call_and_release(x);
                (crate::c_abi::result::gos_rt_result_disc(answer) == 0)
                    .then(|| crate::c_abi::result::gos_rt_result_payload(answer))
            }),
        )
    })
}

/// `take_while(p)` or, with `skip`, `skip_while(p)`.
struct WhileElems {
    upstream: Box<dyn Iterator<Item = i64>>,
    call: ElemCall<bool>,
    skip: bool,
    /// Whether the predicate has answered false.
    settled: bool,
}

impl Iterator for WhileElems {
    type Item = i64;

    fn next(&mut self) -> Option<i64> {
        if self.settled {
            return if self.skip {
                self.upstream.next()
            } else {
                None
            };
        }
        loop {
            let x = self.upstream.next()?;
            let holds = self.call.call(x);
            self.settled = !holds;
            if holds != self.skip {
                return Some(x);
            }
            // SAFETY: the element is dropped here, with the share it was pulled with.
            unsafe { release_pulled(self.call.class, x) };
            if !self.skip {
                return None;
            }
        }
    }
}

/// Builds the stream of [`gos_rt_lazy_iter_take_while`] and
/// [`gos_rt_lazy_iter_skip_while`].
///
/// # Safety
/// `iter` is a lazy handle whose share this call consumes, and `env` a closure
/// environment over its elements.
unsafe fn lazy_while(env: *const u8, iter: *mut GosLazyIterI64, skip: bool) -> *mut GosLazyIterI64 {
    // SAFETY: forwarded from the caller.
    let (upstream, tag) = unsafe { take_lazy_tagged(iter) };
    // SAFETY: forwarded from the caller.
    let Some(call) = (unsafe { ElemCall::new(env, tag.class) }) else {
        return lazy_tagged(tag, std::iter::empty());
    };
    lazy_tagged(
        tag,
        WhileElems {
            upstream,
            call,
            skip,
            settled: false,
        },
    )
}

/// Lazy `take_while(p)`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_take_while(
    env: *const u8,
    iter: *mut GosLazyIterI64,
) -> *mut GosLazyIterI64 {
    // SAFETY: this shim's arguments meet the contract (C-ABI contract).
    ffi_entry_passthrough!({ unsafe { lazy_while(env, iter, false) } })
}

/// Lazy `skip_while(p)`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_skip_while(
    env: *const u8,
    iter: *mut GosLazyIterI64,
) -> *mut GosLazyIterI64 {
    // SAFETY: this shim's arguments meet the contract (C-ABI contract).
    ffi_entry_passthrough!({ unsafe { lazy_while(env, iter, true) } })
}

/// The index of the first element `p` accepts, as an `Option<i64>`. Pulls no
/// element after it.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_position(
    env: *const u8,
    iter: *mut GosLazyIterI64,
) -> i128 {
    ffi_entry_passthrough!({
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (mut upstream, tag) = unsafe { take_lazy_read_any(iter) };
        // SAFETY: `env` is this shim's closure environment over `iter`'s elements (C-ABI contract).
        let Some(call) = (unsafe { ElemCall::<bool>::new(env, tag.class) }) else {
            return gos_rt_result_new(1, 0);
        };
        match upstream.position(|x| call.call_and_release(x)) {
            Some(at) => gos_rt_result_new(0, i64::try_from(at).unwrap_or(i64::MAX)),
            None => gos_rt_result_new(1, 0),
        }
    })
}

/// Calls `f` on each element as it is pulled.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_for_each(
    env: *const u8,
    iter: *mut GosLazyIterI64,
) {
    ffi_entry_passthrough!({
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (upstream, tag) = unsafe { take_lazy_read_any(iter) };
        // SAFETY: `env` is this shim's closure environment over `iter`'s elements (C-ABI contract).
        let Some(call) = (unsafe { ElemCall::<()>::new(env, tag.class) }) else {
            return;
        };
        upstream.for_each(|x| call.call_and_release(x));
    });
}

/// [`take_lazy_read`] for a stream of any class, floats included.
///
/// # Safety
/// As [`take_lazy_tagged`].
unsafe fn take_lazy_read_any(
    iter: *mut GosLazyIterI64,
) -> (Box<dyn Iterator<Item = i64>>, LazyElemTag) {
    // SAFETY: a non-null handle is live (caller).
    let float =
        unsafe { iter.as_ref() }.is_some_and(|state| state.tag.class == lazy_elem_class::FLOAT);
    // SAFETY: forwarded from the caller.
    unsafe {
        if float {
            take_lazy_tagged(iter)
        } else {
            take_lazy_read(iter)
        }
    }
}

/// One side of a pair: the class of its elements, and the bytes an element
/// wider than a word spans.
#[derive(Clone, Copy)]
struct PairSide {
    class: u8,
    addressed: bool,
    bytes: usize,
}

impl PairSide {
    fn new(tag: LazyElemTag) -> Self {
        let addressed = matches!(
            tag.class,
            lazy_elem_class::AGGR | lazy_elem_class::AGGR_COUNTED
        );
        Self {
            class: tag.class,
            addressed,
            bytes: if addressed {
                (tag.elem_bytes as usize).div_ceil(8) * 8
            } else {
                8
            },
        }
    }

    /// Moves the pulled element `x`, with the shares it carries, to byte `at`
    /// of `pair`.
    fn store(self, x: i64, pair: &mut [u8], at: usize) {
        let slot = &mut pair[at..at + self.bytes];
        if !self.addressed {
            slot.copy_from_slice(&x.to_le_bytes());
            return;
        }
        let addr: *const u8 = std::ptr::with_exposed_provenance(x as usize);
        // SAFETY: an element wider than a word spans `bytes` readable bytes, apart from `slot`.
        unsafe { std::ptr::copy_nonoverlapping(addr, slot.as_mut_ptr(), self.bytes) };
        if self.class == lazy_elem_class::AGGR_COUNTED {
            // SAFETY: `x` is a counted blob this pull owns, whose words moved into the pair.
            unsafe { crate::c_abi::rc::release_blob_moved(addr.cast_mut()) };
        }
    }
}

/// Lazy `zip` of any two streams: each pair is a counted blob of `bytes`, the
/// left element first and the right one at byte `second_at`.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_zip_aggr(
    left: *mut GosLazyIterI64,
    right: *mut GosLazyIterI64,
    second_at: i64,
    bytes: i64,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        // SAFETY: `left` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (left, left_tag) = unsafe { take_lazy_tagged(left) };
        // SAFETY: as above, for `right`.
        let (right, right_tag) = unsafe { take_lazy_tagged(right) };
        lazy_pairs((left, left_tag), (right, right_tag), second_at, bytes)
    })
}

/// Lazy `enumerate` of any stream: each pair is a counted blob of the index and
/// the element.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_enumerate_aggr(
    iter: *mut GosLazyIterI64,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        let index = LazyElemTag::scalar(lazy_elem_class::WORD);
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (elems, tag) = unsafe { take_lazy_tagged(iter) };
        let bytes = 8 + PairSide::new(tag).bytes;
        lazy_pairs((Box::new(0i64..), index), (elems, tag), 8, bytes as i64)
    })
}

/// The stream of [`gos_rt_lazy_iter_zip_aggr`]. Each side yields the elements its
/// tag describes.
fn lazy_pairs(
    (mut left, left_tag): (Box<dyn Iterator<Item = i64>>, LazyElemTag),
    (mut right, right_tag): (Box<dyn Iterator<Item = i64>>, LazyElemTag),
    second_at: i64,
    bytes: i64,
) -> *mut GosLazyIterI64 {
    let (first, second) = (PairSide::new(left_tag), PairSide::new(right_tag));
    let second_at = second_at.max(0) as usize;
    let layout = StreamLayout::default();
    let copies = layout.clone();
    // Each side is written as whole words, low bytes first, so a narrow left
    // element's upper bytes are written before the right one takes their place
    // and a narrow right one's run past the pair.
    let mut pair = vec![
        0u8;
        first
            .bytes
            .max(second_at + second.bytes)
            .max(bytes.max(0) as usize)
    ];
    lazy_with_layout(
        stream_tag(lazy_elem_class::AGGR_COUNTED, bytes),
        layout,
        std::iter::from_fn(move || {
            let a = left.next()?;
            let Some(b) = right.next() else {
                // SAFETY: the element has no partner, so its share is given back.
                unsafe { release_pulled(first.class, a) };
                return None;
            };
            first.store(a, &mut pair, 0);
            second.store(b, &mut pair, second_at);
            // SAFETY: `pair` holds the pair's `bytes`, which the stream's layout describes.
            Some(unsafe { copies.copy_moving(pair.as_ptr(), bytes as u64) })
        }),
    )
}

/// What a `flat_map` callback answers.
#[derive(Clone, Copy)]
enum FlatAnswer {
    /// A `Vec` the callback hands over.
    Vec,
    /// A fixed array of `len` elements, as the address of a block the callback
    /// hands over.
    Array { len: usize },
}

/// Lazy `flat_map(f)`: pulls the next element of the source only once the
/// sequence the last one gave is used up.
struct FlatElems {
    upstream: Box<dyn Iterator<Item = i64>>,
    call: ElemCall<i64>,
    answer: FlatAnswer,
    out: LazyElemTag,
    layout: StreamLayout,
    current: Box<dyn Iterator<Item = i64>>,
}

impl FlatElems {
    /// The elements of one answered sequence, which is consumed.
    fn elements(&self, answered: i64) -> Box<dyn Iterator<Item = i64>> {
        let out = self.out;
        let addressed = out.class == lazy_elem_class::AGGR_COUNTED;
        match self.answer {
            FlatAnswer::Vec => {
                let vec: *mut GosVec = std::ptr::with_exposed_provenance_mut(answered as usize);
                // SAFETY: `vec` is null or the vector the callback handed over; the state takes
                // a share of it, and the callback's is given back.
                let (elems, tag) = unsafe {
                    let state = if addressed {
                        gos_rt_lazy_iter_from_vec_aggr(vec)
                    } else {
                        lazy_from_vec_classed(vec, out.class)
                    };
                    crate::c_abi::map::gos_rt_vec_free(vec);
                    take_lazy_tagged(state)
                };
                if tag.class != lazy_elem_class::AGGR {
                    return elems;
                }
                let bytes = u64::from(out.elem_bytes).div_ceil(8) * 8;
                let leaf = StreamLayout::default();
                Box::new(elems.map(move |x| {
                    let words: *const u8 = std::ptr::with_exposed_provenance(x as usize);
                    // SAFETY: an uncounted element's address names `bytes` readable bytes
                    // that own nothing.
                    unsafe { leaf.copy_moving(words, bytes) }
                }))
            }
            FlatAnswer::Array { len } => {
                let block: *mut u8 = std::ptr::with_exposed_provenance_mut(answered as usize);
                if block.is_null() {
                    return Box::new(std::iter::empty());
                }
                let stride = if addressed {
                    (out.elem_bytes as usize).div_ceil(8) * 8
                } else {
                    8
                };
                let elems: Vec<i64> = (0..len)
                    .map(|i| {
                        // SAFETY: the block holds `len` elements of `stride` bytes.
                        let slot = unsafe { block.add(i * stride) };
                        if addressed {
                            // SAFETY: `slot` is one element, which the stream's layout
                            // describes, and its shares move into the copy.
                            unsafe { self.layout.copy_moving(slot, stride as u64) }
                        } else {
                            // SAFETY: `slot` is one word.
                            unsafe { slot.cast::<i64>().read_unaligned() }
                        }
                    })
                    .collect();
                // SAFETY: `block` is the heap copy the callback answered, whose words moved out.
                unsafe { crate::c_abi::gc::gos_rt_aggr_free(block, (len * stride) as u64) };
                Box::new(HeldElems {
                    elems: elems.into_iter(),
                    class: out.class,
                })
            }
        }
    }
}

impl Iterator for FlatElems {
    type Item = i64;

    fn next(&mut self) -> Option<i64> {
        loop {
            if let Some(x) = self.current.next() {
                return Some(x);
            }
            let x = self.upstream.next()?;
            let answered = self.call.call_and_release(x);
            self.current = self.elements(answered);
        }
    }
}

/// Elements of `class` read out ahead of their pulls; the ones never pulled are
/// released with the state.
struct HeldElems {
    elems: std::vec::IntoIter<i64>,
    class: u8,
}

impl Iterator for HeldElems {
    type Item = i64;

    fn next(&mut self) -> Option<i64> {
        self.elems.next()
    }
}

impl Drop for HeldElems {
    fn drop(&mut self) {
        for x in self.elems.by_ref() {
            // SAFETY: each element left carries the share it was read out with.
            unsafe { release_pulled(self.class, x) };
        }
    }
}

/// Lazy `flat_map(f)` whose callback answers a sequence of elements of `class`,
/// `elem_bytes` wide: a `Vec`, or with `len` not negative a fixed array of
/// `len` elements.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn gos_rt_lazy_iter_flat_map(
    env: *const u8,
    iter: *mut GosLazyIterI64,
    class: i64,
    elem_bytes: i64,
    len: i64,
) -> *mut GosLazyIterI64 {
    ffi_entry_passthrough!({
        let out = stream_tag(stream_class(class), elem_bytes);
        // SAFETY: `iter` is this shim's lazy iterator argument, whose share this call consumes
        // (C-ABI contract).
        let (upstream, tag) = unsafe { take_lazy_tagged(iter) };
        // SAFETY: `env` is this shim's closure environment over `iter`'s elements (C-ABI contract).
        let Some(call) = (unsafe { ElemCall::new(env, tag.class) }) else {
            return lazy_tagged(out, std::iter::empty());
        };
        let answer = usize::try_from(len).map_or(FlatAnswer::Vec, |len| FlatAnswer::Array { len });
        let layout = StreamLayout::default();
        lazy_with_layout(
            out,
            layout.clone(),
            FlatElems {
                upstream,
                call,
                answer,
                out,
                layout,
                current: Box::new(std::iter::empty()),
            },
        )
    })
}
