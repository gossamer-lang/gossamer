//! Compression codecs: gzip, zlib, and raw deflate everywhere; bzip2 and
//! zstd where their C libraries link.

use std::io::Read;

/// A compressed stream format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// RFC 1952 gzip; concatenated members decode as one stream.
    Gzip,
    /// RFC 1950 zlib.
    Zlib,
    /// RFC 1951 raw deflate.
    Deflate,
    /// bzip2.
    #[cfg(not(target_arch = "wasm32"))]
    Bzip2,
    /// Zstandard.
    #[cfg(not(target_arch = "wasm32"))]
    Zstd,
}

impl Format {
    /// The name error messages lead with.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Gzip => "gzip",
            Self::Zlib => "zlib",
            Self::Deflate => "flate",
            #[cfg(not(target_arch = "wasm32"))]
            Self::Bzip2 => "bzip2",
            #[cfg(not(target_arch = "wasm32"))]
            Self::Zstd => "zstd",
        }
    }
}

/// The zstd level `compress::zstd::encode` uses.
pub const ZSTD_DEFAULT_LEVEL: i64 = 3;

/// The levels `format` accepts, inclusive.
#[must_use]
pub const fn level_range(format: Format) -> (i64, i64) {
    match format {
        Format::Gzip | Format::Zlib | Format::Deflate => (0, 9),
        #[cfg(not(target_arch = "wasm32"))]
        Format::Bzip2 => (1, 9),
        #[cfg(not(target_arch = "wasm32"))]
        Format::Zstd => (1, 22),
    }
}

/// The default level.
pub const DEFLATE_DEFAULT_LEVEL: i64 = 6;

/// The level the HTTP `compress_gzip` middleware uses. A response is
/// compressed as it is sent, so the CPU each one costs counts for more than the
/// last few percent of size; level 1 is the usual choice for this (nginx's
/// `gzip_comp_level` default, and the level ntex and actix compress with).
pub const HTTP_GZIP_LEVEL: i64 = 1;

/// A deflate compressor kept for reuse.
///
/// wasm32 links no C libraries and Miri cannot run them, so both compress with
/// flate2, which is Rust throughout. HTTP responses use it on every target
/// (see [`gzip_response`]).
struct Deflater {
    level: u32,
    state: flate2::Compress,
}

thread_local! {
    /// This thread's compressors, for raw deflate and zlib. Reusing them avoids
    /// allocating a few hundred KiB per stream.
    static DEFLATERS: std::cell::RefCell<[Option<Deflater>; 2]> =
        const { std::cell::RefCell::new([None, None]) };
}

/// Compresses `data` at `level` and appends it to `out`, as zlib if `zlib` is
/// set and raw deflate otherwise.
///
/// The thread's compressor is borrowed for the whole stream, which nothing
/// here suspends.
fn deflate(
    data: &[u8],
    level: u32,
    zlib: bool,
    out: &mut Vec<u8>,
) -> Result<(), flate2::CompressError> {
    let fresh = || Deflater {
        level,
        state: flate2::Compress::new(flate2::Compression::new(level), zlib),
    };
    DEFLATERS
        .try_with(|kept| {
            let mut kept = kept.borrow_mut();
            let slot = &mut kept[usize::from(zlib)];
            if slot.as_ref().is_some_and(|held| held.level != level) {
                *slot = None;
            }
            deflate_with(&mut slot.get_or_insert_with(fresh).state, data, out)
        })
        // The thread is exiting and its compressors are gone.
        .unwrap_or_else(|_| deflate_with(&mut fresh().state, data, out))
}

/// Compresses `data` as one stream and appends it to `out`.
fn deflate_with(
    state: &mut flate2::Compress,
    data: &[u8],
    out: &mut Vec<u8>,
) -> Result<(), flate2::CompressError> {
    state.reset();
    // Text usually shrinks to under half. The buffer grows below if needed.
    out.reserve(data.len() / 2 + 64);
    loop {
        // `total_in` counts bytes of `data`, so it fits a `usize`.
        let rest = &data[usize::try_from(state.total_in()).unwrap_or(data.len())..];
        if state.compress_vec(rest, out, flate2::FlushCompress::Finish)?
            == flate2::Status::StreamEnd
        {
            return Ok(());
        }
        out.reserve(out.len().max(64));
    }
}

