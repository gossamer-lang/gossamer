//! `memcpy`, `memmove`, `memset`, `memcmp`, and `bcmp` for the static-musl
//! runtime on `x86_64`.
//!
//! musl's routines start every copy with `rep movsq` (and every fill with
//! `rep stosq`), whose microcode startup dominates the short copies a
//! program makes most: a string append, a struct move, a small key. Here up
//! to 64 bytes is a few unaligned loads and stores, up to [`VECTOR_LOOP_MAX`]
//! is a loop of 64-byte vector moves (AVX when available, else SSE2), and
//! anything longer is `rep movsb` / `rep stosb`, which only pays off at that
//! size, and only on a CPU that says its byte moves are fast (ERMS). On any
//! other, and for a copy that runs from the end, the vector loop takes every
//! length. glibc splits the same way. musl compares one byte per step; here
//! sixteen bytes compare per SSE2 instruction.
//!
//! The copy and fill loops are inline assembly, and the compare loop is made
//! of vector intrinsics, so the optimiser has nothing to turn back into a
//! call to the routine being defined.

use std::arch::x86_64::{__cpuid, __cpuid_count, __m128i, _mm_set1_epi8};
use std::ptr::{read_unaligned, write_unaligned};
use std::sync::atomic::{AtomicU8, Ordering};

/// The longest copy or fill made with a vector loop where [`fast_byte_moves`]
/// holds; longer ones use `rep movsb` / `rep stosb`.
const VECTOR_LOOP_MAX: usize = 2048;

/// Set in [`cpu`]'s answer once it has been detected.
const DETECTED: u8 = 1;
/// 256-bit AVX moves are available: the CPU has AVX and the OS saves its
/// registers.
const AVX: u8 = 2;
/// `rep movsb` and `rep stosb` are fast, which the CPU reports as ERMS.
const ERMS: u8 = 4;

/// What this CPU offers these routines, detected on first use and cached.
#[inline]
fn cpu() -> u8 {
    static STATE: AtomicU8 = AtomicU8::new(0);
    let state = STATE.load(Ordering::Relaxed);
    if state != 0 {
        return state;
    }
    let mut found = DETECTED;
    if detect_avx() {
        found |= AVX;
    }
    if detect_erms() {
        found |= ERMS;
    }
    STATE.store(found, Ordering::Relaxed);
    found
}

fn avx_usable() -> bool {
    cpu() & AVX != 0
}

fn fast_byte_moves() -> bool {
    cpu() & ERMS != 0
}

/// CPUID leaf 7 reports ERMS in EBX bit 9.
fn detect_erms() -> bool {
    __cpuid(0).eax >= 7 && __cpuid_count(7, 0).ebx & (1 << 9) != 0
}

/// CPUID leaf 1 reports AVX (ECX bit 28) and OSXSAVE (bit 27); XCR0 bits 1
/// and 2 say the OS saves the SSE and AVX register state.
fn detect_avx() -> bool {
    let leaf = __cpuid(1);
    if leaf.ecx & (1 << 27) == 0 || leaf.ecx & (1 << 28) == 0 {
        return false;
    }
    let xcr0_low: u32;
    // SAFETY: OSXSAVE is set (checked above), so XGETBV with ECX = 0 is
    // allowed and reads XCR0.
    unsafe {
        std::arch::asm!(
            "xgetbv",
            in("ecx") 0u32,
            out("eax") xcr0_low,
            out("edx") _,
            options(nomem, nostack, preserves_flags)
        );
    }
    xcr0_low & 0b110 == 0b110
}

