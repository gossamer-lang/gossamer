//! Landing pads for bodies that register deferred expressions.
//!
//! MIR gives such a body two pad blocks, reached from a probe switch at
//! entry: a cleanup pad that runs the pending expressions of the region the
//! fault left (MIR's `__gos_unwind_region` local) and resumes unwinding, and
//! a note pad that records a panic one of those expressions raised and goes
//! on with the next. Here the probe's edge is dropped and every call in the
//! body is given an edge to a pad.
//!
//! A call in a pad's own code is a catching call: the runtime makes it
//! through a thunk under `catch_unwind`, which ends the nested panic as Rust
//! expects, and the call answers whether one unwound, on which the code
//! branches to the note pad. A call in the body's own code is an `invoke`
//! whose unwind edge reaches the cleanup pad's `landingpad`, where the
//! unwinder is DWARF-based. Windows unwinds Rust panics through SEH, whose
//! landing pads Rust's personality does not serve, so there those calls are
//! catching calls too and the pad resumes the fault the runtime holds.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use gossamer_mir::{Body, Local, Operand};

use super::{BuildError, Lowerer, declare_rt};

/// The alloca holding the exception a cleanup pad caught, for `resume`.
pub(crate) const EXCEPTION_SLOT: &str = "%gos.unwind.exc";

/// The alloca a catching call passes its callee, arguments, and results in.
const CATCHING_BUFFER: &str = "%gos.unwind.ctx";

/// The runtime call that runs a landing pad's thunk, catching its fault.
const TRY_CALL_IN_PAD: &str = "gos_rt_unwind_try_call_in_pad";

/// The runtime calls that keep the frame record a panic report reads. They are
/// `extern "C"`, which no panic unwinds out of, so none needs an edge to a pad.
const FRAME_LINE_CALLS: &[&str] = &[
    "gos_rt_stack_push",
    "gos_rt_stack_pop",
    "gos_rt_stack_set_line",
];

/// The label of the pad a fault in a site pad's release lands in.
const SITE_NOTE_PAD: &str = "gos.pad.note";

/// The bytes each value takes in a catching call's buffer, enough for any
/// scalar, carrier, or vector a call passes.
const SLOT_BYTES: usize = 16;

/// How a body's own calls reach its cleanup pad.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PadEntry {
    /// Through an `invoke` and the pad's `landingpad`.
    Landing,
    /// Through a catching call and a branch.
    Catching,
}

impl PadEntry {
    /// The entry the target unwinds Rust panics through.
    pub(crate) fn for_target() -> Self {
        // `GOS_LLVM_UNWIND=catching` selects the Windows lowering on any
        // target, so it can be run where SEH is not available.
        let forced = std::env::var("GOS_LLVM_UNWIND").is_ok_and(|value| value == "catching");
        if forced || crate::emit::target_is_windows() {
            Self::Catching
        } else {
            Self::Landing
        }
    }
}

/// Where a body's landing pads are.
#[derive(Debug, Clone)]
pub(crate) struct UnwindPlan {
    /// The local the entry probe switches on.
    pub(crate) probe: Local,
    /// The block a fault in the body's own code lands in.
    pub(crate) cleanup_pad: u32,
    /// The block a fault in a pad's code lands in.
    pub(crate) note_pad: u32,
    /// The blocks a pad's code runs in, the pads included.
    pub(crate) pad_code: HashSet<u32>,
    /// How the body's own calls reach the cleanup pad.
    pub(crate) entry: PadEntry,
    /// The blocks whose calls need no pad.
    pub(crate) quiet_blocks: HashSet<u32>,
    /// The release chain a call with a known set of pending releases skips
    /// straight into, when the body's pads have the shape that allows it.
    pub(crate) sites: Option<SitePads>,
}

/// The release chain of a body whose pads run no deferred expressions.
///
/// MIR's pads test one bit per release against bitmask locals the body's code
/// writes before each call. A call whose masks are constants where it is made
/// unwinds instead to a pad of its own that gives back exactly the releases
/// those bits name, so no other call's values are kept for its pad.
#[derive(Debug, Clone)]
pub(crate) struct SitePads {
    /// The alloca of each mask word, then of the deferred-region local when
    /// the body has one.
    tracked: Vec<String>,
    /// How many of `tracked` are mask words.
    words: usize,
    /// The region values whose deferred expressions the cleanup pad runs; a
    /// call in any other region has nothing deferred pending.
    region_arms: Vec<i128>,
    /// Each release in chain order: its word, its bit, and the block making it.
    releases: Vec<(usize, u64, u32)>,
    /// The block the chain ends in.
    tail: u32,
    /// The constant each tracked local holds on entry to a block of the
    /// body's own code, where every path agrees.
    entry: HashMap<u32, Vec<Option<i128>>>,
}

impl SitePads {
    /// The chain of `body`, when its pads go straight to it: the cleanup and
    /// note pads both continue at the dispatch block, which copies the masks
    /// and clears them, and every link tests one bit and makes one release.
    fn of(body: &Body, cleanup_pad: u32, note_pad: u32) -> Option<Self> {
        use gossamer_mir::{BinOp, ConstValue, Rvalue, StatementKind, Terminator};
        let named = |name: &str| {
            body.locals.iter().position(|decl| {
                decl.debug_name
                    .as_ref()
                    .is_some_and(|ident| ident.name == name)
            })
        };
        let words: Vec<(usize, usize)> = (0..)
            .map_while(|w| {
                let mask = named(&format!("{}_{w}", gossamer_mir::UNWIND_RELEASES_NAME))?;
                let chosen = named(&format!(
                    "{}_chosen_{w}",
                    gossamer_mir::UNWIND_RELEASES_NAME
                ))?;
                Some((mask, chosen))
            })
            .collect();
        if words.is_empty() {
            return None;
        }
        let region = named(gossamer_mir::UNWIND_REGION_NAME);
        // The block an empty chain of `Goto`s from `block` reaches.
        let through = |mut block: u32| {
            for _ in 0..body.blocks.len() {
                let found = body.blocks.get(block as usize)?;
                match found.terminator {
                    Terminator::Goto { target } if found.stmts.is_empty() => {
                        block = target.as_u32();
                    }
                    _ => return Some(block),
                }
            }
            None
        };
        // Where a pad goes for a region with nothing deferred, and the
        // regions it runs deferred expressions for.
        let pad_default = |pad: u32| -> Option<(u32, Vec<i128>)> {
            let at = through(pad)?;
            match &body.blocks.get(at as usize)?.terminator {
                Terminator::SwitchInt {
                    discriminant: Operand::Copy(place),
                    arms,
                    default,
                } if body.blocks[at as usize].stmts.is_empty()
                    && Some(place.local.0 as usize) == region
                    && place.projection.is_empty() =>
                {
                    Some((
                        through(default.as_u32())?,
                        arms.iter().map(|(v, _)| *v).collect(),
                    ))
                }
                _ => Some((at, Vec::new())),
            }
        };
        let (dispatch, region_arms) = pad_default(cleanup_pad)?;
        let (note_dispatch, note_arms) = pad_default(note_pad)?;
        // A site pad clears the region, so a fault in one of its releases
        // reaches the dispatch through the note pad's default.
        if note_dispatch != dispatch || note_arms.contains(&0) || region_arms.contains(&0) {
            return None;
        }
        let dispatch_block = body.blocks.get(dispatch as usize)?;
        let clears_region = |stmt: &gossamer_mir::Statement| {
            matches!(&stmt.kind, StatementKind::Assign { place, rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))) }
                if Some(place.local.0 as usize) == region && place.projection.is_empty())
        };
        let expected = 2 * words.len() + usize::from(region.is_some());
        let copies = dispatch_block.stmts.len() == expected
            && (region.is_none() || dispatch_block.stmts.last().is_some_and(clears_region))
            && words.iter().enumerate().all(|(w, (mask, chosen))| {
                let copy = &dispatch_block.stmts[2 * w].kind;
                let clear = &dispatch_block.stmts[2 * w + 1].kind;
                matches!(copy, StatementKind::Assign { place, rvalue: Rvalue::Use(Operand::Copy(from)) }
                    if place.local.0 as usize == *chosen && place.projection.is_empty()
                        && from.local.0 as usize == *mask && from.projection.is_empty())
                    && matches!(clear, StatementKind::Assign { place, rvalue: Rvalue::Use(Operand::Const(ConstValue::Int(0))) }
                        if place.local.0 as usize == *mask && place.projection.is_empty())
            });
        if !copies {
            return None;
        }
        let Terminator::Goto { target } = dispatch_block.terminator else {
            return None;
        };
        let mut at = target.as_u32();
        let mut releases = Vec::new();
        for _ in 0..body.blocks.len() {
            let test = body.blocks.get(at as usize)?;
            let link = match (test.stmts.as_slice(), &test.terminator) {
                (
                    [stmt],
                    Terminator::SwitchInt {
                        discriminant: Operand::Copy(tested),
                        arms,
                        default,
                    },
                ) => match (&stmt.kind, arms.as_slice()) {
                    (
                        StatementKind::Assign {
                            place,
                            rvalue:
                                Rvalue::BinaryOp {
                                    op: BinOp::BitAnd,
                                    lhs: Operand::Copy(chosen),
                                    rhs: Operand::Const(ConstValue::Int(bit)),
                                },
                        },
                        [(0, next)],
                    ) if *place == *tested => words
                        .iter()
                        .position(|(_, c)| chosen.local.0 as usize == *c)
                        .map(|word| (word, *bit, next.as_u32(), default.as_u32())),
                    _ => None,
                },
                _ => None,
            };
            let Some((word, bit, next, give)) = link else {
                break;
            };
            let give_block = body.blocks.get(give as usize)?;
            let gives_one = give_block.stmts.len() == 1
                && matches!(give_block.terminator, Terminator::Goto { target } if target.as_u32() == next);
            if !gives_one {
                return None;
            }
            // A mask word is 64 bits; its top bit is written as a negative `i64`.
            releases.push((word, i64::try_from(bit).ok()?.cast_unsigned(), give));
            at = next;
        }
        if releases.is_empty() {
            return None;
        }
        let mut locals: Vec<usize> = words.iter().map(|(mask, _)| *mask).collect();
        locals.extend(region);
        let pad_code = gossamer_mir::UnwindPads::of(body)?.pad_code;
        Some(Self {
            tracked: locals.iter().map(|local| format!("%l{local}")).collect(),
            words: words.len(),
            region_arms,
            releases,
            tail: at,
            entry: entry_constants(body, &locals, &pad_code),
        })
    }

    /// The site key for the tracked values where a call is made: the mask
    /// words, when they are all known and no deferred region is pending.
    fn key(&self, known: &[Option<i128>]) -> Option<Vec<u64>> {
        if let Some(region) = known.get(self.words) {
            let region = (*region)?;
            if self.region_arms.contains(&region) {
                return None;
            }
        }
        known[..self.words]
            .iter()
            .map(|word| word.map(i128::cast_unsigned).map(|w| w as u64))
            .collect()
    }
}