/// Compresses `data` as one gzip member (RFC 1952).
fn gzip(data: &[u8], level: u32) -> Result<Vec<u8>, flate2::CompressError> {
    // The extra-flags byte marks the fastest and best levels.
    let extra = match level {
        9.. => 2,
        1 => 4,
        _ => 0,
    };
    let mut out = Vec::with_capacity(data.len() / 2 + 96);
    out.extend_from_slice(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, extra, 0xff]);
    deflate(data, level, false, &mut out)?;
    let mut crc = flate2::Crc::new();
    crc.update(data);
    out.extend_from_slice(&crc.sum().to_le_bytes());
    // The trailer holds the length modulo 2^32.
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    Ok(out)
}

/// `data` as one gzip member for an HTTP response, at [`HTTP_GZIP_LEVEL`].
/// A response is compressed as it is sent, so this uses flate2's fastest
/// strategy, as ntex and actix do, rather than the smaller output libdeflate
/// gives `compress::gzip::encode` for more CPU per byte.
///
/// # Errors
///
/// Answers the compressor's error, which a well-formed input never meets.
pub fn gzip_response(data: &[u8]) -> Result<Vec<u8>, String> {
    // `HTTP_GZIP_LEVEL` is a constant in 0..=9.
    gzip(data, HTTP_GZIP_LEVEL as u32).map_err(|e| failed(Format::Gzip, e))
}

/// A one-shot compressor kept for reuse, with the level it was made for.
#[cfg(not(any(target_arch = "wasm32", miri)))]
struct OneShot {
    level: u32,
    state: libdeflater::Compressor,
}

#[cfg(not(any(target_arch = "wasm32", miri)))]
thread_local! {
    /// This thread's one-shot compressor. Reusing it avoids allocating and
    /// clearing its match tables for every buffer.
    static ONE_SHOT: std::cell::RefCell<Option<OneShot>> = const { std::cell::RefCell::new(None) };
}

/// `data` compressed whole as one gzip member, zlib stream, or raw deflate
/// stream at `level` (0-9).
#[cfg(not(any(target_arch = "wasm32", miri)))]
fn one_shot(format: Format, data: &[u8], level: u32) -> Result<Vec<u8>, String> {
    let fresh = || -> Result<OneShot, String> {
        let lvl = libdeflater::CompressionLvl::new(i32::try_from(level).unwrap_or(6))
            .map_err(|e| format!("{e:?}"))?;
        Ok(OneShot {
            level,
            state: libdeflater::Compressor::new(lvl),
        })
    };
    let run = |state: &mut libdeflater::Compressor| -> Result<Vec<u8>, String> {
        let bound = match format {
            Format::Gzip => state.gzip_compress_bound(data.len()),
            Format::Zlib => state.zlib_compress_bound(data.len()),
            _ => state.deflate_compress_bound(data.len()),
        };
        let mut out = vec![0u8; bound];
        let written = match format {
            Format::Gzip => state.gzip_compress(data, &mut out),
            Format::Zlib => state.zlib_compress(data, &mut out),
            _ => state.deflate_compress(data, &mut out),
        }
        .map_err(|e| format!("{e:?}"))?;
        out.truncate(written);
        Ok(out)
    };
    ONE_SHOT
        .try_with(|kept| {
            let mut kept = kept.borrow_mut();
            let held = match kept.take() {
                Some(held) if held.level == level => held,
                _ => fresh()?,
            };
            run(&mut kept.insert(held).state)
        })
        // The thread is exiting and its compressor is gone.
        .unwrap_or_else(|_| run(&mut fresh()?.state))
}

/// Codec error message.
fn failed(format: Format, error: impl std::fmt::Display) -> String {
    format!("{}: {error}", format.name())
}

/// `data` compressed in `format` at `level`, which must lie in the format's
/// [`level_range`].
pub fn compress(format: Format, data: &[u8], level: i64) -> Result<Vec<u8>, String> {
    let name = format.name();
    let (lo, hi) = level_range(format);
    if !(lo..=hi).contains(&level) {
        let op = match format {
            Format::Gzip => "encode",
            #[cfg(not(target_arch = "wasm32"))]
            Format::Zstd => "encode_level",
            _ => "compress",
        };
        return Err(format!(
            "compress::{name}::{op}: level must be between {lo} and {hi}, got {level}"
        ));
    }
    // In range for every format, checked above.
    let small = u32::try_from(level).unwrap_or(0);
    match format {
        #[cfg(any(target_arch = "wasm32", miri))]
        Format::Gzip => gzip(data, small).map_err(|e| failed(format, e)),
        #[cfg(any(target_arch = "wasm32", miri))]
        Format::Zlib | Format::Deflate => {
            let mut out = Vec::new();
            deflate(data, small, format == Format::Zlib, &mut out)
                .map_err(|e| failed(format, e))?;
            Ok(out)
        }
        #[cfg(not(any(target_arch = "wasm32", miri)))]
        Format::Gzip | Format::Zlib | Format::Deflate => {
            one_shot(format, data, small).map_err(|e| failed(format, e))
        }
        #[cfg(not(target_arch = "wasm32"))]
        Format::Bzip2 => {
            let mut out = Vec::new();
            bzip2::read::BzEncoder::new(data, bzip2::Compression::new(small))
                .read_to_end(&mut out)
                .map_err(|e| failed(format, e))?;
            Ok(out)
        }
        #[cfg(not(target_arch = "wasm32"))]
        Format::Zstd => zstd::stream::encode_all(data, i32::try_from(level).unwrap_or(3))
            .map_err(|e| failed(format, e)),
    }
}

