//! `as` conversions that can change the value they convert.
//!
//! `as` keeps the low bits of an integer that does not fit its target and
//! saturates a float, without a word. A cast is reported when the values its
//! operand can hold do not all fit the target: a narrowing integer cast, a
//! signed and unsigned swap, a float to an integer, a `char` to an integer
//! too narrow for it, or an integer wider than a byte to a `char`. A cast the
//! operand's own form keeps in range is not: a literal, a mask, a remainder,
//! a shift, or a `clamp` with literal bounds, and for a float one that is
//! both rounded and clamped.

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};

use gossamer_ast::visitor::{Visitor, walk_expr, walk_pattern};
use gossamer_ast::{
    BinaryOp, Block, Expr, ExprKind, ItemKind, Literal, Pattern, PatternKind, RangeKind,
    SourceFile, StmtKind, UnaryOp,
};
use gossamer_lex::Span;

use crate::context::TyCtxt;
use crate::table::TypeTable;
use crate::ty::{FloatTy, IntTy, Ty, TyKind};

/// The lint these findings belong to.
pub const LOSSY_CAST_LINT: &str = "lossy_cast";

/// One `as` conversion that can change its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LossyCast {
    /// The cast.
    pub span: Span,
    /// The headline.
    pub title: String,
    /// The explicit spellings to use instead.
    pub help: String,
}

/// Every `as` conversion in `sf` that can change the value it converts.
#[must_use]
pub fn find_lossy_casts(sf: &SourceFile, table: &TypeTable, tcx: &TyCtxt) -> Vec<LossyCast> {
    let mut finder = Finder {
        table,
        tcx,
        consts: literal_consts(sf),
        statics: static_names(sf),
        stable: None,
        params: Vec::new(),
        facts: HashMap::new(),
        out: Vec::new(),
    };
    finder.visit_source_file(sf);
    finder.out
}

/// The file's top-level statics, whose values can change between a check
/// and a cast.
fn static_names(sf: &SourceFile) -> HashSet<String> {
    sf.items
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::Static(decl) => Some(decl.name.name.clone()),
            _ => None,
        })
        .collect()
}

/// The names in a function body whose value cannot change once bound: bound
/// at most once in the body (a parameter is bound outside it), never assigned,
/// and never lent as `&mut`. A condition on one of them still holds wherever
/// it is known to have been true.
fn stable_names(body: &Expr, params: &[String], statics: &HashSet<String>) -> HashSet<String> {
    #[derive(Default)]
    struct Uses {
        bound: HashMap<String, u32>,
        mentioned: HashSet<String>,
        changed: HashSet<String>,
    }
    impl Visitor for Uses {
        fn visit_pattern(&mut self, pattern: &Pattern) {
            if let PatternKind::Ident { name, .. } = &pattern.kind {
                *self.bound.entry(name.name.clone()).or_default() += 1;
            }
            walk_pattern(self, pattern);
        }
        fn visit_expr(&mut self, expr: &Expr) {
            match &expr.kind {
                ExprKind::Path(_) => {
                    if let Some(name) = single_name(expr) {
                        self.mentioned.insert(name.to_string());
                    }
                }
                ExprKind::Assign { place, .. } => {
                    if let Some(name) = single_name(place) {
                        self.changed.insert(name.to_string());
                    }
                }
                ExprKind::Unary {
                    op: UnaryOp::RefMut,
                    operand,
                } => {
                    if let Some(name) = single_name(operand) {
                        self.changed.insert(name.to_string());
                    }
                }
                _ => {}
            }
            walk_expr(self, expr);
        }
    }
    let mut uses = Uses::default();
    for param in params {
        *uses.bound.entry(param.clone()).or_default() += 1;
    }
    uses.visit_expr(body);
    uses.mentioned
        .into_iter()
        .filter(|name| {
            uses.bound.get(name).copied().unwrap_or(0) <= 1
                && !uses.changed.contains(name)
                && !statics.contains(name)
        })
        .collect()
}

/// The name a one-segment path expression reads.
fn single_name(expr: &Expr) -> Option<&str> {
    let ExprKind::Path(path) = &expr.kind else {
        return None;
    };
    match path.segments.as_slice() {
        [segment] => Some(segment.name.name.as_str()),
        _ => None,
    }
}