/// The blocks `terminator` may continue in.
pub(super) fn block_successors(
    terminator: &gossamer_mir::Terminator,
) -> Vec<gossamer_mir::BlockId> {
    use gossamer_mir::Terminator;
    match terminator {
        Terminator::Goto { target } | Terminator::Drop { target, .. } => vec![*target],
        Terminator::SwitchInt { arms, default, .. } => arms
            .iter()
            .map(|(_, block)| *block)
            .chain(std::iter::once(*default))
            .collect(),
        Terminator::Call { target, .. } => target.iter().copied().collect(),
        Terminator::Assert { target, .. } => vec![*target],
        Terminator::Return
        | Terminator::Resume
        | Terminator::Unreachable
        | Terminator::Panic { .. } => Vec::new(),
    }
}

/// The constant each of `locals` holds on entry to each block outside
/// `pad_code`, where every path reaching the block agrees on it.
fn entry_constants(
    body: &Body,
    locals: &[usize],
    pad_code: &HashSet<gossamer_mir::BlockId>,
) -> HashMap<u32, Vec<Option<i128>>> {
    use gossamer_mir::{ConstValue, Rvalue, StatementKind, Terminator};
    let slot = |local: gossamer_mir::Local| locals.iter().position(|l| *l == local.0 as usize);
    let step = |state: &mut Vec<Option<i128>>, block: &gossamer_mir::BasicBlock| {
        for stmt in &block.stmts {
            if let StatementKind::Assign { place, rvalue } = &stmt.kind
                && let Some(at) = slot(place.local)
            {
                state[at] = match rvalue {
                    Rvalue::Use(Operand::Const(ConstValue::Int(v)))
                        if place.projection.is_empty() =>
                    {
                        Some(*v)
                    }
                    _ => None,
                };
            }
        }
        if let Terminator::Call { destination, .. } = &block.terminator
            && let Some(at) = slot(destination.local)
        {
            state[at] = None;
        }
    };
    let mut entry: HashMap<u32, Vec<Option<i128>>> = HashMap::new();
    let unknown = vec![None; locals.len()];
    let mut pending = vec![0u32];
    entry.insert(0, unknown.clone());
    while let Some(at) = pending.pop() {
        let Some(block) = body.blocks.get(at as usize) else {
            continue;
        };
        let mut state = entry.get(&at).cloned().unwrap_or_else(|| unknown.clone());
        step(&mut state, block);
        for succ in block_successors(&block.terminator) {
            if pad_code.contains(&succ) {
                continue;
            }
            let id = succ.as_u32();
            let merged = match entry.get(&id) {
                None => state.clone(),
                Some(known) => known
                    .iter()
                    .zip(&state)
                    .map(|(a, b)| if a == b { *a } else { None })
                    .collect(),
            };
            if entry.get(&id) != Some(&merged) {
                entry.insert(id, merged);
                pending.push(id);
            }
        }
    }
    entry
}

impl UnwindPlan {
    /// The pads of `body`, when it has them.
    pub(crate) fn of(body: &Body) -> Option<Self> {
        let pads = gossamer_mir::UnwindPads::of(body)?;
        let entry = PadEntry::for_target();
        let sites = (entry == PadEntry::Landing)
            .then(|| SitePads::of(body, pads.cleanup_pad.as_u32(), pads.note_pad.as_u32()))
            .flatten();
        Some(Self {
            probe: pads.probe,
            cleanup_pad: pads.cleanup_pad.as_u32(),
            note_pad: pads.note_pad.as_u32(),
            pad_code: pads.pad_code.iter().map(|block| block.as_u32()).collect(),
            entry,
            sites,
            quiet_blocks: pads
                .quiet_blocks
                .iter()
                .map(|block| block.as_u32())
                .collect(),
        })
    }
}

impl Lowerer<'_> {
    /// Opens a pad block, when `block` is one.
    pub(crate) fn emit_landing_pad(&mut self, block: u32) {
        let Some(plan) = self.unwind.clone() else {
            return;
        };
        if block == plan.cleanup_pad {
            declare_rt(&mut self.runtime_refs, "gos_rt_unwind_begin");
            if plan.entry == PadEntry::Landing {
                let caught = self.fresh();
                writeln!(self.out, "  {caught} = landingpad {{ ptr, i32 }} cleanup").unwrap();
                writeln!(
                    self.out,
                    "  store {{ ptr, i32 }} {caught}, ptr {EXCEPTION_SLOT}"
                )
                .unwrap();
            }
            writeln!(self.out, "  call void @gos_rt_unwind_begin()").unwrap();
        } else if block == plan.note_pad {
            declare_rt(&mut self.runtime_refs, "gos_rt_unwind_note");
            writeln!(self.out, "  call void @gos_rt_unwind_note()").unwrap();
        }
    }

    /// Lowers `Terminator::Resume`: the frame's pad has run its deferred
    /// expressions, and the fault it caught continues to the callers.
    pub(crate) fn lower_resume(&mut self) {
        declare_rt(&mut self.runtime_refs, "gos_rt_unwind_end");
        writeln!(self.out, "  call void @gos_rt_unwind_end()").unwrap();
        let entry = self
            .unwind
            .as_ref()
            .map_or(PadEntry::Landing, |plan| plan.entry);
        match entry {
            PadEntry::Landing => {
                declare_rt(&mut self.runtime_refs, "gos_rt_unwind_exit_if_pending");
                writeln!(self.out, "  call void @gos_rt_unwind_exit_if_pending()").unwrap();
                let exception = self.fresh();
                writeln!(
                    self.out,
                    "  {exception} = load {{ ptr, i32 }}, ptr {EXCEPTION_SLOT}"
                )
                .unwrap();
                writeln!(self.out, "  resume {{ ptr, i32 }} {exception}").unwrap();
            }
            PadEntry::Catching => {
                declare_rt(&mut self.runtime_refs, "gos_rt_unwind_resume");
                writeln!(self.out, "  call void @gos_rt_unwind_resume()").unwrap();
                writeln!(self.out, "  unreachable").unwrap();
            }
        }
    }

    /// Whether `discriminant` is the entry probe, whose switch lowers to
    /// its default: the pads are reached only by unwinding.
    pub(crate) fn is_unwind_probe(&self, discriminant: &Operand) -> bool {
        matches!(
            (discriminant, &self.unwind),
            (Operand::Copy(place), Some(plan))
                if place.local == plan.probe && place.projection.is_empty()
        )
    }

    /// Gives every call in the lowered body an edge to its pad, recording
    /// the catching thunks and runtime entries the rewritten body uses.
    pub(crate) fn connect_pads(&mut self, plan: &UnwindPlan) -> Result<(), BuildError> {
        // Site pads copy blocks of the release chain; a chain whose lowered
        // code reads a value from outside its own blocks keeps the shared pad.
        let connected = connect_calls(&self.out, plan, plan.sites.as_ref())
            .filter(|connected| connected.sites_usable)
            .or_else(|| connect_calls(&self.out, plan, None))
            .ok_or(BuildError::InternalLoweringBug(
                "a call in a body with landing pads is not in a shape a catching call reads",
            ))?;
        // The locals MIR adds for its own bookkeeping are constants at every
        // call, so they stay values.
        let bookkeeping: HashSet<String> = self
            .body
            .locals
            .iter()
            .enumerate()
            .filter(|(_, decl)| {
                decl.debug_name
                    .as_ref()
                    .is_some_and(|ident| ident.name.starts_with("__gos_unwind"))
            })
            .map(|(index, _)| format!("%l{index}"))
            .collect();
        self.out = give_pad_reads_home_slots(&connected.text, plan, &bookkeeping);
        if connected.catching {
            for helper in ["gos_rt_unwind_try_call", "gos_rt_unwind_try_call_in_pad"] {
                declare_rt(&mut self.runtime_refs, helper);
            }
        }
        self.runtime_refs.extend(connected.thunks);
        Ok(())
    }
}