/// Copies `64 < n` bytes front to back, 64 bytes per step with SSE2. The last
/// 64 bytes are read before the first store, so `dst` may lie below `src`
/// even where the ranges overlap.
///
/// # Safety
/// `src` is readable and `dst` writable for `n > 64` bytes, and `dst` does
/// not start inside `(src, src + n)`.
#[inline]
unsafe fn copy_forward_sse(dst: *mut u8, src: *const u8, n: usize) {
    // SAFETY: every access lies in `[0, n)` of the two ranges, the unaligned
    // moves carry no alignment requirement, and each step loads before it
    // stores.
    unsafe {
        std::arch::asm!(
            "movups xmm4, xmmword ptr [{src} + {n} - 64]",
            "movups xmm5, xmmword ptr [{src} + {n} - 48]",
            "movups xmm6, xmmword ptr [{src} + {n} - 32]",
            "movups xmm7, xmmword ptr [{src} + {n} - 16]",
            "lea {end}, [{dst} + {n} - 64]",
            "2:",
            "movups xmm0, xmmword ptr [{src}]",
            "movups xmm1, xmmword ptr [{src} + 16]",
            "movups xmm2, xmmword ptr [{src} + 32]",
            "movups xmm3, xmmword ptr [{src} + 48]",
            "movups xmmword ptr [{dst}], xmm0",
            "movups xmmword ptr [{dst} + 16], xmm1",
            "movups xmmword ptr [{dst} + 32], xmm2",
            "movups xmmword ptr [{dst} + 48], xmm3",
            "add {src}, 64",
            "add {dst}, 64",
            "cmp {dst}, {end}",
            "jb 2b",
            "movups xmmword ptr [{end}], xmm4",
            "movups xmmword ptr [{end} + 16], xmm5",
            "movups xmmword ptr [{end} + 32], xmm6",
            "movups xmmword ptr [{end} + 48], xmm7",
            src = inout(reg) src => _,
            dst = inout(reg) dst => _,
            n = in(reg) n,
            end = out(reg) _,
            out("xmm0") _, out("xmm1") _, out("xmm2") _, out("xmm3") _,
            out("xmm4") _, out("xmm5") _, out("xmm6") _, out("xmm7") _,
            options(nostack)
        );
    }
}

/// [`copy_forward_sse`] with 256-bit AVX moves.
///
/// # Safety
/// As [`copy_forward_sse`], and AVX is usable ([`avx_usable`]).
#[inline]
#[target_feature(enable = "avx")]
unsafe fn copy_forward_avx(dst: *mut u8, src: *const u8, n: usize) {
    // SAFETY: as in `copy_forward_sse`; the caller has checked AVX, and
    // `vzeroupper` leaves the upper halves clean for SSE code that follows.
    unsafe {
        std::arch::asm!(
            "vmovdqu ymm2, ymmword ptr [{src} + {n} - 64]",
            "vmovdqu ymm3, ymmword ptr [{src} + {n} - 32]",
            "lea {end}, [{dst} + {n} - 64]",
            "2:",
            "vmovdqu ymm0, ymmword ptr [{src}]",
            "vmovdqu ymm1, ymmword ptr [{src} + 32]",
            "vmovdqu ymmword ptr [{dst}], ymm0",
            "vmovdqu ymmword ptr [{dst} + 32], ymm1",
            "add {src}, 64",
            "add {dst}, 64",
            "cmp {dst}, {end}",
            "jb 2b",
            "vmovdqu ymmword ptr [{end}], ymm2",
            "vmovdqu ymmword ptr [{end} + 32], ymm3",
            "vzeroupper",
            src = inout(reg) src => _,
            dst = inout(reg) dst => _,
            n = in(reg) n,
            end = out(reg) _,
            out("ymm0") _, out("ymm1") _, out("ymm2") _, out("ymm3") _,
            options(nostack)
        );
    }
}