/// Whether running `branch` never reaches its end: it returns, breaks,
/// continues, or panics as its last step.
fn always_leaves(branch: &Expr) -> bool {
    let ExprKind::Block(block) = &branch.kind else {
        return leaves(branch);
    };
    let last = block.tail.as_deref().or_else(|| {
        block.stmts.last().and_then(|stmt| match &stmt.kind {
            StmtKind::Expr { expr, .. } => Some(&**expr),
            _ => None,
        })
    });
    last.is_some_and(leaves)
}

fn leaves(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Return(_) | ExprKind::Break { .. } | ExprKind::Continue { .. } => true,
        ExprKind::Call { callee, .. } => matches!(
            &callee.kind,
            ExprKind::Path(path) if path.segments.last().is_some_and(|segment| {
                matches!(segment.name.name.as_str(), "panic" | "unreachable" | "exit" | "abort")
            })
        ),
        ExprKind::Block(_) => always_leaves(expr),
        _ => false,
    }
}

/// The greatest value of a range: an `i128`, or `u128::MAX`, the one bound
/// of an integer type no `i128` holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Top {
    Value(i128),
    U128Max,
}

/// 2^127, exact: a power of two converts to `f64` without rounding.
#[allow(
    clippy::cast_precision_loss,
    reason = "a power of two is exact in every float type"
)]
const TWO_POW_127: f64 = (1u128 << 127) as f64;

/// 2^128, past `u128::MAX`: doubling a power of two is exact. `powi` would
/// not do: its precision is unspecified, and the bounds must be exact.
const TWO_POW_128: f64 = TWO_POW_127 * 2.0;

impl Top {
    #[allow(
        clippy::cast_precision_loss,
        reason = "the bounds are compared as floats"
    )]
    fn as_f64(self) -> f64 {
        match self {
            Top::Value(v) => v as f64,
            Top::U128Max => u128::MAX as f64,
        }
    }

    /// The integer past this one as a float: a power of two for every type's
    /// greatest value, exact in every float type.
    #[allow(
        clippy::cast_precision_loss,
        reason = "the integer past a type's greatest value is a power of two"
    )]
    fn past_as_f64(self) -> f64 {
        match self {
            Top::Value(v) => v.checked_add(1).map_or(TWO_POW_127, |p| p as f64),
            Top::U128Max => TWO_POW_128,
        }
    }

    fn shr(self, k: u32) -> Top {
        match self {
            Top::Value(v) => Top::Value(v >> k),
            Top::U128Max => i128::try_from(u128::MAX >> k).map_or(Top::U128Max, Top::Value),
        }
    }

    fn render(self) -> String {
        match self {
            Top::Value(v) => render_bound(v),
            Top::U128Max => u128::MAX.to_string(),
        }
    }
}

/// An inclusive range of integer values.
type Range = (i128, Top);

const CHAR_RANGE: Range = (0, Top::Value(0x10_FFFF));
/// What `as char` keeps of an integer: its low byte.
const CHAR_TARGET_RANGE: Range = (0, Top::Value(0xFF));

fn int_range(ty: IntTy) -> Range {
    let bits: u32 = match ty {
        IntTy::I8 | IntTy::U8 => 8,
        IntTy::I16 | IntTy::U16 => 16,
        IntTy::I32 | IntTy::U32 => 32,
        IntTy::I64 | IntTy::U64 | IntTy::Isize | IntTy::Usize => 64,
        IntTy::I128 => return (i128::MIN, Top::Value(i128::MAX)),
        IntTy::U128 => return (0, Top::U128Max),
    };
    if ty.is_signed() {
        (
            -(1i128 << (bits - 1)),
            Top::Value((1i128 << (bits - 1)) - 1),
        )
    } else {
        (0, Top::Value((1i128 << bits) - 1))
    }
}

