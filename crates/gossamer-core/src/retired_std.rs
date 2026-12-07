//! Std items removed as a second spelling of another, which the toolchain
//! keeps resolving so a program naming one is told what replaced it.

/// A std item a second spelling of another, kept so a program naming it is
/// told what replaced it: [`RETIRED_ITEMS`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetiredItem {
    /// Canonical path of the retired item.
    pub path: &'static str,
    /// The spelling that replaces a call of it. `$0` is the call's first
    /// argument, `$rest` the arguments after it, and `$all` every argument,
    /// each as written.
    pub rewrite: &'static str,
    /// The type the retired function gave its first argument, written as a
    /// suffix on an unsuffixed integer literal there, since a method receiver
    /// gets no type from a parameter: `bits::count_ones(5)` reads `5` as a
    /// `u64`, `5u64.count_ones()` does too.
    pub receiver_ty: Option<&'static str>,
}

/// Std items that are a second spelling of a method or of another item. Each
/// stays in the manifest so the tiers still resolve a call of it, leaves every
/// public listing, and is reported where a program names it, with the
/// rewrite `gos check --fix` applies (the `removed_std_item` lint, GL0079).
pub const RETIRED_ITEMS: &[RetiredItem] = &[
    RetiredItem {
        path: "std::bufio::read_lines_of",
        rewrite: "std::bufio::read_lines($all)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::bufio::read_to_string",
        rewrite: "std::fs::read_to_string($all)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::bufio::split_whitespace",
        rewrite: "$0.split_whitespace()",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::io::BufReader",
        rewrite: "std::bufio::Reader",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::io::BufWriter",
        rewrite: "std::bufio::Writer",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::io::Copy",
        rewrite: "std::io::copy($all)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::io::ReadAll",
        rewrite: "std::io::read_all($all)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::math::big::int_abs",
        rewrite: "$0.abs($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::math::big::int_add",
        rewrite: "($0 + $rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::math::big::int_cmp",
        rewrite: "$0.cmp($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::math::big::int_gcd",
        rewrite: "$0.gcd($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::math::big::int_is_negative",
        rewrite: "$0.is_negative($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::math::big::int_is_positive",
        rewrite: "$0.is_positive($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::math::big::int_is_zero",
        rewrite: "$0.is_zero($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::math::big::int_lcm",
        rewrite: "$0.lcm($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::math::big::int_mul",
        rewrite: "($0 * $rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::math::big::int_neg",
        rewrite: "(-$0)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::math::big::int_pow",
        rewrite: "$0.pow($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::math::big::int_sub",
        rewrite: "($0 - $rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::math::big::int_to_hex",
        rewrite: "$0.to_hex($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::math::big::int_to_i64",
        rewrite: "$0.to_i64($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::math::big::int_to_str",
        rewrite: "$0.to_string()",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::math::big::uint_add",
        rewrite: "($0 + $rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::math::big::uint_bit_len",
        rewrite: "$0.bit_len($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::math::big::uint_is_zero",
        rewrite: "$0.is_zero($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::math::big::uint_mul",
        rewrite: "($0 * $rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::math::big::uint_pow",
        rewrite: "$0.pow($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::math::big::uint_pow_mod",
        rewrite: "$0.pow_mod($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::math::big::uint_to_hex",
        rewrite: "$0.to_hex($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::math::big::uint_to_str",
        rewrite: "$0.to_string()",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::math::big::uint_to_u64",
        rewrite: "$0.to_u64($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::math::bits::count_ones",
        rewrite: "$0.count_ones()",
        receiver_ty: Some("u64"),
    },
    RetiredItem {
        path: "std::math::bits::count_zeros",
        rewrite: "$0.count_zeros()",
        receiver_ty: Some("u64"),
    },
    RetiredItem {
        path: "std::math::bits::leading_zeros",
        rewrite: "$0.leading_zeros()",
        receiver_ty: Some("u64"),
    },
    RetiredItem {
        path: "std::math::bits::trailing_zeros",
        rewrite: "$0.trailing_zeros()",
        receiver_ty: Some("u64"),
    },
    RetiredItem {
        path: "std::option::and_then",
        rewrite: "$0.and_then($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::option::expect",
        rewrite: "$0.expect($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::option::filter",
        rewrite: "$0.filter($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::option::flatten",
        rewrite: "$0.flatten($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::option::is_none",
        rewrite: "$0.is_none($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::option::is_none_or",
        rewrite: "$0.is_none_or($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::option::is_some",
        rewrite: "$0.is_some($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::option::is_some_and",
        rewrite: "$0.is_some_and($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::option::iter",
        rewrite: "$0.iter($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::option::map",
        rewrite: "$0.map($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::option::map_or",
        rewrite: "$0.map_or($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::option::map_or_else",
        rewrite: "$0.map_or_else($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::option::ok_or",
        rewrite: "$0.ok_or($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::option::ok_or_else",
        rewrite: "$0.ok_or_else($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::option::or",
        rewrite: "$0.or($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::option::or_else",
        rewrite: "$0.or_else($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::option::unwrap",
        rewrite: "$0.unwrap($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::option::unwrap_or",
        rewrite: "$0.unwrap_or($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::option::unwrap_or_else",
        rewrite: "$0.unwrap_or_else($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::option::zip",
        rewrite: "$0.zip($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::result::and_then",
        rewrite: "$0.and_then($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::result::err",
        rewrite: "$0.err($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::result::is_err",
        rewrite: "$0.is_err($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::result::is_err_and",
        rewrite: "$0.is_err_and($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::result::is_ok",
        rewrite: "$0.is_ok($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::result::is_ok_and",
        rewrite: "$0.is_ok_and($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::result::map",
        rewrite: "$0.map($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::result::map_err",
        rewrite: "$0.map_err($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::result::map_or",
        rewrite: "$0.map_or($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::result::map_or_else",
        rewrite: "$0.map_or_else($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::result::ok",
        rewrite: "$0.ok($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::result::or_else",
        rewrite: "$0.or_else($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::result::unwrap_or",
        rewrite: "$0.unwrap_or($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::result::unwrap_or_else",
        rewrite: "$0.unwrap_or_else($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::sort::binary_search",
        rewrite: "$0.binary_search($rest).ok()",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::sort::partition_point",
        rewrite: "$0.partition_point($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::sort::sort_stable",
        rewrite: "({ let mut sorted = $0; sorted.sort(); sorted })",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strconv::format_f64",
        rewrite: "$0.to_string()",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strconv::format_i64",
        rewrite: "$0.to_string()",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::byte_at",
        rewrite: "$0.byte_at($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::byte_len",
        rewrite: "$0.byte_len($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::bytes",
        rewrite: "$0.bytes($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::center",
        rewrite: "$0.center($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::chars",
        rewrite: "$0.chars($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::contains",
        rewrite: "$0.contains($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::contains_any",
        rewrite: "$0.contains_any($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::count",
        rewrite: "$0.count($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::ends_with",
        rewrite: "$0.ends_with($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::equal_fold",
        rewrite: "$0.equal_fold($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::find",
        rewrite: "$0.find($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::find_any",
        rewrite: "$0.find_any($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::join",
        rewrite: "$0.join($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::lines",
        rewrite: "$0.lines($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::pad_left",
        rewrite: "$0.pad_left($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::pad_right",
        rewrite: "$0.pad_right($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::repeat",
        rewrite: "$0.repeat($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::replace",
        rewrite: "$0.replace($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::replacen",
        rewrite: "$0.replacen($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::rfind",
        rewrite: "$0.rfind($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::rfind_any",
        rewrite: "$0.rfind_any($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::rsplit_once",
        rewrite: "$0.rsplit_once($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::slice",
        rewrite: "$0.slice($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::split",
        rewrite: "$0.split($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::split_once",
        rewrite: "$0.split_once($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::split_whitespace",
        rewrite: "$0.split_whitespace($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::splitn",
        rewrite: "$0.splitn($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::starts_with",
        rewrite: "$0.starts_with($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::strip_prefix",
        rewrite: "$0.strip_prefix($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::strip_suffix",
        rewrite: "$0.strip_suffix($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::substring",
        rewrite: "$0.substring($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::to_bool",
        rewrite: "$0.to_bool($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::to_f32",
        rewrite: "$0.to_f32($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::to_f64",
        rewrite: "$0.to_f64($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::to_i128",
        rewrite: "$0.to_i128($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::to_i16",
        rewrite: "$0.to_i16($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::to_i32",
        rewrite: "$0.to_i32($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::to_i64",
        rewrite: "$0.to_i64($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::to_i8",
        rewrite: "$0.to_i8($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::to_lowercase",
        rewrite: "$0.to_lowercase($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::to_title",
        rewrite: "$0.to_title($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::to_u128",
        rewrite: "$0.to_u128($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::to_u16",
        rewrite: "$0.to_u16($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::to_u32",
        rewrite: "$0.to_u32($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::to_u64",
        rewrite: "$0.to_u64($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::to_u8",
        rewrite: "$0.to_u8($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::to_uppercase",
        rewrite: "$0.to_uppercase($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::trim",
        rewrite: "$0.trim($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::trim_end",
        rewrite: "$0.trim_end($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::trim_end_matches",
        rewrite: "$0.trim_end_matches($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::trim_matches",
        rewrite: "$0.trim_matches($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::trim_start",
        rewrite: "$0.trim_start($rest)",
        receiver_ty: None,
    },
    RetiredItem {
        path: "std::strings::trim_start_matches",
        rewrite: "$0.trim_start_matches($rest)",
        receiver_ty: None,
    },
];

/// The [`RETIRED_ITEMS`] entry for `path`.
#[must_use]
pub fn retired_item(path: &str) -> Option<&'static RetiredItem> {
    RETIRED_ITEMS.iter().find(|item| item.path == path)
}