/// Copies `64 < n` bytes back to front, 64 bytes per step with SSE2. The
/// first 64 bytes are read before the first store, so `dst` may lie above
/// `src` inside its range.
///
/// # Safety
/// `src` is readable and `dst` writable for `n > 64` bytes.
#[inline]
unsafe fn copy_backward_sse(dst: *mut u8, src: *const u8, n: usize) {
    // SAFETY: every access lies in `[0, n)` of the two ranges, the unaligned
    // moves carry no alignment requirement, and each step loads before it
    // stores.
    unsafe {
        std::arch::asm!(
            "movups xmm4, xmmword ptr [{src}]",
            "movups xmm5, xmmword ptr [{src} + 16]",
            "movups xmm6, xmmword ptr [{src} + 32]",
            "movups xmm7, xmmword ptr [{src} + 48]",
            "lea {s}, [{src} + {n} - 64]",
            "lea {d}, [{dst} + {n} - 64]",
            "2:",
            "movups xmm0, xmmword ptr [{s}]",
            "movups xmm1, xmmword ptr [{s} + 16]",
            "movups xmm2, xmmword ptr [{s} + 32]",
            "movups xmm3, xmmword ptr [{s} + 48]",
            "movups xmmword ptr [{d}], xmm0",
            "movups xmmword ptr [{d} + 16], xmm1",
            "movups xmmword ptr [{d} + 32], xmm2",
            "movups xmmword ptr [{d} + 48], xmm3",
            "sub {s}, 64",
            "sub {d}, 64",
            "cmp {d}, {dst}",
            "ja 2b",
            "movups xmmword ptr [{dst}], xmm4",
            "movups xmmword ptr [{dst} + 16], xmm5",
            "movups xmmword ptr [{dst} + 32], xmm6",
            "movups xmmword ptr [{dst} + 48], xmm7",
            src = in(reg) src,
            dst = in(reg) dst,
            n = in(reg) n,
            s = out(reg) _,
            d = out(reg) _,
            out("xmm0") _, out("xmm1") _, out("xmm2") _, out("xmm3") _,
            out("xmm4") _, out("xmm5") _, out("xmm6") _, out("xmm7") _,
            options(nostack)
        );
    }
}

/// [`copy_backward_sse`] with 256-bit AVX moves.
///
/// # Safety
/// As [`copy_backward_sse`], and AVX is usable ([`avx_usable`]).
#[inline]
#[target_feature(enable = "avx")]
unsafe fn copy_backward_avx(dst: *mut u8, src: *const u8, n: usize) {
    // SAFETY: as in `copy_backward_sse`; the caller has checked AVX, and
    // `vzeroupper` leaves the upper halves clean for SSE code that follows.
    unsafe {
        std::arch::asm!(
            "vmovdqu ymm2, ymmword ptr [{src}]",
            "vmovdqu ymm3, ymmword ptr [{src} + 32]",
            "lea {s}, [{src} + {n} - 64]",
            "lea {d}, [{dst} + {n} - 64]",
            "2:",
            "vmovdqu ymm0, ymmword ptr [{s}]",
            "vmovdqu ymm1, ymmword ptr [{s} + 32]",
            "vmovdqu ymmword ptr [{d}], ymm0",
            "vmovdqu ymmword ptr [{d} + 32], ymm1",
            "sub {s}, 64",
            "sub {d}, 64",
            "cmp {d}, {dst}",
            "ja 2b",
            "vmovdqu ymmword ptr [{dst}], ymm2",
            "vmovdqu ymmword ptr [{dst} + 32], ymm3",
            "vzeroupper",
            src = in(reg) src,
            dst = in(reg) dst,
            n = in(reg) n,
            s = out(reg) _,
            d = out(reg) _,
            out("ymm0") _, out("ymm1") _, out("ymm2") _, out("ymm3") _,
            options(nostack)
        );
    }
}

/// Stores `value` over `64 < n` bytes, 64 bytes per step with SSE2.
///
/// # Safety
/// `dst` is writable for `n > 64` bytes.
#[inline]
unsafe fn fill_sse(dst: *mut u8, value: __m128i, n: usize) {
    // SAFETY: every store lies in `[0, n)` of the range, and the unaligned
    // moves carry no alignment requirement.
    unsafe {
        std::arch::asm!(
            "lea {end}, [{dst} + {n} - 64]",
            "2:",
            "movups xmmword ptr [{dst}], {v}",
            "movups xmmword ptr [{dst} + 16], {v}",
            "movups xmmword ptr [{dst} + 32], {v}",
            "movups xmmword ptr [{dst} + 48], {v}",
            "add {dst}, 64",
            "cmp {dst}, {end}",
            "jb 2b",
            "movups xmmword ptr [{end}], {v}",
            "movups xmmword ptr [{end} + 16], {v}",
            "movups xmmword ptr [{end} + 32], {v}",
            "movups xmmword ptr [{end} + 48], {v}",
            dst = inout(reg) dst => _,
            n = in(reg) n,
            end = out(reg) _,
            v = in(xmm_reg) value,
            options(nostack)
        );
    }
}