/// A lowered body with every call connected to its pad.
struct Connected {
    text: String,
    /// The catching thunks the body calls through, as module-level text.
    thunks: Vec<String>,
    /// Whether the body makes any catching call.
    catching: bool,
    /// Whether every site pad's copied blocks read only their own values,
    /// the frame's allocas, and its parameters.
    sites_usable: bool,
}

/// One `call` line, split into the parts a catching call reassembles.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CallLine<'a> {
    /// The value the call defines, as `%name`.
    result: Option<&'a str>,
    /// Everything between `call` and the callee: calling convention, return
    /// attributes, and the return or function type.
    head: &'a str,
    /// The type the call answers, `void` for none.
    ret: &'a str,
    /// The callee, `@name` or `%pointer`.
    callee: &'a str,
    /// Each argument's type with its attributes, and its value.
    args: Vec<(&'a str, &'a str)>,
    /// What follows the argument list before any metadata.
    attrs: &'a str,
    /// The trailing metadata attachments, from `, !` on.
    meta: &'a str,
}

/// The index just past the bracket group opening at `open`, which `text`
/// starts with.
fn close_of(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut quoted = false;
    for (index, ch) in text[open..].char_indices() {
        match ch {
            '"' => quoted = !quoted,
            _ if quoted => {}
            '(' | '{' | '[' | '<' => depth += 1,
            ')' | '}' | ']' | '>' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(open + index + 1);
                }
            }
            _ => {}
        }
    }
    None
}

/// The length of the type `text` starts with.
fn type_len(text: &str) -> Option<usize> {
    match text.chars().next()? {
        '{' | '[' | '<' => close_of(text, 0),
        _ => Some(text.find([' ', ',', ')']).unwrap_or(text.len())),
    }
}

/// Splits `list` at its top-level commas.
fn split_top_level(list: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut quoted = false;
    let mut start = 0;
    for (index, ch) in list.char_indices() {
        match ch {
            '"' => quoted = !quoted,
            _ if quoted => {}
            '(' | '{' | '[' | '<' => depth += 1,
            ')' | '}' | ']' | '>' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(list[start..index].trim());
                start = index + 1;
            }
            _ => {}
        }
    }
    let last = list[start..].trim();
    if !last.is_empty() {
        parts.push(last);
    }
    parts
}

/// The parameter attributes an argument may carry between its type and
/// its value.
const ARG_ATTRIBUTES: &[&str] = &[
    "noundef",
    "nonnull",
    "noalias",
    "nocapture",
    "readonly",
    "writeonly",
    "readnone",
    "signext",
    "zeroext",
    "inreg",
    "returned",
    "nofree",
    "nest",
    "immarg",
    "align",
];

/// Splits one argument into its type with attributes, and its value.
fn split_arg(arg: &str) -> Option<(&str, &str)> {
    let mut end = type_len(arg)?;
    loop {
        let rest = arg[end..].trim_start();
        let offset = arg.len() - rest.len();
        let word_len = rest.find([' ', '(']).unwrap_or(rest.len());
        let word = &rest[..word_len];
        let attribute = ARG_ATTRIBUTES.contains(&word)
            || rest[word_len..].starts_with('(')
                && word.chars().all(|c| c.is_ascii_lowercase() || c == '_');
        if !attribute {
            return Some((arg[..end].trim_end(), rest));
        }
        end = if rest[word_len..].starts_with('(') {
            offset + close_of(rest, word_len)?
        } else if word == "align" {
            let digits = rest[word_len..].trim_start();
            offset + (rest.len() - digits.len()) + digits.find(' ').unwrap_or(digits.len())
        } else {
            offset + word_len
        };
    }
}

impl<'a> CallLine<'a> {
    /// Parses a trimmed `call` line.
    fn parse(line: &'a str) -> Option<Self> {
        let (result, rest) = match line.split_once(" = ") {
            Some((name, rest)) if name.starts_with('%') && !name.contains(' ') => {
                (Some(name), rest)
            }
            _ => (None, line),
        };
        let rest = rest.strip_prefix("tail ").unwrap_or(rest);
        let rest = rest.strip_prefix("call ")?;
        let callee_at = rest.char_indices().find_map(|(index, ch)| {
            if ch != '@' && ch != '%' {
                return None;
            }
            let after = &rest[index + 1..];
            let len = if let Some(quoted) = after.strip_prefix('"') {
                quoted.find('"')? + 2
            } else {
                after
                    .find(|c: char| !(c.is_ascii_alphanumeric() || "_.$-".contains(c)))
                    .unwrap_or(after.len())
            };
            after[len..]
                .starts_with('(')
                .then_some((index, index + 1 + len))
        })?;
        let (start, end) = callee_at;
        let head = rest[..start].trim_end();
        let callee = &rest[start..end];
        let args_end = close_of(rest, end)?;
        let args = split_top_level(&rest[end + 1..args_end - 1])
            .into_iter()
            .map(split_arg)
            .collect::<Option<Vec<_>>>()?;
        let tail = &rest[args_end..];
        let (attrs, meta) = match tail.find(", !") {
            Some(at) => (&tail[..at], &tail[at..]),
            None => (tail, ""),
        };
        // An explicit function type (`i64 (ptr, ...)`) names the return type
        // before its parameter list.
        let ret_head = if head.ends_with(')') {
            let open = head.rfind(" (")?;
            head[..open].trim_end()
        } else {
            head
        };
        let ret = match ret_head.chars().last()? {
            '}' | ']' | '>' => {
                let open_char = match ret_head.chars().last()? {
                    '}' => '{',
                    ']' => '[',
                    _ => '<',
                };
                &ret_head[ret_head.rfind(open_char)?..]
            }
            _ => ret_head.rsplit(' ').next()?,
        };
        Some(Self {
            result,
            head,
            ret,
            callee,
            args,
            attrs,
            meta,
        })
    }