/// `data` decompressed from `format`, refusing output past `limit` bytes when
/// one is given. The bytes actually produced are counted, never a size the
/// stream claims.
pub fn decompress(format: Format, data: &[u8], limit: Option<u64>) -> Result<Vec<u8>, String> {
    match format {
        Format::Gzip => read_limited(format, flate2::read::MultiGzDecoder::new(data), limit),
        Format::Zlib => read_limited(format, flate2::read::ZlibDecoder::new(data), limit),
        Format::Deflate => read_limited(format, flate2::read::DeflateDecoder::new(data), limit),
        #[cfg(not(target_arch = "wasm32"))]
        Format::Bzip2 => read_limited(format, bzip2::read::MultiBzDecoder::new(data), limit),
        #[cfg(not(target_arch = "wasm32"))]
        Format::Zstd => {
            let decoder = zstd::stream::read::Decoder::new(data)
                .map_err(|e| format!("{}: {e}", format.name()))?;
            read_limited(format, decoder, limit)
        }
    }
}

/// Reads `reader` to its end, refusing more than `limit` bytes.
fn read_limited(format: Format, reader: impl Read, limit: Option<u64>) -> Result<Vec<u8>, String> {
    let name = format.name();
    let mut out = Vec::new();
    match limit {
        None => {
            let mut reader = reader;
            reader
                .read_to_end(&mut out)
                .map_err(|e| format!("{name}: {e}"))?;
        }
        Some(limit) => {
            reader
                .take(limit.saturating_add(1))
                .read_to_end(&mut out)
                .map_err(|e| format!("{name}: {e}"))?;
            if out.len() as u64 > limit {
                return Err(format!(
                    "{name}: decompressed size exceeds the limit of {limit} bytes"
                ));
            }
        }
    }
    Ok(out)
}

/// The limit a language-level `max_bytes` argument names: a negative value
/// is a programming error the caller reports, so only non-negative ones map.
pub fn limit_of(max_bytes: i64) -> Result<u64, String> {
    u64::try_from(max_bytes).map_err(|_| format!("max_bytes must not be negative, got {max_bytes}"))
}

#[cfg(test)]
mod tests {
    use super::{Format, compress, decompress, gzip_response};

    #[test]
    fn a_response_body_gzips_to_a_member_any_gzip_reader_restores() {
        let body = br#"{"items":[{"id":1,"name":"alpha","tags":["a","b"]},{"id":2,"name":"beta","tags":[]}],"count":2}"#
            .repeat(40);
        for data in [&body[..], b"", b"x"] {
            let packed = gzip_response(data).expect("gzip");
            assert_eq!(&packed[..3], &[0x1f, 0x8b, 8], "a gzip member header");
            assert_eq!(
                decompress(Format::Gzip, &packed, None).expect("decode"),
                data
            );
            let mut reader = flate2::read::GzDecoder::new(packed.as_slice());
            let mut restored = Vec::new();
            std::io::Read::read_to_end(&mut reader, &mut restored).expect("flate2 reads it");
            assert_eq!(restored, data);
        }
        assert!(
            gzip_response(&body).expect("gzip").len() < body.len() / 4,
            "repeated text shrinks"
        );
    }

    fn formats() -> Vec<Format> {
        [Format::Gzip, Format::Zlib, Format::Deflate]
            .into_iter()
            .chain(native_formats())
            .collect()
    }

    #[cfg(not(any(target_arch = "wasm32", miri)))]
    fn native_formats() -> Vec<Format> {
        vec![Format::Bzip2, Format::Zstd]
    }

    // wasm32 links no C libraries, and Miri cannot execute the ones bzip2 and
    // zstd call into.
    #[cfg(any(target_arch = "wasm32", miri))]
    fn native_formats() -> Vec<Format> {
        Vec::new()
    }