/// [`fill_sse`] with 256-bit AVX stores.
///
/// # Safety
/// As [`fill_sse`], and AVX is usable ([`avx_usable`]).
#[inline]
#[target_feature(enable = "avx")]
unsafe fn fill_avx(dst: *mut u8, value: __m128i, n: usize) {
    // SAFETY: as in `fill_sse`; the caller has checked AVX, and `vzeroupper`
    // leaves the upper halves clean for SSE code that follows.
    unsafe {
        std::arch::asm!(
            "vinsertf128 ymm0, ymm0, xmm0, 1",
            "lea {end}, [{dst} + {n} - 64]",
            "2:",
            "vmovdqu ymmword ptr [{dst}], ymm0",
            "vmovdqu ymmword ptr [{dst} + 32], ymm0",
            "add {dst}, 64",
            "cmp {dst}, {end}",
            "jb 2b",
            "vmovdqu ymmword ptr [{end}], ymm0",
            "vmovdqu ymmword ptr [{end} + 32], ymm0",
            "vzeroupper",
            dst = inout(reg) dst => _,
            n = in(reg) n,
            end = out(reg) _,
            inout("xmm0") value => _,
            options(nostack)
        );
    }
}

/// Copies `n <= 64` bytes. Every load happens before the first store, so the
/// two ranges may overlap in either direction.
///
/// # Safety
/// `src` is readable and `dst` writable for `n` bytes.
#[inline]
unsafe fn copy_upto_64(dst: *mut u8, src: *const u8, n: usize) {
    // SAFETY: every access lies in `[0, n)` of the ranges the caller vouches
    // for, and the unaligned forms carry no alignment requirement.
    unsafe {
        if n >= 32 {
            let head = read_unaligned(src.cast::<u128>());
            let second = read_unaligned(src.add(16).cast::<u128>());
            let third = read_unaligned(src.add(n - 32).cast::<u128>());
            let tail = read_unaligned(src.add(n - 16).cast::<u128>());
            write_unaligned(dst.cast::<u128>(), head);
            write_unaligned(dst.add(16).cast::<u128>(), second);
            write_unaligned(dst.add(n - 32).cast::<u128>(), third);
            write_unaligned(dst.add(n - 16).cast::<u128>(), tail);
        } else if n >= 16 {
            let head = read_unaligned(src.cast::<u128>());
            let second = read_unaligned(src.add(n - 16).cast::<u128>());
            write_unaligned(dst.cast::<u128>(), head);
            write_unaligned(dst.add(n - 16).cast::<u128>(), second);
        } else if n >= 8 {
            let head = read_unaligned(src.cast::<u64>());
            let second = read_unaligned(src.add(n - 8).cast::<u64>());
            write_unaligned(dst.cast::<u64>(), head);
            write_unaligned(dst.add(n - 8).cast::<u64>(), second);
        } else if n >= 4 {
            let head = read_unaligned(src.cast::<u32>());
            let second = read_unaligned(src.add(n - 4).cast::<u32>());
            write_unaligned(dst.cast::<u32>(), head);
            write_unaligned(dst.add(n - 4).cast::<u32>(), second);
        } else if n >= 2 {
            let head = read_unaligned(src.cast::<u16>());
            let second = read_unaligned(src.add(n - 2).cast::<u16>());
            write_unaligned(dst.cast::<u16>(), head);
            write_unaligned(dst.add(n - 2).cast::<u16>(), second);
        } else if n == 1 {
            *dst = *src;
        }
    }
}

/// Copies `n` bytes front to back with `rep movsb`.
///
/// # Safety
/// `src` is readable and `dst` writable for `n` bytes, and `dst` does not
/// start inside `(src, src + n)`.
#[inline]
unsafe fn rep_movsb_forward(dst: *mut u8, src: *const u8, n: usize) {
    // SAFETY: the caller guarantees both ranges; the direction flag is clear
    // on entry to every function under the System V ABI.
    unsafe {
        std::arch::asm!(
            "rep movsb",
            inout("rcx") n => _,
            inout("rdi") dst => _,
            inout("rsi") src => _,
            options(nostack, preserves_flags)
        );
    }
}