    /// The name of the direct callee, without its sigil or quotes.
    fn direct_name(&self) -> Option<&'a str> {
        self.callee
            .strip_prefix('@')
            .map(|name| name.trim_matches('"'))
    }

    /// The catching thunk for this call's signature, as a module-level
    /// definition, and its name.
    fn thunk(&self) -> (String, String) {
        let mut signature = String::new();
        let _ = write!(signature, "{}|{}", self.head, self.attrs.trim());
        for (ty, _) in &self.args {
            let _ = write!(signature, "|{ty}");
        }
        let name = format!("@gos.unwind.thunk.{:016x}", fnv1a(signature.as_bytes()));
        let mut text = format!(
            "define internal void {name}(ptr %ctx) {{\nentry:\n  %callee = load ptr, ptr %ctx\n"
        );
        let mut call_args = Vec::with_capacity(self.args.len());
        for (index, (ty, _)) in self.args.iter().enumerate() {
            let offset = (1 + index) * SLOT_BYTES;
            let value_ty = &ty[..type_len(ty).unwrap_or(ty.len())];
            let _ = writeln!(
                text,
                "  %p{index} = getelementptr inbounds i8, ptr %ctx, i64 {offset}"
            );
            let _ = writeln!(text, "  %a{index} = load {value_ty}, ptr %p{index}");
            call_args.push(format!("{ty} %a{index}"));
        }
        let call = format!(
            "call {} %callee({}){}",
            self.head,
            call_args.join(", "),
            self.attrs
        );
        if self.ret == "void" {
            let _ = writeln!(text, "  {call}");
        } else {
            let offset = (1 + self.args.len()) * SLOT_BYTES;
            let _ = writeln!(text, "  %r = {call}");
            let _ = writeln!(
                text,
                "  %rp = getelementptr inbounds i8, ptr %ctx, i64 {offset}"
            );
            let _ = writeln!(text, "  store {} %r, ptr %rp", self.ret);
        }
        text.push_str("  ret void\n}");
        (text, name)
    }

    /// What [`Self::pad_helper`] answers: whether a fault unwound, with the
    /// call's own answer when it has one.
    fn pad_answer(&self) -> String {
        if self.ret == "void" {
            "i32".to_string()
        } else {
            format!("{{ i32, {} }}", self.ret)
        }
    }

    /// The function a landing pad makes this call through, as a module-level
    /// definition, and its name. It holds the buffer `thunk` reads, so a body
    /// needs no stack for one on the calls that return normally.
    fn pad_helper(&self, thunk: &str) -> (String, String) {
        let name = thunk.replacen("@gos.unwind.thunk.", "@gos.unwind.pad.", 1);
        let answer = self.pad_answer();
        let values: Vec<&str> = self
            .args
            .iter()
            .map(|(ty, _)| &ty[..type_len(ty).unwrap_or(ty.len())])
            .collect();
        let mut text = format!("define internal {answer} {name}(ptr %callee");
        for (index, ty) in values.iter().enumerate() {
            let _ = write!(text, ", {ty} %a{index}");
        }
        let _ = writeln!(text, ") noinline cold {{\nentry:");
        let _ = writeln!(
            text,
            "  %ctx = alloca [{} x i8], align 16",
            self.words() * SLOT_BYTES
        );
        text.push_str("  store ptr %callee, ptr %ctx\n");
        for (index, ty) in values.iter().enumerate() {
            let offset = (1 + index) * SLOT_BYTES;
            let _ = writeln!(
                text,
                "  %p{index} = getelementptr inbounds i8, ptr %ctx, i64 {offset}"
            );
            let _ = writeln!(text, "  store {ty} %a{index}, ptr %p{index}");
        }
        let _ = writeln!(
            text,
            "  %st = call i32 @{TRY_CALL_IN_PAD}(ptr {thunk}, ptr %ctx)"
        );
        if self.ret == "void" {
            text.push_str("  ret i32 %st\n}");
        } else {
            let offset = (1 + self.args.len()) * SLOT_BYTES;
            let _ = write!(
                text,
                "  %f = icmp ne i32 %st, 0\n  br i1 %f, label %faulted, label %returned\n\
                 faulted:\n  ret {answer} {{ i32 1, {ret} undef }}\n\
                 returned:\n  %rp = getelementptr inbounds i8, ptr %ctx, i64 {offset}\n  \
                 %r = load {ret}, ptr %rp\n  \
                 %a = insertvalue {answer} {{ i32 0, {ret} undef }}, {ret} %r, 1\n  \
                 ret {answer} %a\n}}",
                ret = self.ret
            );
        }
        (text, name)
    }

    /// The words of a catching call's buffer this call needs.
    fn words(&self) -> usize {
        1 + self.args.len() + usize::from(self.ret != "void")
    }
}

/// The 64-bit FNV-1a hash of `bytes`, naming a thunk by its signature the
/// same way in every build.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Writes a catching call for `call`, which branches to `bb{pad}` when a
/// fault unwinds out of the callee and continues at label `resumed`.
fn write_catching_call(
    out: &mut String,
    call: &CallLine<'_>,
    thunk: &str,
    shim: &str,
    pad: u32,
    resumed: &str,
    id: u32,
) {
    let ctx = CATCHING_BUFFER;
    let _ = writeln!(out, "  store ptr {}, ptr {ctx}", call.callee);
    for (index, (ty, value)) in call.args.iter().enumerate() {
        let offset = (1 + index) * SLOT_BYTES;
        let value_ty = &ty[..type_len(ty).unwrap_or(ty.len())];
        let _ = writeln!(
            out,
            "  %gos.cc.{id}.p{index} = getelementptr inbounds i8, ptr {ctx}, i64 {offset}"
        );
        let _ = writeln!(out, "  store {value_ty} {value}, ptr %gos.cc.{id}.p{index}");
    }
    let _ = writeln!(
        out,
        "  %gos.cc.{id}.st = call i32 @{shim}(ptr {thunk}, ptr {ctx}){}",
        call.meta
    );
    let _ = writeln!(out, "  %gos.cc.{id}.f = icmp ne i32 %gos.cc.{id}.st, 0");
    let _ = writeln!(
        out,
        "  br i1 %gos.cc.{id}.f, label %bb{pad}, label %{resumed}"
    );
    let _ = writeln!(out, "{resumed}:");
    if let Some(result) = call.result {
        let offset = (1 + call.args.len()) * SLOT_BYTES;
        let _ = writeln!(
            out,
            "  %gos.cc.{id}.rp = getelementptr inbounds i8, ptr {ctx}, i64 {offset}"
        );
        let _ = writeln!(out, "  {result} = load {}, ptr %gos.cc.{id}.rp", call.ret);
    }
}

/// Writes a landing pad's catching call for `call` through `helper`, which
/// branches to `bb{pad}` when a fault unwinds out of the callee and continues
/// at label `resumed`.
fn write_pad_call(
    out: &mut String,
    call: &CallLine<'_>,
    helper: &str,
    pad: u32,
    resumed: &str,
    id: u32,
) {
    let answer = call.pad_answer();
    let mut args = format!("ptr {}", call.callee);
    for (ty, value) in &call.args {
        let value_ty = &ty[..type_len(ty).unwrap_or(ty.len())];
        let _ = write!(args, ", {value_ty} {value}");
    }
    let has_answer = call.ret != "void";
    let answered = if has_answer { "a" } else { "st" };
    let _ = writeln!(
        out,
        "  %gos.cc.{id}.{answered} = call {answer} {helper}({args}){}",
        call.meta
    );
    if has_answer {
        let _ = writeln!(
            out,
            "  %gos.cc.{id}.st = extractvalue {answer} %gos.cc.{id}.a, 0"
        );
    }
    let _ = writeln!(out, "  %gos.cc.{id}.f = icmp ne i32 %gos.cc.{id}.st, 0");
    let _ = writeln!(
        out,
        "  br i1 %gos.cc.{id}.f, label %bb{pad}, label %{resumed}"
    );
    let _ = writeln!(out, "{resumed}:");
    if let (Some(result), true) = (call.result, has_answer) {
        let _ = writeln!(out, "  {result} = extractvalue {answer} %gos.cc.{id}.a, 1");
    }
}