/// The value of an integer literal's text: digits in any radix, with
/// underscores and a type suffix allowed.
pub(crate) fn int_literal_value(text: &str) -> Option<i128> {
    let digits: String = text.chars().filter(|c| *c != '_').collect();
    let (radix, body) = if let Some(rest) = digits.strip_prefix("0x") {
        (16, rest)
    } else if let Some(rest) = digits.strip_prefix("0o") {
        (8, rest)
    } else if let Some(rest) = digits.strip_prefix("0b") {
        (2, rest)
    } else {
        (10, digits.as_str())
    };
    let end = body
        .find(|c: char| !c.is_digit(radix))
        .unwrap_or(body.len());
    i128::from_str_radix(&body[..end], radix).ok()
}

fn float_literal_value(text: &str) -> Option<f64> {
    let digits: String = text.chars().filter(|c| *c != '_').collect();
    let body = digits
        .strip_suffix("f64")
        .or_else(|| digits.strip_suffix("f32"))
        .unwrap_or(&digits);
    body.parse().ok()
}

/// The value of an integer literal, or of a negated one.
pub(crate) fn literal_int(expr: &Expr) -> Option<i128> {
    match &expr.kind {
        ExprKind::Literal(Literal::Int(text)) => int_literal_value(text),
        ExprKind::Unary {
            op: UnaryOp::Neg,
            operand,
        } => literal_int(operand).map(|v| -v),
        _ => None,
    }
}

/// The value of a float literal (or an integer one), or of a negated one.
fn literal_float(expr: &Expr) -> Option<f64> {
    match &expr.kind {
        ExprKind::Literal(Literal::Float(text)) => float_literal_value(text),
        #[allow(
            clippy::cast_precision_loss,
            reason = "a bound written as an integer literal is compared as the float it is"
        )]
        ExprKind::Literal(Literal::Int(text)) => int_literal_value(text).map(|v| v as f64),
        ExprKind::Unary {
            op: UnaryOp::Neg,
            operand,
        } => literal_float(operand).map(|v| -v),
        _ => None,
    }
}

fn render_bound(value: i128) -> String {
    if value < 0 {
        format!("-{}", value.unsigned_abs())
    } else {
        value.to_string()
    }
}

/// The file's top-level integer constants whose value is a literal.
fn literal_consts(sf: &SourceFile) -> HashMap<String, i128> {
    sf.items
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::Const(decl) => {
                literal_int(&decl.value).map(|value| (decl.name.name.clone(), value))
            }
            _ => None,
        })
        .collect()
}

struct Finder<'a> {
    table: &'a TypeTable,
    tcx: &'a TyCtxt,
    consts: HashMap<String, i128>,
    statics: HashSet<String>,
    /// The stable names of the function body being walked (see
    /// [`stable_names`]), `None` outside one.
    stable: Option<HashSet<String>>,
    /// Names the parameters visited since the last body bind, which a walk
    /// reaches just before that function's body.
    params: Vec<String>,
    /// What the conditions around the walk's position say of stable names:
    /// an inclusive lower and upper bound, either of which may be unknown.
    facts: HashMap<String, (Option<i128>, Option<i128>)>,
    out: Vec<LossyCast>,
}