/// `memcpy` over non-overlapping ranges.
///
/// # Safety
/// As C's `memcpy`.
#[inline]
pub(crate) unsafe fn copy(dst: *mut u8, src: *const u8, n: usize) {
    // SAFETY: `memcpy`'s contract - disjoint ranges of `n` bytes - is each
    // helper's precondition.
    unsafe {
        if n <= 64 {
            copy_upto_64(dst, src, n);
        } else if n <= VECTOR_LOOP_MAX || !fast_byte_moves() {
            if avx_usable() {
                copy_forward_avx(dst, src, n);
            } else {
                copy_forward_sse(dst, src, n);
            }
        } else {
            rep_movsb_forward(dst, src, n);
        }
    }
}

/// `memmove` over ranges that may overlap.
///
/// # Safety
/// As C's `memmove`.
#[inline]
pub(crate) unsafe fn copy_overlapping(dst: *mut u8, src: *const u8, n: usize) {
    // SAFETY: both ranges hold `n` bytes; the direction chosen below never reads
    // a byte after writing over it.
    unsafe {
        // `dst` below `src` or past its end means a forward copy never reads
        // a byte it has already overwritten.
        let forward = (dst as usize).wrapping_sub(src as usize) >= n;
        if n <= 64 {
            copy_upto_64(dst, src, n);
        } else if n <= VECTOR_LOOP_MAX || !forward || !fast_byte_moves() {
            match (forward, avx_usable()) {
                (true, true) => copy_forward_avx(dst, src, n),
                (true, false) => copy_forward_sse(dst, src, n),
                (false, true) => copy_backward_avx(dst, src, n),
                (false, false) => copy_backward_sse(dst, src, n),
            }
        } else {
            rep_movsb_forward(dst, src, n);
        }
    }
}

/// `memset` of `n` bytes to `byte`.
///
/// # Safety
/// As C's `memset`.
#[inline]
pub(crate) unsafe fn fill(dst: *mut u8, byte: u8, n: usize) {
    let v8 = u64::from(byte) * 0x0101_0101_0101_0101;
    let v16 = u128::from(v8) | (u128::from(v8) << 64);
    // SAFETY: every store lies in `[0, n)` of the range the caller vouches for,
    // the vector loops take `n > 64` as they require, and `rep stosb` runs with
    // the direction flag clear, as the ABI leaves it.
    unsafe {
        if n > 64 && (n <= VECTOR_LOOP_MAX || !fast_byte_moves()) {
            let value = _mm_set1_epi8(byte as i8);
            if avx_usable() {
                fill_avx(dst, value, n);
            } else {
                fill_sse(dst, value, n);
            }
        } else if n > 64 {
            std::arch::asm!(
                "rep stosb",
                inout("rcx") n => _,
                inout("rdi") dst => _,
                in("al") byte,
                options(nostack, preserves_flags)
            );
        } else if n >= 32 {
            write_unaligned(dst.cast::<u128>(), v16);
            write_unaligned(dst.add(16).cast::<u128>(), v16);
            write_unaligned(dst.add(n - 32).cast::<u128>(), v16);
            write_unaligned(dst.add(n - 16).cast::<u128>(), v16);
        } else if n >= 16 {
            write_unaligned(dst.cast::<u128>(), v16);
            write_unaligned(dst.add(n - 16).cast::<u128>(), v16);
        } else if n >= 8 {
            write_unaligned(dst.cast::<u64>(), v8);
            write_unaligned(dst.add(n - 8).cast::<u64>(), v8);
        } else if n >= 4 {
            write_unaligned(dst.cast::<u32>(), v8 as u32);
            write_unaligned(dst.add(n - 4).cast::<u32>(), v8 as u32);
        } else if n >= 2 {
            write_unaligned(dst.cast::<u16>(), v8 as u16);
            write_unaligned(dst.add(n - 2).cast::<u16>(), v8 as u16);
        } else if n == 1 {
            *dst = byte;
        }
    }
}