/// Rewrites every call in a lowered body with landing pads so a fault in it
/// reaches a pad: one in a pad's code, the note pad through a catching call;
/// one in the body's own code, the cleanup pad through an `invoke` or a
/// catching call, as `plan.entry` says. `text` is the whole `define`.
fn connect_calls(text: &str, plan: &UnwindPlan, sites: Option<&SitePads>) -> Option<Connected> {
    let mut out = String::with_capacity(text.len() + text.len() / 2);
    // The constant each mask word holds where the scan is, within one block.
    let mut known: Vec<Option<i128>> = sites.map_or_else(Vec::new, |s| vec![None; s.tracked.len()]);
    // The site pads the body's calls unwind to, by the masks they release.
    let mut site_keys: Vec<Vec<u64>> = Vec::new();
    // Where each block's text starts in `out`, in order.
    let mut block_starts: Vec<(u32, usize)> = Vec::new();
    // The block each original label's terminator ends up in once its calls
    // split it, for the `phi`s that name the label as a predecessor.
    let mut last_segment: HashMap<String, String> = HashMap::new();
    let mut current_label = String::new();
    let mut current_class: Option<u32> = None;
    let mut next = 0u32;
    let mut thunks: Vec<String> = Vec::new();
    let mut buffer_words = 0usize;
    for line in text.lines() {
        if let Some(label) = line.strip_suffix(':')
            && !label.starts_with(' ')
            && !label.contains(' ')
        {
            current_label = label.to_string();
            if let Some(id) = label.strip_prefix("bb").and_then(|n| n.parse::<u32>().ok()) {
                current_class = Some(id);
                block_starts.push((id, out.len()));
                match sites.and_then(|s| s.entry.get(&id)) {
                    Some(entry) => known.clone_from(entry),
                    None => known.fill(None),
                }
            }
            last_segment.insert(current_label.clone(), current_label.clone());
            out.push_str(line);
            out.push('\n');
            continue;
        }
        let trimmed = line.trim_start();
        if let Some(sites) = sites
            && let Some((value, target)) = mask_store(trimmed)
            && let Some(word) = sites.tracked.iter().position(|local| local == target)
        {
            known[word] = value;
        }
        let is_call = (trimmed.starts_with("call ")
            || trimmed.starts_with("tail call ")
            || (trimmed.starts_with('%')
                && (trimmed.contains(" = call ") || trimmed.contains(" = tail call "))))
            && !trimmed.contains("musttail")
            && !trimmed.contains(" asm ");
        let (Some(block), true) = (current_class, is_call) else {
            out.push_str(line);
            out.push('\n');
            continue;
        };
        // A pad's entry and a block with nothing to release call as usual.
        let plain = block == plan.cleanup_pad
            || block == plan.note_pad
            || plan.quiet_blocks.contains(&block);
        let call = CallLine::parse(trimmed);
        let skip = plain
            || call.as_ref().is_some_and(|call| {
                call.direct_name().is_some_and(|name| {
                    name.starts_with("llvm.")
                        || name.starts_with("gos_rt_unwind_")
                        || FRAME_LINE_CALLS.contains(&name)
                })
            });
        if skip {
            out.push_str(line);
            out.push('\n');
            continue;
        }
        let in_pad = plan.pad_code.contains(&block);
        let resumed = format!("inv.{next}");
        let id = next;
        next += 1;
        if in_pad || plan.entry == PadEntry::Catching {
            let call = call?;
            let (thunk_text, thunk_name) = call.thunk();
            thunks.push(thunk_text);
            if in_pad {
                let (helper_text, helper) = call.pad_helper(&thunk_name);
                thunks.push(helper_text);
                write_pad_call(&mut out, &call, &helper, plan.note_pad, &resumed, id);
            } else {
                buffer_words = buffer_words.max(call.words());
                write_catching_call(
                    &mut out,
                    &call,
                    &thunk_name,
                    "gos_rt_unwind_try_call",
                    plan.cleanup_pad,
                    &resumed,
                    id,
                );
            }
        } else {
            let site = sites.and_then(|sites| sites.key(&known));
            if site
                .as_ref()
                .is_some_and(|key| key.iter().all(|word| *word == 0))
            {
                // Nothing is pending here: a fault leaves the frame as a plain
                // call's would, as in a quiet block.
                out.push_str(line);
                out.push('\n');
                continue;
            }
            let unwind_to = match site {
                Some(key) => {
                    let index = site_keys.iter().position(|k| *k == key).unwrap_or_else(|| {
                        site_keys.push(key);
                        site_keys.len() - 1
                    });
                    format!("gos.pad.{index}")
                }
                None => format!("bb{}", plan.cleanup_pad),
            };
            let rewritten = trimmed
                .replacen("tail call ", "invoke ", 1)
                .replacen("call ", "invoke ", 1);
            let (core, meta) = match rewritten.find(", !") {
                Some(at) => (&rewritten[..at], &rewritten[at..]),
                None => (rewritten.as_str(), ""),
            };
            writeln!(
                out,
                "  {core} to label %{resumed} unwind label %{unwind_to}{meta}"
            )
            .unwrap();
            writeln!(out, "{resumed}:").unwrap();
        }
        last_segment.insert(current_label.clone(), resumed);
    }
    let mut sites_usable = true;
    if let Some(sites) = sites
        && !site_keys.is_empty()
    {
        match site_pad_text(&out, &block_starts, sites, &site_keys, plan.note_pad) {
            Some(pads) => {
                // The pads go before the body's closing brace.
                let close = out.trim_end().rfind('}')?;
                out.insert_str(close, &pads);
            }
            None => sites_usable = false,
        }
    }
    if buffer_words > 0 {
        // The buffer is one per frame, allocated once at entry: calls in a
        // frame are made one at a time.
        let alloca = format!(
            "  {CATCHING_BUFFER} = alloca [{} x i8], align 16\n",
            buffer_words * SLOT_BYTES
        );
        // The body is the last function in `out`: a wrapper that checks the
        // stack for it comes first.
        if let Some(at) = out.rfind("\nentry:\n") {
            out.insert_str(at + "\nentry:\n".len(), &alloca);
        }
    }
    // A predecessor named by a `phi` is the block its terminator is in. The
    // lowerers write an incoming pair as `[v, %label]` or `[ v, %label ]`.
    let renamed: HashMap<&String, &String> = last_segment
        .iter()
        .filter(|(label, last)| label != last)
        .collect();
    let text = if renamed.is_empty() {
        out
    } else {
        let mut fixed = String::with_capacity(out.len());
        for line in out.lines() {
            if line.contains(" = phi ") {
                let mut rewritten = line.to_string();
                for (label, last) in &renamed {
                    for close in [" ]", "]"] {
                        rewritten = rewritten
                            .replace(&format!(", %{label}{close}"), &format!(", %{last}{close}"));
                    }
                }
                fixed.push_str(&rewritten);
            } else {
                fixed.push_str(line);
            }
            fixed.push('\n');
        }
        fixed
    };
    let text = keep_shared_pad_reads_in_memory(text, plan, SHARED_PAD_MERGE_LIMIT);
    Some(Connected {
        text,
        catching: !thunks.is_empty(),
        thunks,
        sites_usable,
    })
}

/// Whether `label` starts code only a pad runs: a landing pad, a copy of a
/// release made for one call's pad, or a block MIR lowered as pad code.
/// `None` for a label inside a block, which runs where that block does.
fn label_is_pad_code(label: &str, plan: &UnwindPlan) -> Option<bool> {
    if label.starts_with("gos.pad") {
        return Some(true);
    }
    if label
        .rsplit_once(".n")
        .is_some_and(|(_, id)| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
    {
        return Some(true);
    }
    label
        .strip_prefix("bb")
        .and_then(|n| n.parse::<u32>().ok())
        .map(|id| plan.pad_code.contains(&id))
}

/// How one line uses the alloca `name`: the type it loads or stores there, or
/// `None` when the line does anything else with it, such as passing its
/// address on.
fn direct_access<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let trimmed = line.trim_start();
    let pointer = format!(", ptr {name}");
    let after = |rest: &'a str| {
        let tail = rest.split_once(&pointer)?.1;
        (tail.is_empty() || tail.starts_with(',')).then_some(())
    };
    if let Some(rest) = trimmed.strip_prefix("store ") {
        after(rest)?;
        let stored = rest.split_once(&pointer)?.0;
        // The address stored as a value is not an access to the slot.
        return (!local_names(stored)
            .iter()
            .any(|(start, end)| stored[*start - 1..*end] == *name))
        .then_some(stored);
    }
    let (_, rest) = trimmed.split_once(" = load ")?;
    after(rest)?;
    let ty = rest.split_once(&pointer)?.0;
    Some(ty.strip_prefix("volatile ").unwrap_or(ty))
}