impl Finder<'_> {
    fn kind(&self, ty: Ty) -> Option<&TyKind> {
        let mut ty = ty;
        loop {
            match self.tcx.kind(ty)? {
                TyKind::Ref { inner, .. } => ty = *inner,
                kind => return Some(kind),
            }
        }
    }

    fn int_of(&self, expr: &Expr) -> Option<IntTy> {
        match self.kind(self.table.get(expr.id)?)? {
            TyKind::Int(int) => Some(*int),
            _ => None,
        }
    }

    /// The values an integer expression of type `ty` can take, narrowed by
    /// what its own form shows.
    fn value_range(&self, expr: &Expr, ty: IntTy) -> Range {
        let whole = int_range(ty);
        if let Some(value) = literal_int(expr) {
            return (value, Top::Value(value));
        }
        if let Some(known) = self.named_constant(expr) {
            return known;
        }
        let whole = match single_name(expr).and_then(|name| self.facts.get(name)) {
            Some(&(lo, hi)) => {
                let lo = lo.map_or(whole.0, |lo| lo.max(whole.0));
                let hi = hi.map_or(whole.1, |hi| whole.1.min(Top::Value(hi)));
                (lo, hi)
            }
            None => whole,
        };
        let narrowed = match &expr.kind {
            ExprKind::Binary { op, lhs, rhs } => match op {
                BinaryOp::BitAnd => literal_int(rhs)
                    .or_else(|| literal_int(lhs))
                    .filter(|mask| *mask >= 0)
                    .map(|mask| (0, Top::Value(mask))),
                BinaryOp::Rem => literal_int(rhs).filter(|n| *n > 0).map(|n| {
                    if whole.0 < 0 {
                        (-(n - 1), Top::Value(n - 1))
                    } else {
                        (0, Top::Value(n - 1))
                    }
                }),
                BinaryOp::Shr if whole.0 >= 0 => literal_int(rhs)
                    .and_then(|k| u32::try_from(k).ok())
                    .filter(|k| *k < 128)
                    .map(|k| (0, whole.1.shr(k))),
                _ => None,
            },
            ExprKind::MethodCall { name, args, .. } if name.name == "clamp" => {
                match (
                    args.first().and_then(literal_int),
                    args.get(1).and_then(literal_int),
                ) {
                    (Some(lo), Some(hi)) if lo <= hi => Some((lo, Top::Value(hi))),
                    _ => None,
                }
            }
            ExprKind::Cast { value, .. } => self.int_of(value).map(int_range),
            _ => None,
        };
        narrowed.map_or(whole, |(lo, hi)| (lo.max(whole.0), hi.min(whole.1)))
    }

    /// The value of a named integer constant: an integer type's `MIN` or
    /// `MAX`, or a top-level `const` the file sets to a literal.
    fn named_constant(&self, expr: &Expr) -> Option<Range> {
        let ExprKind::Path(path) = &expr.kind else {
            return None;
        };
        match path.segments.as_slice() {
            [name] => self
                .consts
                .get(&name.name.name)
                .map(|value| (*value, Top::Value(*value))),
            [owner, bound] => {
                let (lo, hi) = int_range(IntTy::from_name(&owner.name.name)?);
                match bound.name.name.as_str() {
                    "MIN" => Some((lo, Top::Value(lo))),
                    // `u128::MAX` is the one value no `i128` holds, so its
                    // lower bound is the largest one that does.
                    "MAX" => Some(match hi {
                        Top::Value(value) => (value, hi),
                        Top::U128Max => (i128::MAX, hi),
                    }),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    /// Whether a float operand is rounded and clamped into `target` by its
    /// own method chain: a `clamp` with literal bounds inside the target's
    /// range, and one of `round`, `floor`, `ceil`, or `trunc`.
    fn float_spelled_in_range(&self, expr: &Expr, target: Range) -> bool {
        let mut rounded = false;
        let mut clamped = false;
        let mut cur = expr;
        loop {
            if let Some(value) = literal_float(cur) {
                #[allow(
                    clippy::cast_precision_loss,
                    reason = "the target's bounds are compared as floats"
                )]
                let fits =
                    value.fract() == 0.0 && value >= target.0 as f64 && value <= target.1.as_f64();
                return fits || (rounded && clamped);
            }
            let ExprKind::MethodCall {
                receiver,
                name,
                args,
                ..
            } = &cur.kind
            else {
                return rounded && clamped;
            };
            match name.name.as_str() {
                "round" | "floor" | "ceil" | "trunc" => rounded = true,
                "clamp" => {
                    #[allow(
                        clippy::cast_precision_loss,
                        reason = "the target's bounds are compared as floats"
                    )]
                    if let (Some(lo), Some(hi)) = (
                        args.first().and_then(literal_float),
                        args.get(1).and_then(literal_float),
                    ) && lo >= target.0 as f64
                        && hi <= target.1.as_f64()
                    {
                        clamped = true;
                    }
                }
                _ => {}
            }
            cur = receiver;
        }
    }

    /// The run-time test `cast` needs, with the warning that names it, or
    /// `None` when the operand provably fits or the cast cannot change it.
    fn needed_check(&self, cast: &Expr, value: &Expr) -> Option<(CastCheck, String, String)> {
        let from = self.kind(self.table.get(value.id)?)?.clone();
        let to = self.kind(self.table.get(cast.id)?)?.clone();
        match (&from, &to) {
            (TyKind::Int(source), TyKind::Int(target)) => {
                let check = int_check(self.value_range(value, *source), int_range(*target))?;
                let (source, target) = (source.as_str(), target.as_str());
                let range = int_range_text(int_range(to_int(&to)?));
                Some((
                    check,
                    format!("this `as` panics when the `{source}` value does not fit `{target}`"),
                    format!(
                        "say what a value that does not fit becomes: `v.try_into()` answers `Err`, `v as% {target}` keeps its low bits, `v.clamp({range}) as {target}` saturates"
                    ),
                ))
            }
            (TyKind::Float(source), TyKind::Int(target)) => {
                let target_range = int_range(*target);
                if self.float_spelled_in_range(value, target_range) {
                    return None;
                }
                let check = float_check(*source, target_range);
                let (source, target) = (source.as_str(), target.as_str());
                let range = int_range_text(target_range).replace(", ", ".0, ") + ".0";
                Some((
                    check,
                    format!(
                        "this `as` panics when the `{source}` value is NaN or past the range of `{target}`"
                    ),
                    format!(
                        "say what such a value becomes: `x as% {target}` saturates and reads NaN as 0, `x.round().clamp({range}) as {target}` rounds and saturates"
                    ),
                ))
            }
            (TyKind::Char, TyKind::Int(target)) => {
                let check = int_check(CHAR_RANGE, int_range(*target))?;
                let target = target.as_str();
                Some((
                    CastCheck::Char {
                        greatest: match check {
                            CastCheck::Int { greatest, .. } => {
                                u32::try_from(greatest.unwrap_or(0)).unwrap_or(0)
                            }
                            _ => 0,
                        },
                    },
                    format!("this `as` panics when the character does not fit `{target}`"),
                    format!(
                        "`c as u32` holds every character; `c as% {target}` keeps its low bits"
                    ),
                ))
            }
            (TyKind::Int(source), TyKind::Char) => {
                let check = int_check(self.value_range(value, *source), CHAR_TARGET_RANGE)?;
                Some((
                    check,
                    format!(
                        "this `as` panics when the `{}` value is past `\\u{{FF}}`",
                        source.as_str()
                    ),
                    "`char::from_u32(v)` answers `None` for a value that names no character; `v as% char` keeps its low byte".to_string(),
                ))
            }
            _ => None,
        }
    }

    fn check_cast(&mut self, cast: &Expr, value: &Expr) {
        if let Some((_, title, help)) = self.needed_check(cast, value) {
            self.out.push(LossyCast {
                span: cast.span,
                title,
                help,
            });
        }
    }
}