    #[test]
    fn every_format_round_trips() {
        let data: Vec<u8> = (0..5000u32).map(|i| (i * 7 % 251) as u8).collect();
        for format in formats() {
            let packed = compress(format, &data, 6).expect("compresses");
            assert_eq!(
                decompress(format, &packed, None).as_deref(),
                Ok(data.as_slice())
            );
        }
    }

    // A goroutine keeps every stack page its deepest call touched, so a
    // compressor holds its tables on the heap.
    #[test]
    #[cfg(not(any(target_arch = "wasm32", miri)))]
    fn a_stream_is_compressed_on_a_small_stack() {
        let data: Vec<u8> = (0..20_000u32).map(|i| (i * 7 % 251) as u8).collect();
        for format in [Format::Gzip, Format::Zlib, Format::Deflate] {
            for level in [1, 6, 9] {
                let given = data.clone();
                let packed = std::thread::Builder::new()
                    .stack_size(32 * 1024)
                    .spawn(move || compress(format, &given, level).expect("compresses"))
                    .expect("starts")
                    .join()
                    .expect("stays within its stack");
                assert_eq!(
                    decompress(format, &packed, None).as_deref(),
                    Ok(data.as_slice())
                );
            }
        }
    }

    #[test]
    fn a_compressor_serves_one_stream_after_another() {
        let first: Vec<u8> = (0..9000u32).map(|i| (i % 7) as u8).collect();
        let second = b"a short stream after a long one".to_vec();
        for format in [Format::Gzip, Format::Zlib, Format::Deflate] {
            let alone = compress(format, &second, 6).expect("compresses");
            for level in [6, 1, 6] {
                let packed = compress(format, &first, level).expect("compresses");
                assert_eq!(
                    decompress(format, &packed, None).as_deref(),
                    Ok(first.as_slice())
                );
            }
            assert_eq!(compress(format, &second, 6).as_ref(), Ok(&alone));
        }
    }

    #[test]
    fn data_that_does_not_shrink_still_round_trips() {
        // Miri interprets the compressor, so it gets a shorter input.
        const SIZE: usize = if cfg!(miri) { 5_000 } else { 70_000 };
        let mut state = 0x9E37_79B9_u32;
        let noise: Vec<u8> = (0..SIZE)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect();
        for format in [Format::Gzip, Format::Zlib, Format::Deflate] {
            for data in [noise.as_slice(), b"".as_slice()] {
                let packed = compress(format, data, 6).expect("compresses");
                assert_eq!(decompress(format, &packed, None).as_deref(), Ok(data));
            }
        }
    }

    #[test]
    fn levels_outside_the_range_are_refused() {
        for format in formats() {
            let (lo, hi) = super::level_range(format);
            assert!(compress(format, b"x", lo).is_ok());
            assert!(compress(format, b"x", hi).is_ok());
            assert!(compress(format, b"x", lo - 1).is_err());
            assert!(compress(format, b"x", hi + 1).is_err());
        }
    }

    #[test]
    fn the_limit_is_exact() {
        // Miri tracks borrows per byte, which makes zlib-rs's window slide past
        // 64 KiB cost minutes.
        const SIZE: usize = if cfg!(miri) { 10_000 } else { 100_000 };
        let data = vec![b'a'; SIZE];
        let limit = SIZE as u64;
        for format in formats() {
            let packed = compress(format, &data, 6).expect("compresses");
            assert_eq!(
                decompress(format, &packed, Some(limit)).map(|d| d.len()),
                Ok(SIZE)
            );
            let refused = decompress(format, &packed, Some(limit - 1)).expect_err("over the limit");
            assert!(
                refused.contains(&format!("exceeds the limit of {} bytes", limit - 1)),
                "{refused}"
            );
        }
    }

    #[test]
    fn concatenated_gzip_members_decode_whole() {
        let mut both = compress(Format::Gzip, b"first ", 6).expect("compresses");
        both.extend(compress(Format::Gzip, b"second", 6).expect("compresses"));
        assert_eq!(
            decompress(Format::Gzip, &both, None).as_deref(),
            Ok(b"first second".as_slice())
        );
    }

    #[test]
    fn corrupt_and_truncated_streams_are_refused() {
        let packed = compress(Format::Gzip, b"hello hello hello", 6).expect("compresses");
        assert!(decompress(Format::Gzip, &packed[..packed.len() - 4], None).is_err());
        let mut flipped = packed.clone();
        let last = flipped.len() - 5;
        flipped[last] ^= 0xFF;
        assert!(decompress(Format::Gzip, &flipped, None).is_err());
        assert!(decompress(Format::Zlib, b"not zlib", None).is_err());
    }
}