/// `text` with a second stack slot for each local the pads read, which the
/// pads read instead.
///
/// A pad releases whatever the body had when a call panicked. Read straight
/// from the body's locals, each of those values stays live at every call that
/// can panic, and in a loop the values the loop works on lose their registers
/// to them. So the body also stores each such local into a slot of its own
/// when it writes it, and the pads load from that slot with `volatile`, which
/// keeps the slot in memory and the body's local a value.
///
/// Only a local the body reads and writes directly gets a slot. One whose
/// address is taken is in memory already, and may be written through that
/// address. `kept` names locals left alone.
fn give_pad_reads_home_slots(text: &str, plan: &UnwindPlan, kept: &HashSet<String>) -> String {
    let mut types: HashMap<&str, &str> = HashMap::new();
    for line in text.lines() {
        if let Some((name, rest)) = line.trim_start().split_once(" = alloca ")
            && name.starts_with("%l")
            && name[2..].bytes().all(|b| b.is_ascii_digit())
            && !kept.contains(name)
        {
            types.insert(name, rest.split(',').next().unwrap_or(rest).trim());
        }
    }
    // The candidates a pad loads, less any the function uses some other way.
    let mut read: HashSet<&str> = HashSet::new();
    let mut other_use: HashSet<&str> = HashSet::new();
    let mut in_pad = false;
    for line in text.lines() {
        if !line.starts_with(' ') {
            if let Some(found) = line
                .strip_suffix(':')
                .and_then(|label| label_is_pad_code(label, plan))
            {
                in_pad = found;
            }
            continue;
        }
        if line.contains(" = alloca ") {
            continue;
        }
        for (start, end) in local_names(line) {
            let Some((name, _)) = types.get_key_value(&line[start - 1..end]) else {
                continue;
            };
            match direct_access(line, name) {
                Some(_) if in_pad && line.contains(" = load ") => {
                    read.insert(name);
                }
                Some(_) => {}
                None => {
                    other_use.insert(name);
                }
            }
        }
    }
    read.retain(|name| !other_use.contains(name));
    if read.is_empty() {
        return text.to_string();
    }
    let home = |name: &str| format!("{name}.home");
    let mut out = String::with_capacity(text.len() + text.len() / 8);
    in_pad = false;
    for line in text.lines() {
        if !line.starts_with(' ') {
            if let Some(found) = line
                .strip_suffix(':')
                .and_then(|label| label_is_pad_code(label, plan))
            {
                in_pad = found;
            }
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if let Some((name, _)) = line.trim_start().split_once(" = alloca ")
            && let Some((name, ty)) = types.get_key_value(name)
            && read.contains(name)
        {
            out.push_str(line);
            let _ = write!(out, "\n  {} = alloca {ty}", home(name));
            out.push('\n');
            continue;
        }
        let accessed = local_names(line)
            .into_iter()
            .map(|(start, end)| &line[start - 1..end])
            .find(|name| read.contains(name) && direct_access(line, name).is_some());
        let Some(name) = accessed else {
            out.push_str(line);
            out.push('\n');
            continue;
        };
        let pointer = format!(", ptr {name}");
        let homed = line.replacen(&pointer, &format!(", ptr {}", home(name)), 1);
        let is_load = line.contains(" = load ");
        if in_pad {
            // A pad reads and writes the slot alone: nothing returns from a
            // pad to the body's code.
            if is_load && !line.contains(" = load volatile ") {
                out.push_str(&homed.replacen(" = load ", " = load volatile ", 1));
            } else {
                out.push_str(&homed);
            }
        } else {
            out.push_str(line);
            if !is_load {
                out.push('\n');
                out.push_str(&homed);
            }
        }
        out.push('\n');
    }
    out
}

/// The alloca a non-volatile `%x = load T, ptr %a` line reads, when `%a` is
/// one of `allocas`.
fn alloca_load<'a>(line: &'a str, allocas: &HashSet<&str>) -> Option<&'a str> {
    let (_, rest) = line.trim_start().split_once(" = load ")?;
    if rest.starts_with("volatile ") {
        return None;
    }
    let from = rest.split_once(", ptr ")?.1.split([',', ' ']).next()?;
    allocas.contains(from).then_some(from)
}

/// The most `phi` operands the merge into a body's shared cleanup pad may take
/// before the values the pad reads stay in memory. Register coalescing over a
/// merge grows faster than the merge: about four million operands cost `llc`
/// seconds, twenty million cost it ten minutes. The hot paths measured
/// (request handlers, query engines) stay below three hundred thousand, so
/// their values keep their registers.
const SHARED_PAD_MERGE_LIMIT: usize = 4_000_000;

/// `text` with the pads' loads of the frame's allocas made `volatile` when the
/// merge into the shared cleanup pad passes `limit` operands.
///
/// The shared pad gives back whichever values the masks name, so it reads
/// every one it may release. Promoted to registers, each of those values needs
/// a `phi` merging it from every edge into the pad: edges times values. Kept
/// in memory, as an unwinding frame's values are in any language whose cleanup
/// takes them by address, the pad reads them where they are and the merge goes
/// away, at the cost of loads and stores in that body's own code.
fn keep_shared_pad_reads_in_memory(text: String, plan: &UnwindPlan, limit: usize) -> String {
    let cleanup = format!("label %bb{}", plan.cleanup_pad);
    let edges = text.lines().filter(|line| line.contains(&cleanup)).count();
    let allocas: HashSet<&str> = text
        .lines()
        .filter_map(|line| {
            let (name, rest) = line.trim_start().split_once(" = ")?;
            rest.starts_with("alloca ").then_some(name)
        })
        .collect();
    let in_pad = |label: &str| {
        label
            .strip_prefix("bb")
            .and_then(|n| n.parse::<u32>().ok())
            .is_some_and(|id| plan.pad_code.contains(&id))
    };
    let mut current_in_pad = false;
    let mut read: HashSet<&str> = HashSet::new();
    for line in text.lines() {
        if let Some(label) = line.strip_suffix(':').filter(|l| !l.starts_with(' ')) {
            if label.starts_with("bb") {
                current_in_pad = in_pad(label);
            }
            continue;
        }
        if current_in_pad && let Some(from) = alloca_load(line, &allocas) {
            read.insert(from);
        }
    }
    if edges.saturating_mul(read.len()) <= limit {
        return text;
    }
    let mut out = String::with_capacity(text.len() + read.len() * 16);
    current_in_pad = false;
    for line in text.lines() {
        if let Some(label) = line.strip_suffix(':').filter(|l| !l.starts_with(' '))
            && label.starts_with("bb")
        {
            current_in_pad = in_pad(label);
        }
        if current_in_pad && alloca_load(line, &allocas).is_some() {
            out.push_str(&line.replacen(" = load ", " = load volatile ", 1));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

/// The constant a `store i64 C, ptr %x` line writes, and `%x`; `None` as the
/// value for a store of anything but a constant. Any other store to `%x`
/// answers `None` as well.
fn mask_store(line: &str) -> Option<(Option<i128>, &str)> {
    let rest = line.strip_prefix("store ")?;
    let (value, target) = rest.split_once(", ptr ")?;
    let target = target.split([',', ' ']).next()?;
    let value = value
        .strip_prefix("i64 ")
        .and_then(|v| v.trim().parse::<i64>().ok())
        .map(i128::from);
    Some((value, target))
}

/// The text of `block`'s lowered code in `out`: from its label to the next
/// block's.
fn block_text<'a>(out: &'a str, starts: &[(u32, usize)], block: u32) -> Option<&'a str> {
    let at = starts.iter().position(|(id, _)| *id == block)?;
    let start = starts[at].1;
    let end = starts.get(at + 1).map_or_else(
        || out.trim_end().rfind('}').unwrap_or(out.len()),
        |(_, next)| *next,
    );
    out.get(start..end)
}

/// Whether `c` continues an LLVM local name.
fn name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "._$-".contains(c)
}

/// The `%name` tokens of `line`, as byte ranges of the name after `%`.
fn local_names(line: &str) -> Vec<(usize, usize)> {
    let bytes = line.as_bytes();
    let mut names = Vec::new();
    let mut at = 0;
    while let Some(found) = line[at..].find('%') {
        let start = at + found + 1;
        let len = line[start..]
            .find(|c: char| !name_char(c))
            .unwrap_or(line.len() - start);
        if len > 0 && bytes[start] != b'"' {
            names.push((start, start + len));
        }
        at = start + len.max(1).min(line.len() - start);
        if at >= line.len() {
            break;
        }
    }
    names
}

/// How many copies of each release the site pads of a body may make, on
/// average, before the body keeps the shared pad instead.
const SITE_PAD_COPIES_PER_RELEASE: usize = 32;