fn to_int(kind: &TyKind) -> Option<IntTy> {
    match kind {
        TyKind::Int(int) => Some(*int),
        _ => None,
    }
}

fn int_range_text(range: Range) -> String {
    format!("{}, {}", render_bound(range.0), range.1.render())
}

/// The bounds a value in `values` must be tested against to fit `target`,
/// or `None` when every such value fits.
fn int_check(values: Range, target: Range) -> Option<CastCheck> {
    let least = (values.0 < target.0).then_some(target.0);
    // Nothing lies past `u128::MAX`, so a greatest worth testing is an `i128`.
    let greatest = match target.1 {
        Top::Value(top) if values.1 > target.1 => Some(top),
        _ => None,
    };
    (least.is_some() || greatest.is_some()).then_some(CastCheck::Int { least, greatest })
}

/// The test a float of type `source` passes when it truncates to a value
/// `target` holds, which `as` and `try_into` share.
#[must_use]
pub fn float_to_int_check(source: FloatTy, target: IntTy) -> CastCheck {
    float_check(source, int_range(target))
}

/// The test a float of type `source` passes when it truncates to a value in
/// `target`: above the integer below the least, or at the least where that
/// integer is no `source` value, and below the integer past the greatest.
/// NaN fails both comparisons.
fn float_check(source: FloatTy, target: Range) -> CastCheck {
    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        reason = "each bound is tested for whether the float type holds it exactly"
    )]
    let exact = |value: i128| match source {
        FloatTy::F32 => (value as f32) as i128 == value,
        FloatTy::F64 => (value as f64) as i128 == value,
    };
    // `i128::MIN` has no integer below it in `i128`; it is a power of two, so
    // every float type holds it and the least is tested inclusively.
    let below = target.0.checked_sub(1).filter(|&below| exact(below));
    #[allow(
        clippy::cast_precision_loss,
        reason = "the bounds are written as float literals of the source type"
    )]
    let (least, least_inclusive) = match below {
        Some(below) => (below as f64, false),
        None => (target.0 as f64, true),
    };
    let past = target.1.past_as_f64();
    CastCheck::Float {
        least,
        least_inclusive,
        past,
    }
}