/// The sign of the first differing byte, as C's `memcmp` answers it.
#[inline]
fn byte_order(a: u8, b: u8) -> i32 {
    i32::from(a) - i32::from(b)
}

/// The order of two equal-width big-endian loads: the first differing byte
/// decides it, as in `memcmp`.
#[inline]
fn word_order(a: u64, b: u64) -> i32 {
    match a.cmp(&b) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }
}

/// The index of the first differing byte of the sixteen at `a` and `b`, if
/// any differ.
///
/// # Safety
/// `a` and `b` are readable for 16 bytes.
#[inline]
unsafe fn first_difference_16(a: *const u8, b: *const u8) -> Option<usize> {
    use std::arch::x86_64::{_mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8};
    // SAFETY: SSE2 is part of the `x86_64` baseline, and both loads lie in the
    // sixteen bytes the caller vouches for.
    let equal = unsafe {
        _mm_movemask_epi8(_mm_cmpeq_epi8(
            _mm_loadu_si128(a.cast()),
            _mm_loadu_si128(b.cast()),
        ))
    } as u32;
    let differing = !equal & 0xFFFF;
    (differing != 0).then(|| differing.trailing_zeros() as usize)
}

/// `memcmp` of `n` bytes.
///
/// # Safety
/// As C's `memcmp`.
#[inline]
pub(crate) unsafe fn compare(lhs: *const u8, rhs: *const u8, len: usize) -> i32 {
    // SAFETY: every access lies in `[0, len)` of the ranges the caller vouches
    // for, and the unaligned forms carry no alignment requirement.
    unsafe {
        if len >= 16 {
            let mut at = 0;
            while at + 16 <= len {
                if let Some(first) = first_difference_16(lhs.add(at), rhs.add(at)) {
                    return byte_order(*lhs.add(at + first), *rhs.add(at + first));
                }
                at += 16;
            }
            if at < len {
                let tail = len - 16;
                if let Some(first) = first_difference_16(lhs.add(tail), rhs.add(tail)) {
                    return byte_order(*lhs.add(tail + first), *rhs.add(tail + first));
                }
            }
            0
        } else if len >= 8 {
            let head = word_order(
                u64::from_be(read_unaligned(lhs.cast::<u64>())),
                u64::from_be(read_unaligned(rhs.cast::<u64>())),
            );
            if head != 0 {
                return head;
            }
            word_order(
                u64::from_be(read_unaligned(lhs.add(len - 8).cast::<u64>())),
                u64::from_be(read_unaligned(rhs.add(len - 8).cast::<u64>())),
            )
        } else if len >= 4 {
            let head = word_order(
                u64::from(u32::from_be(read_unaligned(lhs.cast::<u32>()))),
                u64::from(u32::from_be(read_unaligned(rhs.cast::<u32>()))),
            );
            if head != 0 {
                return head;
            }
            word_order(
                u64::from(u32::from_be(read_unaligned(lhs.add(len - 4).cast::<u32>()))),
                u64::from(u32::from_be(read_unaligned(rhs.add(len - 4).cast::<u32>()))),
            )
        } else {
            if len >= 1 && *lhs != *rhs {
                return byte_order(*lhs, *rhs);
            }
            if len >= 2 && *lhs.add(1) != *rhs.add(1) {
                return byte_order(*lhs.add(1), *rhs.add(1));
            }
            if len == 3 {
                return byte_order(*lhs.add(2), *rhs.add(2));
            }
            0
        }
    }
}

// Exported only where they replace musl's own: every other target links a
// libc whose routines already pick a width-appropriate path at run time.
#[cfg(target_env = "musl")]
mod exports {
    use std::os::raw::{c_int, c_void};

    /// C `memcpy`.
    ///
    /// # Safety
    /// As C's `memcpy`.
    #[unsafe(no_mangle)]
    pub(crate) unsafe extern "C" fn memcpy(
        dst: *mut c_void,
        src: *const c_void,
        n: usize,
    ) -> *mut c_void {
        // SAFETY: the C caller holds `memcpy`'s contract.
        unsafe { super::copy(dst.cast(), src.cast(), n) };
        dst
    }