/// The pads each site key unwinds to, as text: the landing pad, the masks
/// cleared so a fault in a release gives back nothing twice, then a copy of
/// each chain block whose bit the key sets, ending at the chain's tail.
///
/// A site pad has cleared the masks, so a fault in one of its releases has
/// nothing left to give back: it lands in a note pad of the site pads' own,
/// which goes straight to the tail. The shared note pad continues into the
/// shared chain, which reads every value the frame may own, and each edge
/// into it would have to carry all of them.
///
/// `None` when the pads would copy each release more than
/// [`SITE_PAD_COPIES_PER_RELEASE`] times on average, when a copied block reads
/// a value it does not define and that is not an alloca, a parameter, or a
/// value of the entry code, or when the tail has a `phi`.
fn site_pad_text(
    out: &str,
    starts: &[(u32, usize)],
    sites: &SitePads,
    keys: &[Vec<u64>],
    note_pad: u32,
) -> Option<String> {
    if block_text(out, starts, sites.tail)?.contains(" = phi ") {
        return None;
    }
    // The frame's allocas, and every value the entry code defines ahead of
    // the first block: the entry dominates every block, a pad's included.
    let mut in_entry = true;
    let mut frame_names: HashSet<&str> = out
        .lines()
        .filter_map(|line| {
            if line
                .strip_prefix("bb")
                .and_then(|rest| rest.strip_suffix(':'))
                .is_some()
            {
                in_entry = false;
            }
            let line = line.trim_start();
            let (name, rest) = line.split_once(" = ")?;
            (in_entry || rest.starts_with("alloca ")).then(|| name.strip_prefix('%'))?
        })
        .collect();
    // Allocated at entry once the calls are connected.
    for slot in [CATCHING_BUFFER, EXCEPTION_SLOT] {
        frame_names.insert(slot.trim_start_matches('%'));
    }
    // Each link of a chain is a node naming its release and the node after
    // it, so pads whose chains end alike share those links: a frame of
    // nested scopes copies each release once, not once per call site.
    let mut nodes: Vec<(u32, Option<usize>)> = Vec::new();
    let mut ids: HashMap<(u32, Option<usize>), usize> = HashMap::new();
    let mut heads: Vec<Option<usize>> = Vec::with_capacity(keys.len());
    for key in keys {
        let mut next = None;
        for (word, bit, give) in sites.releases.iter().rev() {
            if key[*word] & bit == 0 {
                continue;
            }
            let id = *ids.entry((*give, next)).or_insert_with(|| {
                nodes.push((*give, next));
                nodes.len() - 1
            });
            next = Some(id);
        }
        heads.push(next);
    }
    // Pads whose chains share no ending copy a release once per pad. Past a
    // few copies of each release the shared pad's mask stores cost less
    // than the copies, and the body's size stays linear in its releases.
    if nodes.len() > SITE_PAD_COPIES_PER_RELEASE * sites.releases.len() {
        return None;
    }
    let target = |node: Option<usize>| {
        node.map_or_else(
            || format!("bb{}", sites.tail),
            |node| format!("gos.pad.n{node}"),
        )
    };
    let mut text = String::new();
    for (index, head) in heads.iter().enumerate() {
        let _ = writeln!(text, "gos.pad.{index}:");
        let _ = writeln!(
            text,
            "  %gos.pad.{index}.lp = landingpad {{ ptr, i32 }} cleanup"
        );
        let _ = writeln!(
            text,
            "  store {{ ptr, i32 }} %gos.pad.{index}.lp, ptr {EXCEPTION_SLOT}"
        );
        let _ = writeln!(text, "  call void @gos_rt_unwind_begin()");
        for local in &sites.tracked {
            let _ = writeln!(text, "  store i64 0, ptr {local}");
        }
        let _ = writeln!(text, "  br label %{}", target(*head));
    }
    if !nodes.is_empty() {
        let _ = writeln!(text, "{SITE_NOTE_PAD}:");
        let _ = writeln!(text, "  call void @gos_rt_unwind_note()");
        let _ = writeln!(text, "  br label %{}", target(None));
    }
    let shared_note = format!("bb{note_pad}");
    for (id, (give, next)) in nodes.iter().enumerate() {
        let suffix = format!(".n{id}");
        let block = block_text(out, starts, *give)?;
        let lines: Vec<&str> = block.lines().collect();
        let (_, body) = lines.split_first()?;
        let (last, body) = body.split_last()?;
        if !last.trim_start().starts_with("br label %bb") {
            return None;
        }
        let mut defined: HashSet<&str> = HashSet::new();
        for line in body {
            let trimmed = line.trim_start();
            if let Some(label) = line.strip_suffix(':')
                && !line.starts_with(' ')
            {
                defined.insert(label);
            } else if let Some((name, _)) = trimmed.split_once(" = ")
                && let Some(name) = name.strip_prefix('%')
            {
                defined.insert(name);
            }
        }
        let _ = writeln!(text, "{}:", target(Some(id)));
        if body.iter().any(|line| line.contains("%\"")) {
            return None;
        }
        for line in body {
            let label_line = line.strip_suffix(':').filter(|_| !line.starts_with(' '));
            if let Some(label) = label_line {
                let _ = writeln!(text, "{label}{suffix}:");
                continue;
            }
            let mut copied = String::with_capacity(line.len() + 16);
            let mut from = 0;
            for (start, end) in local_names(line) {
                let name = &line[start..end];
                if name == shared_note {
                    copied.push_str(&line[from..start]);
                    copied.push_str(SITE_NOTE_PAD);
                    from = end;
                    continue;
                }
                copied.push_str(&line[from..end]);
                if defined.contains(name) {
                    copied.push_str(&suffix);
                } else if !(frame_names.contains(name)
                    || name.starts_with("bb")
                    || (name.starts_with('p') && name[1..].parse::<u32>().is_ok()))
                {
                    return None;
                }
                from = end;
            }
            copied.push_str(&line[from..]);
            let _ = writeln!(text, "{copied}");
        }
        let _ = writeln!(text, "  br label %{}", target(*next));
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_phi_naming_a_split_block_names_the_block_its_call_resumes_in() {
        let plan = UnwindPlan {
            probe: gossamer_mir::Local(0),
            cleanup_pad: 1,
            note_pad: 2,
            pad_code: HashSet::from([1, 2]),
            entry: PadEntry::Landing,
            quiet_blocks: HashSet::new(),
            sites: None,
        };
        let text = "bb0:\n  br i1 %c, label %fast, label %slow\nfast:\n  br label %join\nslow:\n  %r = call i64 @gos_rt_pop(ptr %h)\n  br label %join\njoin:\n  %a = phi i64 [0, %fast], [%r, %slow]\n  %b = phi i64 [ 0, %fast ], [ %r, %slow ]\n";
        let connected = connect_calls(text, &plan, None).expect("connects");
        assert!(
            connected.text.contains("[%r, %inv.0]"),
            "{}",
            connected.text
        );
        assert!(
            connected.text.contains("[ %r, %inv.0 ]"),
            "{}",
            connected.text
        );
        assert!(!connected.text.contains("%slow]") && !connected.text.contains("%slow ]"));
    }

    /// A body whose two calls unwind to the shared pad (block 1), which reads
    /// the allocas `%l1` and `%l2` before giving them back.
    fn shared_pad_body() -> (String, UnwindPlan) {
        let plan = UnwindPlan {
            probe: gossamer_mir::Local(0),
            cleanup_pad: 1,
            note_pad: 2,
            pad_code: HashSet::from([1, 2]),
            entry: PadEntry::Landing,
            quiet_blocks: HashSet::new(),
            sites: None,
        };
        let text = "entry:\n  %l1 = alloca ptr\n  %l2 = alloca ptr\n  br label %bb0\n\
            bb0:\n  %a = load ptr, ptr %l1\n  invoke void @f(ptr %a) to label %inv.0 unwind label %bb1\n\
            inv.0:\n  invoke void @g() to label %inv.1 unwind label %bb1\ninv.1:\n  ret void\n\
            bb1:\n  %x = load ptr, ptr %l1\n  %y = load ptr, ptr %l2\n  call void @release(ptr %x)\n  resume { ptr, i32 } undef\n"
            .to_string();
        (text, plan)
    }

    #[test]
    fn a_shared_pad_merge_past_the_limit_keeps_the_values_it_reads_in_memory() {
        let (text, plan) = shared_pad_body();
        let kept = keep_shared_pad_reads_in_memory(text, &plan, 3);
        assert!(kept.contains("%x = load volatile ptr, ptr %l1"), "{kept}");
        assert!(kept.contains("%y = load volatile ptr, ptr %l2"), "{kept}");
        assert!(
            kept.contains("  %a = load ptr, ptr %l1"),
            "the body's own loads stay: {kept}"
        );
    }

    #[test]
    fn a_shared_pad_merge_within_the_limit_leaves_the_body_alone() {
        let (text, plan) = shared_pad_body();
        let kept = keep_shared_pad_reads_in_memory(text.clone(), &plan, 4);
        assert_eq!(kept, text);
    }

    /// A body that stores into `%l1`, hands the address of `%l2` to a call,
    /// and unwinds to a pad (block 1) that reads both and clears `%l1`.
    fn home_slot_body() -> (String, UnwindPlan) {
        let (_, plan) = shared_pad_body();
        let text =
            "entry:\n  %l1 = alloca ptr\n  %l2 = alloca ptr\n  %l3 = alloca i64\n  br label %bb0\n\
            bb0:\n  store ptr %p, ptr %l1\n  store i64 4, ptr %l3\n  %a = load ptr, ptr %l1\n  \
            call void @fill(ptr %l2)\n  invoke void @f(ptr %a) to label %inv.0 unwind label %bb1\n\
            inv.0:\n  ret void\n\
            bb1:\n  %x = load ptr, ptr %l1\n  %y = load ptr, ptr %l2\n  %m = load i64, ptr %l3\n  \
            store ptr null, ptr %l1\n  call void @release(ptr %x)\n  resume { ptr, i32 } undef\n"
                .to_string();
        (text, plan)
    }

    #[test]
    fn a_pad_reads_a_local_from_its_home_slot() {
        let (text, plan) = home_slot_body();
        let homed = give_pad_reads_home_slots(&text, &plan, &HashSet::new());
        assert!(homed.contains("  %l1.home = alloca ptr"), "{homed}");
        assert!(
            homed.contains("  store ptr %p, ptr %l1\n  store ptr %p, ptr %l1.home\n"),
            "the body writes both: {homed}"
        );
        assert!(
            homed.contains("  %a = load ptr, ptr %l1\n"),
            "the body reads its own local: {homed}"
        );
        assert!(
            homed.contains("%x = load volatile ptr, ptr %l1.home"),
            "{homed}"
        );
        assert!(
            homed.contains("  store ptr null, ptr %l1.home\n")
                && !homed.contains("  store ptr null, ptr %l1\n"),
            "a pad writes the slot it reads: {homed}"
        );
    }

    #[test]
    fn a_local_whose_address_is_passed_on_keeps_its_one_slot() {
        let (text, plan) = home_slot_body();
        let homed = give_pad_reads_home_slots(&text, &plan, &HashSet::new());
        assert!(!homed.contains("%l2.home"), "{homed}");
        assert!(homed.contains("%y = load ptr, ptr %l2"), "{homed}");
    }

    #[test]
    fn a_kept_local_has_no_home_slot() {
        let (text, plan) = home_slot_body();
        let kept = HashSet::from(["%l3".to_string()]);
        let homed = give_pad_reads_home_slots(&text, &plan, &kept);
        assert!(!homed.contains("%l3.home"), "{homed}");
        assert!(homed.contains("%l1.home"), "{homed}");
    }

    #[test]
    fn a_body_whose_pads_read_no_local_is_unchanged() {
        let (_, plan) = shared_pad_body();
        let text = "entry:\n  %l1 = alloca ptr\n  br label %bb0\n\
            bb0:\n  invoke void @f() to label %inv.0 unwind label %bb1\ninv.0:\n  ret void\n\
            bb1:\n  resume { ptr, i32 } undef\n";
        assert_eq!(
            give_pad_reads_home_slots(text, &plan, &HashSet::new()),
            text
        );
    }

    /// A body whose one call (block 0) has the release in block 4 pending, a
    /// chain of that one release ending in block 5, and the pads in blocks 1
    /// and 2, which both continue at the dispatch in block 3.
    fn site_pad_body() -> (String, UnwindPlan) {
        let sites = SitePads {
            tracked: vec!["%l2".to_string()],
            words: 1,
            region_arms: Vec::new(),
            releases: vec![(0, 1, 4)],
            tail: 5,
            entry: HashMap::new(),
        };
        let plan = UnwindPlan {
            probe: gossamer_mir::Local(0),
            cleanup_pad: 1,
            note_pad: 2,
            pad_code: HashSet::from([1, 2, 3, 4, 5]),
            entry: PadEntry::Landing,
            quiet_blocks: HashSet::new(),
            sites: Some(sites),
        };
        let text = "define void @body() {\nentry:\n  %l1 = alloca ptr\n  %l2 = alloca i64\n  br label %bb0\n\
            bb0:\n  store i64 1, ptr %l2\n  call void @f()\n  ret void\n\
            bb1:\n  call void @gos_rt_unwind_begin()\n  br label %bb3\n\
            bb2:\n  call void @gos_rt_unwind_note()\n  br label %bb3\n\
            bb3:\n  br label %bb4\n\
            bb4:\n  call void @gos_rt_stack_set_line(i32 7, i32 1)\n  %x = load ptr, ptr %l1\n  call void @release(ptr %x)\n  br label %bb5\n\
            bb5:\n  call void @gos_rt_unwind_end()\n  unreachable\n}\n"
            .to_string();
        (text, plan)
    }

    /// The lines of the block labelled `label` in `text`.
    fn lines_of<'a>(text: &'a str, label: &str) -> Vec<&'a str> {
        text.lines()
            .skip_while(|line| line.strip_suffix(':') != Some(label))
            .skip(1)
            .take_while(|line| !line.ends_with(':'))
            .collect()
    }

    #[test]
    fn a_fault_in_a_site_pads_release_goes_on_at_the_end_of_the_chain() {
        let (text, plan) = site_pad_body();
        let connected = connect_calls(&text, &plan, plan.sites.as_ref()).expect("connects");
        assert!(connected.sites_usable);
        let copy = lines_of(&connected.text, "gos.pad.n0");
        assert!(
            copy.iter()
                .any(|line| line.contains("label %gos.pad.note,")),
            "{}",
            connected.text
        );
        assert!(!copy.iter().any(|line| line.contains("label %bb2,")));
        assert_eq!(
            lines_of(&connected.text, "gos.pad.note"),
            ["  call void @gos_rt_unwind_note()", "  br label %bb5"]
        );
    }

    #[test]
    fn a_call_that_cannot_unwind_has_no_edge_to_a_pad() {
        let (text, plan) = site_pad_body();
        let connected = connect_calls(&text, &plan, None).expect("connects");
        assert!(
            lines_of(&connected.text, "bb4")
                .contains(&"  call void @gos_rt_stack_set_line(i32 7, i32 1)"),
            "{}",
            connected.text
        );
    }

    #[test]
    fn a_call_line_splits_into_its_parts() {
        let call = CallLine::parse(
            "%t4 = call noalias ptr @\"gos_rt_vec_new\"(i64 %t2, { i64, ptr } %t3) #2, !dbg !7",
        )
        .expect("parses");
        assert_eq!(call.result, Some("%t4"));
        assert_eq!(call.head, "noalias ptr");
        assert_eq!(call.ret, "ptr");
        assert_eq!(call.callee, "@\"gos_rt_vec_new\"");
        assert_eq!(call.args, vec![("i64", "%t2"), ("{ i64, ptr }", "%t3")]);
        assert_eq!(call.attrs, " #2");
        assert_eq!(call.meta, ", !dbg !7");
    }

    #[test]
    fn an_indirect_call_with_an_explicit_type_keeps_its_return_type() {
        let call =
            CallLine::parse("call i64 (ptr, ...) %fn_ptr(ptr noundef nonnull align 8 %a, i128 7)")
                .expect("parses");
        assert_eq!(call.ret, "i64");
        assert_eq!(call.callee, "%fn_ptr");
        assert_eq!(
            call.args,
            vec![("ptr noundef nonnull align 8", "%a"), ("i128", "7")]
        );
    }

    #[test]
    fn an_argument_keeps_a_parenthesised_attribute_with_its_type() {
        assert_eq!(
            split_arg("ptr byval({ i64, i64 }) align 8 %v"),
            Some(("ptr byval({ i64, i64 }) align 8", "%v"))
        );
        assert_eq!(split_arg("i64 0"), Some(("i64", "0")));
    }

    #[test]
    fn a_landing_pads_call_keeps_its_buffer_out_of_the_body() {
        let call = CallLine::parse("%r = call i64 @give(ptr nonnull %l1, double %x), !dbg !7")
            .expect("the line is a call");
        let (_, thunk) = call.thunk();
        let (helper_text, helper) = call.pad_helper(&thunk);
        assert!(helper_text.contains("%ctx = alloca [64 x i8], align 16"));
        assert!(helper_text.contains(") noinline cold {"));
        let mut out = String::new();
        write_pad_call(&mut out, &call, &helper, 3, "inv.0", 0);
        assert!(!out.contains("alloca") && !out.contains(CATCHING_BUFFER));
        assert!(out.contains(&format!(
            "= call {{ i32, i64 }} {helper}(ptr @give, ptr %l1, double %x), !dbg !7"
        )));
        assert!(out.contains("br i1 %gos.cc.0.f, label %bb3, label %inv.0"));
        assert!(out.ends_with("  %r = extractvalue { i32, i64 } %gos.cc.0.a, 1\n"));
    }

    #[test]
    fn a_void_call_with_no_arguments_parses() {
        let call = CallLine::parse("call preserve_mostcc void @gos_rt_tick()").expect("parses");
        assert_eq!(call.ret, "void");
        assert!(call.args.is_empty());
        assert_eq!(call.words(), 1);
    }
}