/// The test an `as` runs before it converts, so a value the target cannot
/// hold panics rather than changing.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CastCheck {
    /// An integer (or a `char` read as one) compared in its own type with
    /// the target's least and greatest values, each where the operand can
    /// pass it.
    Int {
        /// The least value the target holds, when the operand can be below it.
        least: Option<i128>,
        /// The greatest value the target holds, when the operand can be above it.
        greatest: Option<i128>,
    },
    /// A float compared in its own type: above (or at) `least` and below
    /// `past`.
    Float {
        /// The lower bound.
        least: f64,
        /// Whether the lower bound itself passes.
        least_inclusive: bool,
        /// The exclusive upper bound.
        past: f64,
    },
    /// A `char` whose scalar value must be at most `greatest`.
    Char {
        /// The greatest scalar value the target holds.
        greatest: u32,
    },
}

/// The test the plain `as` conversion `cast` runs before converting, or
/// `None` when the operand provably fits. An `as%` conversion runs none.
#[must_use]
pub fn cast_check(cast: &Expr, table: &TypeTable, tcx: &TyCtxt) -> Option<CastCheck> {
    let ExprKind::Cast {
        value,
        wrapping: false,
        ..
    } = &cast.kind
    else {
        return None;
    };
    let finder = Finder {
        table,
        tcx,
        consts: HashMap::new(),
        statics: HashSet::new(),
        stable: None,
        params: Vec::new(),
        facts: HashMap::new(),
        out: Vec::new(),
    };
    finder.needed_check(cast, value).map(|(check, _, _)| check)
}

/// The values an integer expression can take, narrowed by what its own
/// form shows (a literal, a mask, a remainder, a shift, a literal `clamp`),
/// or `None` when it is not an integer.
pub(crate) fn int_value_range(expr: &Expr, table: &TypeTable, tcx: &TyCtxt) -> Option<(i128, Top)> {
    let finder = Finder {
        table,
        tcx,
        consts: HashMap::new(),
        statics: HashSet::new(),
        stable: None,
        params: Vec::new(),
        facts: HashMap::new(),
        out: Vec::new(),
    };
    let ty = finder.int_of(expr)?;
    Some(finder.value_range(expr, ty))
}