    /// C `memmove`.
    ///
    /// # Safety
    /// As C's `memmove`.
    #[unsafe(no_mangle)]
    pub(crate) unsafe extern "C" fn memmove(
        dst: *mut c_void,
        src: *const c_void,
        n: usize,
    ) -> *mut c_void {
        // SAFETY: the C caller holds `memmove`'s contract.
        unsafe { super::copy_overlapping(dst.cast(), src.cast(), n) };
        dst
    }

    /// C `memset`.
    ///
    /// # Safety
    /// As C's `memset`.
    #[unsafe(no_mangle)]
    pub(crate) unsafe extern "C" fn memset(dst: *mut c_void, c: c_int, n: usize) -> *mut c_void {
        // C converts the fill value to `unsigned char`.
        // SAFETY: the C caller holds `memset`'s contract.
        unsafe { super::fill(dst.cast(), c as u8, n) };
        dst
    }

    /// C `memcmp`.
    ///
    /// # Safety
    /// As C's `memcmp`.
    #[unsafe(no_mangle)]
    pub(crate) unsafe extern "C" fn memcmp(a: *const c_void, b: *const c_void, n: usize) -> c_int {
        // SAFETY: the C caller holds `memcmp`'s contract.
        unsafe { super::compare(a.cast(), b.cast(), n) }
    }

    /// C `bcmp`: zero exactly when the ranges are equal.
    ///
    /// # Safety
    /// As C's `memcmp`.
    #[unsafe(no_mangle)]
    pub(crate) unsafe extern "C" fn bcmp(a: *const c_void, b: *const c_void, n: usize) -> c_int {
        // SAFETY: the C caller holds `memcmp`'s contract.
        unsafe { super::compare(a.cast(), b.cast(), n) }
    }
}

#[cfg(test)]
mod tests {
    const SPAN: usize = 320;

    #[test]
    fn compare_orders_like_a_byte_compare_at_every_length_and_position() {
        let base = pattern();
        for n in 0..SPAN {
            // SAFETY: both buffers hold at least `n` bytes.
            let same = unsafe { super::compare(base.as_ptr(), base.as_ptr(), n) };
            assert_eq!(same, 0, "n={n}");
            for at in 0..n {
                for delta in [1u8, 0x80, 0xFF] {
                    let mut other = base.clone();
                    other[at] = other[at].wrapping_add(delta);
                    let want = i32::from(base[at]) - i32::from(other[at]);
                    // SAFETY: both buffers hold at least `n` bytes.
                    let got = unsafe { super::compare(base.as_ptr(), other.as_ptr(), n) };
                    assert_eq!(got.signum(), want.signum(), "n={n} at={at} delta={delta}");
                }
            }
        }
    }

    fn pattern() -> Vec<u8> {
        (0..SPAN * 2).map(|i| (i * 7 + 3) as u8).collect()
    }

    /// Every length through the inline and vector-loop range, and lengths on
    /// both sides of the `rep movsb` threshold.
    fn lengths() -> impl Iterator<Item = usize> {
        let max = super::VECTOR_LOOP_MAX;
        (0..SPAN).chain([511, 512, 513, 1000, max - 1, max, max + 1, max + 300])
    }

    fn long_pattern() -> Vec<u8> {
        (0..super::VECTOR_LOOP_MAX * 2 + 1024)
            .map(|i| (i * 7 + 3) as u8)
            .collect()
    }

    #[test]
    fn copy_matches_a_byte_copy_at_every_length_and_offset() {
        let src = long_pattern();
        for n in lengths() {
            for offset in 0..8 {
                let mut got = vec![0xAAu8; n + 16];
                let mut want = got.clone();
                // SAFETY: `got` holds `offset + n` bytes and `src` holds `3 + n`.
                unsafe { super::copy(got.as_mut_ptr().add(offset), src.as_ptr().add(3), n) };
                want[offset..offset + n].copy_from_slice(&src[3..3 + n]);
                assert_eq!(got, want, "n={n} offset={offset}");
            }
        }
    }