impl Finder<'_> {
    /// The integer value of a bound in a condition: a literal or a named
    /// constant of one value.
    fn bound_value(&self, expr: &Expr) -> Option<i128> {
        let expr = match &expr.kind {
            ExprKind::Unary {
                op: UnaryOp::RefShared,
                operand,
            } => operand,
            _ => expr,
        };
        literal_int(expr).or_else(|| match self.named_constant(expr)? {
            (lo, Top::Value(hi)) if lo == hi => Some(lo),
            _ => None,
        })
    }

    /// The stable name `expr` reads, if any.
    fn stable_name<'e>(&self, expr: &'e Expr) -> Option<&'e str> {
        let expr = match &expr.kind {
            ExprKind::Unary {
                op: UnaryOp::RefShared,
                operand,
            } => operand,
            _ => expr,
        };
        let name = single_name(expr)?;
        self.stable.as_ref()?.contains(name).then_some(name)
    }

    fn narrow(&mut self, name: &str, lo: Option<i128>, hi: Option<i128>) {
        let fact = self.facts.entry(name.to_string()).or_insert((None, None));
        if let Some(lo) = lo {
            fact.0 = Some(fact.0.map_or(lo, |known| known.max(lo)));
        }
        if let Some(hi) = hi {
            fact.1 = Some(fact.1.map_or(hi, |known| known.min(hi)));
        }
    }

    /// Records what `cond` evaluating to `truth` says of stable names.
    fn assume(&mut self, cond: &Expr, truth: bool) {
        match &cond.kind {
            ExprKind::Binary {
                op: BinaryOp::And,
                lhs,
                rhs,
            } if truth => {
                self.assume(lhs, true);
                self.assume(rhs, true);
            }
            ExprKind::Binary {
                op: BinaryOp::Or,
                lhs,
                rhs,
            } if !truth => {
                self.assume(lhs, false);
                self.assume(rhs, false);
            }
            ExprKind::Unary {
                op: UnaryOp::Not,
                operand,
            } => self.assume(operand, !truth),
            ExprKind::Binary { op, lhs, rhs } => {
                let (name, op, value) = match (
                    self.stable_name(lhs),
                    self.bound_value(rhs),
                    self.stable_name(rhs),
                    self.bound_value(lhs),
                ) {
                    (Some(name), Some(value), _, _) => (name, *op, value),
                    (_, _, Some(name), Some(value)) => {
                        let flipped = match op {
                            BinaryOp::Lt => BinaryOp::Gt,
                            BinaryOp::Le => BinaryOp::Ge,
                            BinaryOp::Gt => BinaryOp::Lt,
                            BinaryOp::Ge => BinaryOp::Le,
                            other => *other,
                        };
                        (name, flipped, value)
                    }
                    _ => return,
                };
                let op = if truth {
                    op
                } else {
                    match op {
                        BinaryOp::Lt => BinaryOp::Ge,
                        BinaryOp::Le => BinaryOp::Gt,
                        BinaryOp::Gt => BinaryOp::Le,
                        BinaryOp::Ge => BinaryOp::Lt,
                        BinaryOp::Eq => BinaryOp::Ne,
                        BinaryOp::Ne => BinaryOp::Eq,
                        _ => return,
                    }
                };
                match op {
                    BinaryOp::Lt => self.narrow(name, None, value.checked_sub(1)),
                    BinaryOp::Le => self.narrow(name, None, Some(value)),
                    BinaryOp::Gt => self.narrow(name, value.checked_add(1), None),
                    BinaryOp::Ge => self.narrow(name, Some(value), None),
                    BinaryOp::Eq => self.narrow(name, Some(value), Some(value)),
                    _ => {}
                }
            }
            ExprKind::MethodCall {
                receiver,
                name,
                args,
                ..
            } if truth && name.name == "contains" && args.len() == 1 => {
                let ExprKind::Range {
                    start: Some(start),
                    end: Some(end),
                    kind,
                } = &receiver.kind
                else {
                    return;
                };
                let (Some(value), Some(lo), Some(hi)) = (
                    self.stable_name(&args[0]),
                    self.bound_value(start),
                    self.bound_value(end),
                ) else {
                    return;
                };
                let hi = match kind {
                    RangeKind::Inclusive => Some(hi),
                    RangeKind::Exclusive => hi.checked_sub(1),
                };
                self.narrow(value, Some(lo), hi);
            }
            _ => {}
        }
    }
}

impl Visitor for Finder<'_> {
    fn visit_expr(&mut self, expr: &Expr) {
        match &expr.kind {
            ExprKind::Cast {
                value,
                wrapping: false,
                ..
            } => {
                self.check_cast(expr, value);
                walk_expr(self, expr);
            }
            // The outermost block is a function body (or a constant's value).
            ExprKind::Block(_) if self.stable.is_none() => {
                let params = std::mem::take(&mut self.params);
                self.stable = Some(stable_names(expr, &params, &self.statics));
                walk_expr(self, expr);
                self.stable = None;
                self.facts.clear();
            }
            ExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.visit_expr(condition);
                let outside = self.facts.clone();
                self.assume(condition, true);
                self.visit_expr(then_branch);
                self.facts.clone_from(&outside);
                if let Some(else_branch) = else_branch {
                    self.assume(condition, false);
                    self.visit_expr(else_branch);
                    self.facts = outside;
                }
            }
            // `for i in lo..hi` keeps `i` within the range in its body.
            ExprKind::For {
                pattern,
                iter,
                body,
                ..
            } => {
                self.visit_pattern(pattern);
                self.visit_expr(iter);
                let outside = self.facts.clone();
                if let PatternKind::Ident { name, .. } = &pattern.kind
                    && self
                        .stable
                        .as_ref()
                        .is_some_and(|stable| stable.contains(&name.name))
                    && let ExprKind::Range {
                        start: Some(start),
                        end: Some(end),
                        kind,
                    } = &iter.kind
                    && let (Some(lo), Some(hi)) = (self.bound_value(start), self.bound_value(end))
                {
                    let hi = match kind {
                        RangeKind::Inclusive => Some(hi),
                        RangeKind::Exclusive => hi.checked_sub(1),
                    };
                    self.narrow(&name.name, Some(lo), hi);
                }
                self.visit_expr(body);
                self.facts = outside;
            }
            ExprKind::While {
                condition, body, ..
            } => {
                self.visit_expr(condition);
                let outside = self.facts.clone();
                self.assume(condition, true);
                self.visit_expr(body);
                self.facts = outside;
            }
            _ => walk_expr(self, expr),
        }
    }

    fn visit_pattern(&mut self, pattern: &Pattern) {
        if self.stable.is_none()
            && let PatternKind::Ident { name, .. } = &pattern.kind
        {
            self.params.push(name.name.clone());
        }
        walk_pattern(self, pattern);
    }

    fn visit_block(&mut self, block: &Block) {
        let outside = self.facts.clone();
        for stmt in &block.stmts {
            self.visit_stmt(stmt);
            // Past an `if` whose body always leaves, its condition is false.
            if let StmtKind::Expr { expr, .. } = &stmt.kind
                && let ExprKind::If {
                    condition,
                    then_branch,
                    else_branch: None,
                } = &expr.kind
                && always_leaves(then_branch)
            {
                self.assume(condition, false);
            }
        }
        if let Some(tail) = &block.tail {
            self.visit_expr(tail);
        }
        self.facts = outside;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_checks_reach_the_full_width_of_128_bit_targets() {
        let CastCheck::Float {
            least,
            least_inclusive,
            past,
        } = float_to_int_check(FloatTy::F64, IntTy::U128)
        else {
            panic!("a float to integer check");
        };
        // 2^128: biased exponent 1023 + 128, zero mantissa.
        let two_pow_128 = f64::from_bits((1023 + 128) << 52);
        assert_eq!((least, least_inclusive, past), (-1.0, false, two_pow_128));
        let CastCheck::Float {
            least,
            least_inclusive,
            past,
        } = float_to_int_check(FloatTy::F64, IntTy::I128)
        else {
            panic!("a float to integer check");
        };
        let two_pow_127 = f64::from_bits((1023 + 127) << 52);
        assert_eq!(
            (least, least_inclusive, past),
            (-two_pow_127, true, two_pow_127)
        );
    }

    #[test]
    fn integer_ranges_hold_every_128_bit_bound() {
        assert_eq!(int_range(IntTy::U128), (0, Top::U128Max));
        assert_eq!(int_range(IntTy::I128), (i128::MIN, Top::Value(i128::MAX)));
        assert_eq!(
            int_check(int_range(IntTy::U128), int_range(IntTy::I128)),
            Some(CastCheck::Int {
                least: None,
                greatest: Some(i128::MAX)
            })
        );
        assert_eq!(
            int_check(int_range(IntTy::I128), int_range(IntTy::U128)),
            Some(CastCheck::Int {
                least: Some(0),
                greatest: None
            })
        );
        assert_eq!(
            int_check(int_range(IntTy::U64), int_range(IntTy::U128)),
            None
        );
        assert_eq!(Top::U128Max.shr(1), Top::Value(i128::MAX));
        assert_eq!(
            int_range_text(int_range(IntTy::U128)),
            format!("0, {}", u128::MAX)
        );
    }
}