    #[test]
    fn copy_overlapping_matches_copy_within_in_both_directions() {
        for n in lengths() {
            for shift in [1usize, 3, 8, 17, 40, 63, 64, 65, 200, 1500] {
                let mut got = long_pattern();
                let mut want = got.clone();
                let base = got.as_mut_ptr();
                // SAFETY: `got` holds `shift + n` bytes.
                unsafe { super::copy_overlapping(base.add(shift), base, n) };
                want.copy_within(0..n, shift);
                assert_eq!(got, want, "forward overlap n={n} shift={shift}");

                let mut got = long_pattern();
                let mut want = got.clone();
                let base = got.as_mut_ptr();
                // SAFETY: `got` holds `shift + n` bytes.
                unsafe { super::copy_overlapping(base, base.add(shift), n) };
                want.copy_within(shift..shift + n, 0);
                assert_eq!(got, want, "backward overlap n={n} shift={shift}");
            }
        }
    }

    #[test]
    fn fill_matches_a_byte_fill_at_every_length_and_offset() {
        for n in lengths() {
            for offset in 0..8 {
                let mut got = vec![0x55u8; n + 16];
                let mut want = got.clone();
                // SAFETY: `got` holds `offset + n` bytes.
                unsafe { super::fill(got.as_mut_ptr().add(offset), 0xC3, n) };
                want[offset..offset + n].fill(0xC3);
                assert_eq!(got, want, "n={n} offset={offset}");
            }
        }
    }

    /// Runs `check` with the SSE2 loops and, where the host has AVX, with the
    /// AVX loops, so both are covered whichever one the dispatch picks.
    fn each_loop_kind(check: impl Fn(bool)) {
        check(false);
        if super::avx_usable() {
            check(true);
        }
    }

    #[test]
    fn vector_loops_copy_and_fill_like_byte_loops_with_and_without_avx() {
        let src = long_pattern();
        each_loop_kind(|avx| {
            // The loops take any length on a CPU without fast byte moves.
            for n in (65..=super::VECTOR_LOOP_MAX)
                .step_by(7)
                .chain([65, 127, 128, 129, 2500, 3073])
            {
                for offset in [0usize, 1, 13] {
                    let mut got = vec![0xAAu8; n + 32];
                    let mut want = got.clone();
                    let dst = got[offset..].as_mut_ptr();
                    // SAFETY: `got` holds `offset + n` bytes, `src` holds `5 + n`,
                    // `n > 64`, and AVX is used only where `avx_usable` says so.
                    unsafe {
                        if avx {
                            super::copy_forward_avx(dst, src.as_ptr().add(5), n);
                        } else {
                            super::copy_forward_sse(dst, src.as_ptr().add(5), n);
                        }
                    }
                    want[offset..offset + n].copy_from_slice(&src[5..5 + n]);
                    assert_eq!(got, want, "forward avx={avx} n={n} offset={offset}");

                    let mut got = long_pattern();
                    let mut want = got.clone();
                    let base = got.as_mut_ptr();
                    // SAFETY: `got` holds `offset + 9 + n` bytes, `n > 64`, and AVX
                    // is used only where `avx_usable` says so.
                    unsafe {
                        if avx {
                            super::copy_backward_avx(base.add(offset + 9), base.add(offset), n);
                        } else {
                            super::copy_backward_sse(base.add(offset + 9), base.add(offset), n);
                        }
                    }
                    want.copy_within(offset..offset + n, offset + 9);
                    assert_eq!(got, want, "backward avx={avx} n={n} offset={offset}");

                    let mut got = vec![0x55u8; n + 32];
                    let mut want = got.clone();
                    let dst = got[offset..].as_mut_ptr();
                    // SAFETY: `got` holds `offset + n` bytes, `n > 64`, and AVX is
                    // used only where `avx_usable` says so.
                    unsafe {
                        let value = std::arch::x86_64::_mm_set1_epi8(0x3C);
                        if avx {
                            super::fill_avx(dst, value, n);
                        } else {
                            super::fill_sse(dst, value, n);
                        }
                    }
                    want[offset..offset + n].fill(0x3C);
                    assert_eq!(got, want, "fill avx={avx} n={n} offset={offset}");
                }
            }
        });
    }
}
