//! Centralized registry of every diagnostic code Gossamer emits.
//!
//! Each entry pairs a stable code (e.g. `"GT0001"`) with a
//! one-paragraph explanation rendered by `gos explain CODE`. Front-end
//! crates emit the code; this module owns the explanation text.
//!
//! Invariants enforced by `tests/registry.rs`:
//! - every code emitted by the compiler appears here exactly once,
//! - codes are sorted alphabetically,
//! - explanation text is non-empty.

/// Stable code-to-explanation table consumed by `gos explain CODE` and
/// by `gossamer_lint::lint_explanation`. Sorted alphabetically by code.
pub const REGISTRY: &[(&str, &str)] = &[
    (
        "GL0001",
        "Declares a `let` binding whose name is never read.\n\
            Prefix the name with `_` to silence explicitly (e.g. `_tmp`)\n\
            when the binding is intentional but unused.",
    ),
    (
        "GL0002",
        "A `use` declaration whose imported name is never referenced.\n\
            Remove the import or reference the name in the file.",
    ),
    (
        "GL0003",
        "A binding marked `mut` that is never reassigned. Drop the `mut`\n\
            keyword.",
    ),
    (
        "GL0004",
        "`return expr` at the tail of a block is the same as writing `expr`\n\
            by itself. Prefer the tail form for symmetry with the rest of\n\
            the expression language.",
    ),
    (
        "GL0005",
        "`if cond { true } else { false }` is the same as `cond`. The\n\
            inverted form is `!cond`.",
    ),
    (
        "GL0006",
        "`x == true` reads worse than `x`, and `x == false` reads worse\n\
            than `!x`. Drop the literal.",
    ),
    (
        "GL0007",
        "A `match` with a single arm reads better as `if let PATTERN = ...`.\n\
            Single-arm `match` is almost always a half-written exhaustive match.",
    ),
    (
        "GL0008",
        "A `let` binding shadows an earlier one: in the same block, or in a\n\
            nested block over a `let mut` of an enclosing one. The nested case\n\
            is usually an assignment written as a declaration: `let status =\n\
            \"done\"` inside an `if` leaves the outer `status` as it was. Assign\n\
            it with `status = ..`, or rename one of them to make the data flow\n\
            obvious.",
    ),
    (
        "GL0009",
        "`let _ = expr?` silently discards an error. Either handle the\n\
            `Err` branch explicitly or propagate with `?` so the caller sees it.",
    ),
    (
        "GL0010",
        "An empty `{}` block is almost always a mistake. Add an explicit\n\
            `()` tail if the block is intentional.",
    ),
    (
        "GL0011",
        "`panic!` inside `main` aborts without a clean exit code. Return a\n\
            `Result` from `main` and use `?` so the error propagates.",
    ),
    (
        "GL0012",
        "Calling `.clone()` on a literal or already-copied value is\n\
            redundant. Drop the call.",
    ),
    (
        "GL0013",
        "`!!x` collapses to `x` when `x: bool`. If the double negation is\n\
            intentional for truthiness coercion, use an explicit cast.",
    ),
    (
        "GL0014",
        "Assigning a variable to itself does nothing. The statement is\n\
            usually the residue of a refactor - remove it.",
    ),
    (
        "GL0015",
        "`todo()` and `unimplemented()` are placeholders, not shippable\n\
            expressions. Implement the branch before merging.",
    ),
    (
        "GL0016",
        "`if true { ... }` / `while false { ... }` - the branch is\n\
            decided at compile time. Drop the control-flow construct.",
    ),
    (
        "GL0017",
        "`let x = expr; x` at the tail of a block is just `expr`. Drop\n\
            the needless binding.",
    ),
    (
        "GL0018",
        "`if a { if b { ... } }` can be combined into\n\
            `if a && b { ... }`. Easier to scan.",
    ),
    (
        "GL0019",
        "Both branches of the `if` are identical. Drop the branch and\n\
            keep the body once.",
    ),
    (
        "GL0021",
        "`if cond { return X } else { Y }` - the `else` is unreachable\n\
            fall-through. Un-nest the `else` body.",
    ),
    (
        "GL0022",
        "Comparing a value to itself is always `true` (for `==`, `<=`,\n\
            `>=`) or `false` (for `!=`, `<`, `>`). Use the constant.",
    ),
    (
        "GL0023",
        "`x + 0`, `x - 0`, `x * 1`, `x / 1` all equal `x`. The operation\n\
            adds nothing but noise.",
    ),
    (
        "GL0024",
        "`let x = ()` binds the unit value, which is almost never useful.\n\
            Drop the `let`.",
    ),
    (
        "GL0025",
        "Equality against a float literal is almost never what you want -\n\
            floating-point arithmetic rarely produces the exact bit pattern.\n\
            Compare `(x - y).abs() < eps` with an explicit tolerance.",
    ),
    (
        "GL0026",
        "`else {}` adds no information. Drop the else and let the `if`\n\
            stand alone.",
    ),
    (
        "GL0027",
        "`match b { true => ... false => ... }` is an `if` in disguise.\n\
            Rewrite as `if b { ... } else { ... }`.",
    ),
    (
        "GL0028",
        "`(x)` without a trailing comma is a needless pair of parens -\n\
            `x` reads the same. `(x,)` is a one-tuple and means something\n\
            different. Closure parameters follow the same rule: write `|t|`,\n\
            not `|(t)|`.",
    ),
    (
        "GL0029",
        "`!(a == b)` is just `a != b`. Prefer the direct operator.",
    ),
    (
        "GL0030",
        "Three or more nested `if / else if` layers are hard to skim.\n\
            Rewrite as `match` on the discriminant.",
    ),
    (
        "GL0031",
        "A literal range whose lower bound exceeds its upper bound is\n\
            empty. Swap the bounds or double-check the intent.",
    ),
    (
        "GL0032",
        "`\"a\" + \"b\"` can be written directly as `\"ab\"`. Let the\n\
            source reflect the final value.",
    ),
    ("GL0033", "`-(-x)` is `x`. The extra unary does nothing."),
    (
        "GL0034",
        "`if !cond { A } else { B }` scans better as `if cond { B }\n\
            else { A }`. Flip the branches and drop the `!`.",
    ),
    (
        "GL0035",
        "Concatenating an empty string literal is a no-op. Drop the\n\
            `\"\" +` or `+ \"\"`.",
    ),
    (
        "GL0036",
        "`println(\"\")` already writes a newline. Don't pass `\"\\n\"`\n\
            and don't call it twice to emit a blank line.",
    ),
    (
        "GL0037",
        "Two match arms share the same body. Either collapse them with\n\
            `|` alternation or extract the shared body into a helper.",
    ),
    (
        "GL0038",
        "Three consecutive statements `let tmp = a; a = b; b = tmp` swap\n\
            two bindings via a temporary. Prefer a destructuring assignment\n\
            once the language supports it, or at minimum document why the\n\
            swap is needed.",
    ),
    (
        "GL0039",
        "Two back-to-back assignments to the same place - the earlier\n\
            value is dead before it's read. Drop the first or consolidate\n\
            the logic into one statement.",
    ),
    (
        "GL0040",
        "Integer literals of five or more digits are easier to scan with\n\
            `_` as thousands separators: `1_000_000` instead of `1000000`.",
    ),
    (
        "GL0041",
        "`|x| f(x)` is a closure that just forwards to `f`. Pass `f`\n\
            directly.",
    ),
    (
        "GL0042",
        "An `if cond { } else { body }` is the same as `if !cond { body }`.\n\
            Invert the condition and drop the empty branch.",
    ),
    (
        "GL0043",
        "`match b { true => 1, false => 0 }` is an `if` in disguise that\n\
            happens to return an integer. Prefer `if b { 1 } else { 0 }`.",
    ),
    (
        "GL0044",
        "`fn f() -> () { ... }` is the same as `fn f() { ... }`. The\n\
            explicit `-> ()` is noise.",
    ),
    (
        "GL0045",
        "`let _: () = expr` annotates the binding with the unit type. If\n\
            `expr` was going to return `()` anyway, the annotation is noise.\n\
            If it wasn't, the annotation forces a coercion - use a plain\n\
            statement instead.",
    ),
    (
        "GL0046",
        "`match x { _ => expr }` always runs `expr` - the `match` adds\n\
            nothing. Drop the `match` (and add `let _ = x` if evaluating\n\
            the scrutinee has side effects).",
    ),
    (
        "GL0047",
        "`if (cond) { ... }` wraps the condition in a single-tuple\n\
            expression. Drop the parens: `if cond { ... }`.",
    ),
    (
        "GL0048",
        "`match () { ... }` has exactly one reachable arm. Drop the match\n\
            and run the body directly.",
    ),
    (
        "GL0049",
        "`panic()` with no argument leaves the post-mortem with nothing\n\
            to render. Always pass a brief explanation.",
    ),
    (
        "GL0050",
        "`loop {}` with no body busy-waits forever at 100% CPU. Add a\n\
            `break`, a `continue`, or replace with a real wait primitive.",
    ),
    (
        "GL0051",
        "A counted loop only assigns the same value to every element of a\n\
            sequence. Use `.fill(value)` to state the operation directly.",
    ),
    (
        "GL0052",
        "A scan calls `s.substring(i, i + 1)`, allocating a String per step.\n\
            `substring` takes byte offsets, so `s.byte_at(i)` reads the same\n\
            position directly as an `i64`. Note that `s[i]` is not that byte:\n\
            indexing counts Unicode scalars and yields a `char`.",
    ),
    (
        "GL0055",
        "A signature with no return type answers a unit, so the value the\n\
            body's tail expression produces is discarded and the caller reads\n\
            the unit the signature promises. Return it with `-> T`, or write\n\
            `-> ()` to say the discard is deliberate.",
    ),
    (
        "GL0056",
        "An expression statement that only computes - a path, a literal,\n\
            arithmetic over them - and hands its value to nothing. A newline\n\
            followed by `-`, `*`, or `&` starts a NEW statement, so a\n\
            continuation meant as part of the line above becomes one of these.\n\
            Join it to that line (end the previous line with the operator, or\n\
            parenthesise), or bind what it computes.",
    ),
    (
        "GL0057",
        "A type, trait, enum variant, associated type, or type parameter\n\
            whose name is not `UpperCamelCase`, as Rust spells them: `Point`,\n\
            `HttpServer`, `KeyA`. A foreign type keeps its C spelling.",
    ),
    (
        "GL0058",
        "A function, method, parameter, local, field, or module whose name is\n\
            not `snake_case`, as Rust spells them. A single name in a pattern\n\
            matches a variant, struct, or const it names and binds otherwise, so\n\
            a binding written `Width` reads as a variant it is not. A foreign or\n\
            `#[export]` function and a `#[repr(C)]` struct's fields keep their C\n\
            spelling.",
    ),
    (
        "GL0059",
        "A const or static whose name is not `SCREAMING_SNAKE_CASE`, as Rust\n\
            spells them. A single name in a pattern matches the const it names,\n\
            so `limit =>` compares against a const `limit` rather than binding\n\
            a new name. A foreign static keeps its C spelling.",
    ),
    (
        "GL0060",
        "A struct literal writes a field with exactly the value the field\n\
            declares as its default. A literal that leaves the field out takes\n\
            the default, so the written value says nothing; leave it out.\n\
            `gos lint --fix` drops it.",
    ),
    (
        "GL0061",
        "`#[derive(Default)]` on a struct whose every field declares a\n\
            default. Such a struct already answers `T::default()` and `T {}`\n\
            from its own defaults. `gos lint --fix` drops `Default` from the\n\
            derive.",
    ),
    (
        "GL0062",
        "An `as` conversion that can change the value: a narrowing integer\n\
            cast (`v as u8` with `v: i64`), a signed and unsigned swap, a float\n\
            to an integer, or between `char` and a type too narrow for it. `as`\n\
            keeps an integer's low bits and saturates a float, silently. Say\n\
            which you mean: `v.try_into()` answers `Err` when the value does not\n\
            fit, `(v & 0xFF) as u8` keeps the low bits, `v.clamp(0, 255) as u8`\n\
            saturates, and `x.round().clamp(0.0, 255.0) as u8` rounds and\n\
            saturates a float. A cast the compiler can see fits (a literal in\n\
            range, a widening cast, a mask, a clamp to the target's range) is\n\
            not reported.",
    ),
    (
        "GL0063",
        "A closure stored in a value it captures: `o.callback = Some(|| o.x)`,\n\
            or `handlers.push(|| handlers.len())`. The value holds the closure\n\
            and the closure holds the value, so neither is ever released, and\n\
            the runtime does not collect the cycle. Capture a weak reference\n\
            instead: in `[weak o] || ..` the name `o` is, inside the body, an\n\
            `Option` that is `None` once the value is gone.",
    ),
    (
        "GL0064",
        "A remainder compared with a positive number while the value divided\n\
            may be negative: `n % 2 == 1`. `%` keeps the sign of the value it\n\
            divides, so `-3 % 2` is `-1` and the comparison is false for every\n\
            negative odd `n`. Test oddness with `n % 2 != 0`, or compare the\n\
            remainder in `0..k` with `n.rem_euclid(k) == r`. A value shown to be\n\
            at least zero is not reported.",
    ),
    (
        "GL0065",
        "A task's handle bound by `let task = spawn(..)` and never used.\n\
            Nothing joins the task, so `main` can go on, and finish, before the\n\
            task's work is done. Call `task.join()` where that work must be\n\
            finished; a task meant to run on its own is spawned without a\n\
            binding.",
    ),
    (
        "GL0066",
        "A `sync::MutexCell` written with a value read from it under a separate\n\
            lock: `counter.set(counter.get() + 1)`. The read and the write each\n\
            take the lock, so a write another goroutine makes between them is\n\
            lost. `counter.update(|n| n + 1)` holds the lock across both.",
    ),
    (
        "GL0068",
        "Calling `.unwrap()` can panic when the value is `None` or `Err`.\n\
            Handle the missing value or error with `match`, `if let`, or `?`;\n\
            use `.unwrap_or(..)` when a fallback is appropriate. If a panic is\n\
            intentional, `.expect(\"reason\")` gives it a useful message.",
    ),
    (
        "GL0069",
        "A whole number of days, as a `Duration`, added to or taken from a\n\
            `time::Time`: `t + Duration::from_secs(86_400)`. A `Duration` is\n\
            elapsed time, so across a daylight-saving change the wall clock\n\
            lands an hour off the time of day. `t.add_date(0, 0, 1)?` moves the\n\
            calendar date and keeps the time of day.",
    ),
    (
        "GL0070",
        "A `sync::Mutex` held around nothing but a `sync::MutexCell`'s calls:\n\
            `let guard = m.lock()` and then only `counter.get()` and\n\
            `counter.set(..)`. The cell takes its own lock on every call, so the\n\
            `Mutex` adds a second lock that every goroutine must take, in the same\n\
            order, to stay clear of a deadlock. Do the whole change in one\n\
            `counter.update(|value| ..)` and drop the `Mutex`. A section that\n\
            also does other work, such as writing a file, is not reported.",
    ),
    (
        "GL0071",
        "A call of a `std::iter` function that is the method of the same name on\n\
            its first argument: `iter::map(xs, f)` is `xs.map(f)`, and\n\
            `xs |> |v| iter::filter(v, p)` is `xs.filter(p)`. The language\n\
            writes these pipelines one way, as method chains, so a reader\n\
            meets one vocabulary. `iter::range(a, b)` is `(a..b).collect()`.\n\
            `gos check --fix` rewrites each call. The `iter::` spellings are\n\
            to be removed in a later release; `iter::once`, `iter::empty`,\n\
            `iter::repeat`, `iter::sort_by`, and `iter::sort_by_key`, which have\n\
            no method twin, stay.",
    ),
    (
        "GL0072",
        "`max`, `min`, or `clamp` written as a free function: `max(a, b)`,\n\
            `math::max(x, y)`. Each is a method of the value it bounds,\n\
            `a.max(b)`, `x.clamp(lo, hi)`, which works on every number type,\n\
            where `math::max` takes only `f64`. `gos check --fix` rewrites each\n\
            call.",
    ),
    (
        "GL0073",
        "`to_json(v)` or `from_json::<T>(text)` (and the TOML and YAML twins),\n\
            the prelude names for `json::encode(v)` and `json::decode::<T>(text)`.\n\
            The language spells serde one way, through the format's module.\n\
            `gos check --fix` rewrites a call in a file that imports the module.",
    ),
    (
        "GL0074",
        "An empty `Vec`, `Map`, or `Set` built with `Vec::new()`, `Map::new()`,\n\
            or `Set::new()`. Each has a literal, `#[]`, `{}`, and `#{}`, which is\n\
            the one spelling of an empty one. `with_capacity` asks for something\n\
            more and is not reported, nor is `T::new()` of a collection with no\n\
            literal (`Queue`, `Stack`, `Deque`, the heaps, the `BTree` types).",
    ),
    (
        "GL0075",
        "A collection's method called through its type: `Map::insert(m, k, v)`,\n\
            `Vec::len(xs)`. At an ordinary call site that is the method call\n\
            `m.insert(k, v)`, which is how the language writes it. The qualified\n\
            form stays for a method passed as a value. `gos check --fix`\n\
            rewrites each call.",
    ),
    (
        "GL0076",
        "A count kept with `m.insert(k, m.get_or(k, 0) + by)`. That is a\n\
            counter, written `m.inc(k)` or `m.inc(k, by)`, which reads and writes\n\
            the entry once and checks the count against overflow in the map's\n\
            value type. Only a statement whose answer is unused is reported, as\n\
            `insert` answers the value it replaced and `inc` the new count.",
    ),
    (
        "GL0077",
        "A struct literal field filled from the binding of its own name and\n\
            written twice: `Point { x: x, y: y }`. The shorthand `Point { x, y }`\n\
            is the one spelling. `gos check --fix` rewrites each field.",
    ),
    (
        "GL0078",
        "A file whose imports are several `use` declarations side by side.\n\
            One `use { .. }` holds them all, which is the one layout:\n\
            `use {std::{env, fs}, util::add}`, one entry per line once it\n\
            passes 100 columns. Imports separated by a comment, or under a\n\
            `#[cfg(..)]`, are left as written. `gos check --fix` merges them.",
    ),
    (
        "GL0079",
        "A call of a std item that was removed because it is a second\n\
            spelling of another: `strings::trim(s)` is `s.trim()`,\n\
            `option::map(o, f)` is `o.map(f)`, `bits::count_ones(x)` is\n\
            `x.count_ones()`, `bufio::read_to_string(p)` is\n\
            `fs::read_to_string(p)`. The language keeps one spelling per job.\n\
            The finding is an error no attribute lowers; `gos check --fix`\n\
            rewrites each call.",
    ),
    (
        "GL0080",
        "A panic that can run while a `sync::Mutex` is held, after one\n\
            `sync::MutexCell` was written and before the section writes another.\n\
            The panic leaves the first value changed and the second not, and\n\
            poisons the lock. Keep both values in one `MutexCell` of a struct\n\
            and change them in one `update`, which stores nothing when its\n\
            closure panics. A panic after the guard's `unlock()` is not\n\
            reported.",
    ),
    (
        "GL0081",
        "A type written `str`. Gossamer has one string type, `String`, and\n\
            `str` is another name for it. `gos check --fix` writes `String`.",
    ),
    (
        "GL0082",
        "Two locks taken in opposite orders: one path holds `a` while it\n\
            takes `b`, another holds `b` while it takes `a`, so two goroutines\n\
            can each take their first lock and wait forever for the second.\n\
            The orders are followed through calls to functions, with each\n\
            parameter read as the argument passed. Take the locks in one order\n\
            everywhere, or guard the state with one lock.",
    ),
    (
        "GL0083",
        "An assignment to a `mut` binding that a `match`, `if let`, or\n\
            `while let` copied out of a `&mut` value. Matching on a `&mut`\n\
            binds a list-shaped part as a `&mut` into the value, but a number,\n\
            `bool`, or `char` as a copy. In `Link(next, mut v) => v += 10`,\n\
            the list keeps its old number. To change the value, replace the\n\
            part through the reference: `*node = Link(*next, v + 10)`. To\n\
            change a local copy on purpose, write `let mut copy = v` first.",
    ),
    (
        "GM0001",
        "Generic monomorphization received a type substitution that the\n\
                     compiler does not yet support - typically a generic parameter\n\
                     instantiated with a non-scalar (Vec, HashMap, struct). Track\n\
                     A's P8 widens this; in the meantime, instantiate the generic\n\
                     with a scalar (i64 / bool / f64) or write a non-generic\n\
                     specialisation.",
    ),
    (
        "GM0002",
        "A `match` arm is unreachable because an earlier arm already\n\
                     covers every value its pattern would match. Drop the dead\n\
                     arm or refine the earlier pattern so the later one becomes\n\
                     reachable.",
    ),
    (
        "GM0003",
        "A value allocated inside an `arena { }` block is used after the\n\
                     block exits. The arena frees its memory in one shot at the\n\
                     closing brace, so the reference would dangle - a use-after-free.\n\
                     Keep only a scalar or already-outside summary (assigning to an\n\
                     outer binding, pushing into an outer container, sending on a\n\
                     channel, returning, or capturing in a goroutine/closure are the\n\
                     escapes the check rejects), or allocate the value before the\n\
                     block. The raw `runtime::arena_push/pop` primitive is unchecked.",
    ),
    (
        "GP0001",
        "The parser saw a token where it expected a different one.\n\
                     Check for missing punctuation, an unmatched delimiter, or an \n\
                     out-of-place keyword.",
    ),
    (
        "GP0002",
        "The parser reached end-of-file in the middle of a construct.\n\
                     Finish the expression, statement, or item - or remove it.",
    ),
    (
        "GP0003",
        "A balanced construct (block, tuple, array, string literal) was\n\
                     left unterminated. Add the matching closing delimiter.",
    ),
    (
        "GP0004",
        "Comparison operators like `==` / `!=` / `<` are not associative.\n\
                     Parenthesise the operands: `(a == b) && (b == c)`.",
    ),
    (
        "GP0005",
        "Range operators (`..`, `..=`) are not associative.\n\
                     Parenthesise the operands: `(a..b)..c`.",
    ),
    (
        "GP0006",
        "A braced struct literal in the scrutinee of `if`/`while`/`match`\n\
                     is ambiguous with the block that follows.\n\
                     Wrap the literal in `(...)`.",
    ),
    (
        "GP0007",
        "The right-hand side of `|>` must be a callable: a function\n\
                     reference, a method call (which receives the piped value as\n\
                     its last positional argument), or a closure.",
    ),
    (
        "GP0008",
        "Assignment (`=`, `+=`, …) only appears at statement position.\n\
                     If you need an expression, return the right-hand side\n\
                     directly.",
    ),
    ("GP0009", "An integer literal is required at this position."),
    ("GP0010", "A string literal is required at this position."),
    (
        "GP0011",
        "A tuple index must be a plain decimal integer (`p.0`, `p.1`).\n\
                     Hex, binary, or octal indices are not accepted.",
    ),
    (
        "GP0012",
        "A label identifier is required after the leading `'`.",
    ),
    (
        "GP0013",
        "An attribute is malformed. Accepted forms are `#[attr]`,\n\
                     `#[attr(args)]`, and `#[attr = value]`.",
    ),
    (
        "GP0014",
        "A `use` declaration could not be parsed. Check the path for\n\
                     stray punctuation or an unfinished brace list.",
    ),
    (
        "GP0015",
        "Two consecutive tokens formed something the parser does not\n\
                     recognise. Most often a missing operator or comma.",
    ),
    (
        "GP0016",
        "Foreign functions are declared at module level in an\n\
                     `unsafe extern \"C\" { fn name(params) -> ret }` block (or\n\
                     `\"system\"`) and called inside `unsafe { }`. Any other\n\
                     `extern` form is rejected: an extern block without `unsafe`,\n\
                     an item in it that is not a bodyless, non-generic `fn`, an\n\
                     `extern \"C\" fn` with a body, or another ABI. A Gossamer\n\
                     function is given to C by writing `#[export]` (or\n\
                     `#[export(\"symbol\")]`) on a plain `fn`. Rust crates are\n\
                     still reached through `[rust-bindings]`.",
    ),
    (
        "GP0017",
        "An expression nested past the parser's hard recursion limit.\n\
                     Surfaced as a guard against adversarial input; split the\n\
                     expression into smaller helpers so the parse tree stays\n\
                     within the limit.",
    ),
    (
        "GP0018",
        "The lexer rejected a token before parsing could continue. The diagnostic identifies the malformed string, comment, escape, or token spelling.",
    ),
    (
        "GP0019",
        "Executable statements are allowed only in the entry file. Module bodies contain declarations; move the statement into a function.",
    ),
    (
        "GP0020",
        "An entry file cannot contain both bare top-level statements and an explicit fn main. Move the statements into main, or use the implicit entry form.",
    ),
    (
        "GP0021",
        "A `format` template's placeholder is `{}`, which takes the next argument,\n\
                     or a binding or field path (`{name}`, `{p.x}`, `{t.0}`), either with an\n\
                     optional specification (`{:>8}`, `{name:.2}`). A number (`{0}`) or any\n\
                     other expression is not a template placeholder: pass the value as an\n\
                     argument, or write the string as `f\"...\"`, whose placeholders hold any\n\
                     expression (`f\"{x + 1}\"`). A spec is fill, alignment, sign, zero-pad,\n\
                     width, precision, and radix or exponent (`:>8`, `:+08.3`, `:#x`, `:.2e`),\n\
                     or `?`.",
    ),
    (
        "GP0022",
        "Automatic serialization cannot be generated because a named field has an unsupported type. Change that field to a serializable type or provide a supported representation.",
    ),
    (
        "GP0023",
        "The number of positional format arguments differs from the number of positional placeholders. Add or remove placeholders to make them match.",
    ),
    (
        "GP0024",
        "Format macros require a literal template so placeholders can be checked at compile time. Replace the computed template with a string literal.",
    ),
    (
        "GP0026",
        "The inclusive range operator always needs an upper bound. Supply the bound, or use an exclusive open range.",
    ),
    (
        "GP0027",
        "`$` was written where an expression belongs. It used to spell the\n\
            slot a `|>` step filled; a step that needs the value in a\n\
            particular slot is now a closure, as in `x |> |v| f(a, v)`. A\n\
            method already chains, as in `x.trim()`, and a callback is a\n\
            closure or a function named in value position.",
    ),
    (
        "GP0029",
        "Every match arm needs an arrow after the pattern and optional guard.",
    ),
    (
        "GP0030",
        "A match arm has an arrow but no result expression. Add the value or block that the arm should produce.",
    ),
    (
        "GP0031",
        "Expression-bodied match arms on the same line require a comma boundary. Add a comma, or begin the next arm on a new line.",
    ),
    (
        "GP0032",
        "A bracket spelling that used to build a container is no longer syntax. Construct the container through its type instead: `Type::new()` for an empty one, or `Type::from([a, b, c])`.",
    ),
    (
        "GP0033",
        "A triple-quoted string spanning several lines carried text on the\n\
                     same line as its opening `\"\"\"`. The body starts on the next\n\
                     line, and the indentation it shares with the closing `\"\"\"`\n\
                     is stripped from every line.",
    ),
    (
        "GP0034",
        "A `const` or `static` item was declared without a type annotation.\n\
                     These items are never inferred from their initialiser, so the type\n\
                     is written after the name: `const EPS: f64 = 1e-12`.",
    ),
    (
        "GP0035",
        "A slice pattern wrote more than one `..`. One rest binding splits the\n\
            elements into a prefix and a suffix, as in `[first, ..rest, last]`;\n\
            a second `..` has no elements left to describe.",
    ),
    (
        "GP0036",
        "A struct literal wrote more than one `..base` functional update. Keep a\n\
            single base value and list every field you want to override\n\
            explicitly.",
    ),
    (
        "GP0037",
        "A `let` whose pattern can fail to match was written without an `else`\n\
            block. Give the failure a diverging path: `let Some(x) = opt else\n\
            { return }`.",
    ),
    (
        "GP0038",
        "A visibility was written with a restriction Gossamer does not have.\n\
            The three visibilities are private (no annotation),\n\
            `pub(package)`, and `pub`.",
    ),
    (
        "GP0039",
        "A serde turbofish named a type typed serde does not cover.\n\
            A codec is synthesized per concrete struct or enum whose fields the\n\
            synthesizer can classify, so a generic type, or a name that is not\n\
            a declared struct or enum, has none. Exchange a concrete type, read\n\
            the document dynamically with `json::parse`, or hand-write the\n\
            function. A free function may code its type parameters\n\
            (`fn decode<T>(s: String) -> Result<T, errors::Error> {\n\
            json::decode::<T>(s) }`): each call names every type in a turbofish\n\
            and runs a copy made for them. A method's type parameter, or a\n\
            function's with a const parameter beside its types, is this error.",
    ),
    (
        "GP0040",
        "A `use` path was written with the hyphens a package name may carry.\n\
            `-` is subtraction, never part of an identifier, so the path stops\n\
            at the first one and the rest reads as an expression. A\n\
            dependency's module name is its package name with each `-`\n\
            replaced by `_`, so `pgsql-gos` is imported as `use pgsql_gos`.",
    ),
    (
        "GP0041",
        "A `|>` step wrote its own arguments, so the piped value has no slot\n\
            left. The pipe composes free functions; a step that writes other\n\
            arguments is a closure whose parameter is that slot, as in\n\
            `x |> |v| f(a, v)`. No argument order is assumed, so a data-first\n\
            callee such as `|v| fs::write(v, bytes)` reads the same as a\n\
            data-last one. `--fix` puts the parameter in the trailing slot,\n\
            which a data-first callee does not want, so confirm the slot is\n\
            the one the call needs.",
    ),
    (
        "GP0042",
        "A binding or an assignment wrote its targets as a parenthesised\n\
            tuple. The comma-separated list is the one spelling: `let a, b =\n\
            value` and `a, b = x, y`. Parentheses group a pattern only where\n\
            one sits beside others - a `match` arm, a `for` binding, a\n\
            parameter, or a nested element of the list itself, as in\n\
            `let a, (b, c) = 1, (2, 3)`. `--fix` drops the outer pair.",
    ),
    (
        "GP0043",
        "A `mod` declaration ended in `;`. A statement ends at its newline\n\
            here, and a trailing semicolon is invalid everywhere else in the\n\
            language; this was the one form that asked for one. Write\n\
            `mod name`. `--fix` drops the semicolon.",
    ),
    (
        "GP0044",
        "A callable type was written as `fn`, `FnMut`, or `FnOnce`. The\n\
            language has one callable type, `Fn(args) -> ret`: there is no raw\n\
            function-pointer shape and no `FnMut` / `FnOnce` distinction to\n\
            draw. `--fix` rewrites the spelling.",
    ),
    (
        "GP0045",
        "An argument label was bound with `=`. Every keyed form in the\n\
            language binds with `:` - a struct field, a map entry, a `cohort`\n\
            header setting - and `=` at a call site reads as the assignment it\n\
            is elsewhere. Write `name: value`. `--fix` rewrites the separator.",
    ),
    (
        "GP0046",
        "`unsafe fn`, `unsafe impl`, or `unsafe trait` was written. None of\n\
            them withholds anything: the one operation `unsafe` permits,\n\
            calling a function declared in an `unsafe extern \"C\"` block, is\n\
            written inside an `unsafe { }` block. `--fix` drops the keyword.",
    ),
    (
        "GP0047",
        "An opaque alias was written `type X = new T`. `new` reads as\n\
            allocation to a reader arriving from any other language, and the\n\
            concept has a standard name: write `newtype X = T`.",
    ),
    (
        "GP0048",
        "`go` was written. Every goroutine is a `spawn` attached to the\n\
            enclosing cohort, and `main` is an implicit root cohort, so\n\
            nothing a program starts is left unaccounted for: a failure is\n\
            reported, and no goroutine outlives the block that started it.\n\
            `go` evaluated its operands at the spawn site while a closure\n\
            body runs in the child, so `--fix` hoists an operand that\n\
            computes a value into a temporary before the `spawn`.",
    ),
    (
        "GP0049",
        "A compiler-known call was written with a `!`. The set of such names\n\
            is closed and recognised at the `(`, so there is nothing a sigil\n\
            disambiguates: `println(..)`, `format(..)`, `matches(..)`, and the\n\
            rest are ordinary calls. The first argument is still the template\n\
            when it is a string literal, and a lone argument renders on its\n\
            own. `--fix` drops the `!`.",
    ),
    (
        "GP0050",
        "An `enum Name : R` named a representation that is not an unsigned\n\
            width. A discriminant is a count, so its store is unsigned: write\n\
            `enum Name : u8 { .. }`, with a width between 1 and 64 bits.",
    ),
    (
        "GP0051",
        "`regex!` or `sql!` was written. Both moved into their modules:\n\
            `regex::compile(\"…\")` and `sql::statement(\"…\")`. A literal\n\
            argument is still validated while the program is compiled, and\n\
            the module keeps its name rather than becoming a global.",
    ),
    (
        "GP0052",
        "A build-time validated call was handed something other than a\n\
            literal. `sql::statement` and `regex::compile` check their literal\n\
            while the program is compiled, so it has to be there to check. A\n\
            statement built at run time is an ordinary `String`, and a pattern\n\
            built at run time goes to `regex::new`, which answers a `Result`.",
    ),
    (
        "GP0053",
        "A `Display` implementation declared its rendering as `to_string`.\n\
            Both rendering contracts declare one method that answers a\n\
            `String`, so both are written `fn fmt`; the `impl` header is what\n\
            decides which channel a value reaches, `{}` taking `Display` and\n\
            `{:?}` taking `Debug`. `x.to_string()` still renders through\n\
            `Display`.",
    ),
    (
        "GP0054",
        "A type was written as `&T`. Gossamer has no shared references, so\n\
            write `T`. Passing a value does not copy it, and a function changes\n\
            the caller's variable only through a `&mut T` parameter. For example,\n\
            `fn f(m: &Map)` becomes `fn f(m: Map)`. `--fix` removes the `&`. On a\n\
            `let`, it removes a `: &[T]` annotation, since a local cannot be a\n\
            slice.",
    ),
    (
        "GP0055",
        "An expression was written as `&x`. Gossamer has no shared\n\
            references, so write `x`. `let b = a` and `f(a)` do not copy `a`, and\n\
            `b` does not change when `a` does. A function changes the caller's\n\
            variable only through `&mut`, written `f(&mut a)` at the call. `--fix`\n\
            removes the `&` except in two cases. On a line that starts with `&(`\n\
            or `&[`, removing it would join the line to the one above. In\n\
            `let b = &a`, if the code then changes `a` and uses `b`, `b` would\n\
            keep the old value, so that change is left to you.",
    ),
    (
        "GP0056",
        "A cohort header used the retired `context:` isolation spelling.\n\
            `context::Context` is the cancellation type a cohort may one\n\
            day inherit; this setting decides whether a child gets an OS\n\
            thread of its own, so it is `isolation: Isolation::Shared` or\n\
            `isolation: Isolation::Thread`. `--fix` rewrites it.",
    ),
    (
        "GP0057",
        "A string literal handed to `regex::compile` is not a pattern the\n\
            regex engine compiles. The literal is compiled while the program is\n\
            parsed, with the engine and settings `regex::compile` uses at run\n\
            time, so the call would only ever answer `Err`.",
    ),
    (
        "GP0058",
        "A string literal handed to `sql::statement` is not a well-formed\n\
            statement: it is empty, or its parentheses do not balance. The\n\
            statement is checked while the program is parsed.",
    ),
    (
        "GP0059",
        "A range pattern bound is a literal, or a primitive integer limit such\n\
            as `i64::MIN` or `u8::MAX`, which stands for its literal. Any other\n\
            path - a `const`, a static, an enum variant - is not a bound: match\n\
            it with a guard instead (`n if n >= LOW => ..`).",
    ),
    (
        "GP0060",
        "A struct literal was written without parentheses in an `if`, `while`,\n\
            `match`, or `for` head. There a `{` opens the body, so the literal\n\
            is ambiguous with it: write `for v in (Fib { a: 0, b: 1 }) { .. }`.",
    ),
    (
        "GP0061",
        "The source used a feature the language declines on purpose.\n\
            The declined features are `async` and `.await`, generators,\n\
            exceptions, lifetimes, `move` closures, `dyn` trait objects,\n\
            `impl Trait` types, generic associated types, specialization,\n\
            union types, classes, user or procedural macros, and\n\
            comprehensions. Each has one replacement, which the help names.",
    ),
    (
        "GP0062",
        "A `#[derive(Default)]` struct has a field with no zero value.\n\
            A field of a declared struct or enum takes that type's own\n\
            `default()`, so the type needs `#[derive(Default)]` or an\n\
            `impl Default`, or the struct needs a hand-written `default`.",
    ),
    (
        "GP0063",
        "An `f\"...\"` string holds an empty `{}` placeholder. An interpolated\n\
            string has no arguments to fill placeholders in order, so each one holds\n\
            the expression it renders: `f\"{total}\"`, `f\"{a + b:.2}\"`. To fill `{}`\n\
            placeholders in order from arguments, call `format(\"...\", a, b)`.",
    ),
    (
        "GP0064",
        "`vec![...]` was written. Gossamer has no macros to build a Vec: the\n\
            literal `#[1, 2, 3]` is a `Vec`, `[1, 2, 3]` is a fixed array, and\n\
            `#[0; n]` is a `Vec` of `n` zeros. `gos check --fix` rewrites `vec!` to `#`.",
    ),
    (
        "GP0065",
        "An `f\"...\"` string holds a `{` that no `}` closes, or a `}` that no\n\
            `{` opened. A placeholder is `{expr}` or `{expr:spec}`; a literal brace\n\
            is written twice, `{{` or `}}`.",
    ),
    (
        "GP0066",
        "A binary operator other than `|>` began a line. A line break before\n\
            an operator never continues the expression above it: a line starting\n\
            with `||`, `|`, `-`, `&`, or `*` begins a new statement, so `|| expr`\n\
            on its own line is always a closure. To continue an expression, end\n\
            the previous line with the operator; `gos check --fix` moves it.",
    ),
    (
        "GP0067",
        "A closure is a statement of its own, so its value is never read. A line\n\
            starting with `||` or `|` begins a closure rather than continuing the\n\
            expression above, so `let ok = a` followed by `|| b` on the next line\n\
            is `let ok = a` and an unused closure. To continue a logical or, end\n\
            the line above with `||` (`gos check --fix` moves it); to keep the\n\
            closure, bind it with `let`.",
    ),
    (
        "GP0068",
        "A serde attribute is malformed, misplaced, or conflicts with another.\n\
            Each attribute has one place it takes effect. On a struct or enum, `#[rename_all(\"rule\")]` respells every\n\
            field or variant without its own `#[rename]` (rules: `lowercase`,\n\
            `UPPERCASE`, `camelCase`, `PascalCase`, `snake_case`,\n\
            `SCREAMING_SNAKE_CASE`, `kebab-case`, `SCREAMING-KEBAB-CASE`). On an\n\
            enum, `#[tag(\"member\")]` writes each variant as one object holding\n\
            that member; its variants are unit, struct, or one-field variants\n\
            holding a struct. On a variant, `#[rename(\"name\")]`. On a field of a\n\
            struct or struct variant, `#[rename(\"key\")]`, `#[skip]`, `#[default]`\n\
            (the type's zero value), and `#[default(value)]` with a literal of the\n\
            field's type, `None`, or a unit variant of its enum. Two fields or\n\
            variants written under one name are also reported.",
    ),
    (
        "GP0069",
        "A function in a type's body has a name more than one of the traits\n\
            the type lists declares. A body function implements the one listed\n\
            trait that declares its name, so with two the declaration does not\n\
            say which; the compiler never picks. `Display` and `Debug` both\n\
            declare `fmt`: list one on the type and write the other as a\n\
            standalone `impl Debug for T { fn fmt(&self) -> String { .. } }`.",
    ),
    (
        "GP0070",
        "The source text holds a Unicode bidirectional control character\n\
            (U+202A to U+202E or U+2066 to U+2069), inside a\n\
            string, a character literal, a comment, or anywhere else. These\n\
            characters reorder how an editor or a review tool displays the\n\
            line without changing what compiles, so the code a reader sees is\n\
            not the code that runs (the Trojan Source attack, CVE-2021-42574).\n\
            Write the character as an escape inside the literal instead:\n\
            `\"\\u{202E}\"`.",
    ),
    (
        "GP0071",
        "An identifier reads as a name it is not (Unicode UTS #39). Either it\n\
            mixes letters of more than one script - `is_\u{430}dmin` holds a\n\
            Cyrillic `\u{430}` among Latin letters - or its letters render\n\
            like a different name of the same file. An editor and a review\n\
            tool show the two alike, so a reader checks one function and the\n\
            program calls another. Spell the name in one script, and give\n\
            names that mean different things spellings that read differently.",
    ),
    (
        "GP0072",
        "A function was declared without a body outside a trait and an\n\
            `extern` block. A trait's required method states a signature each\n\
            impl fills in, and an `extern` function's body lives in the\n\
            foreign library; any other function needs its body in braces,\n\
            since a call to it has nothing to run.",
    ),
    (
        "GR0001",
        "A name used in source could not be resolved to a declaration.\n\
                     Check the spelling, whether a `use` brings the name into scope,\n\
                     and whether the item is visible at this location.",
    ),
    (
        "GR0002",
        "A path was found in the wrong namespace - for example a value\n\
                     where a type was expected, or a module where a value was\n\
                     expected. Re-check the import target.",
    ),
    (
        "GR0003",
        "Two items in the same module share a name. Rename one of them\n\
                     or move it into a distinct `mod`.",
    ),
    (
        "GR0004",
        "A `use` declaration imported the same name twice. Drop the\n\
                     duplicate or rename one of the imports with `use ... as ...`.",
    ),
    (
        "GR0005",
        "The `use` names a module path that does not exist.\n\
                     A `std::` module has exactly one canonical path (e.g. JSON\n\
                     lives at `std::encoding::json`); check `gos doc` or the\n\
                     stdlib reference for it. A `crate::` / `super::` / `self::`\n\
                     path names a module of this package or an item one declares,\n\
                     and a file is a module: add the file that declares it, or\n\
                     correct the path.",
    ),
    (
        "GR0006",
        "A container spelling that a canonical name replaced. Each container has exactly one name - import and write that one.",
    ),
    (
        "GR0007",
        "The `use` names a module that exists but an item that module does\n\
                     not export. Check the item spelling; `gos doc std::<module>`\n\
                     lists every name a module exports.",
    ),
    (
        "GR0008",
        "An item declared without `pub` is visible only inside the module\n\
                     that declares it and that module's descendants. Write `pub` on\n\
                     the declaration to let other modules name it.",
    ),
    (
        "GR0009",
        "A bare enum-variant name that two or more enums declare. Variant\n\
                     dispatch identifies a variant by name, so write the enum out -\n\
                     `Shape::Circle` rather than `Circle`.",
    ),
    (
        "GR0010",
        "A `mod name;` declaration whose module source was never supplied.\n\
                     Out-of-line modules are filled in from the project layout\n\
                     (`name.gos` or `name/mod.gos` beside the entry), so this\n\
                     names a file the build did not find - or a file outside any\n\
                     project, where the layout is not read at all.",
    ),
    (
        "GR0011",
        "A bare name that some module in this unit declares but which is not\n\
                     in this scope. A module's items are reached through a path\n\
                     (`util::add`) or an import (`use util::add`); the file layout\n\
                     declares the module, and the import brings its names in.",
    ),
    (
        "GR0012",
        "A `typeInfo::<T>()` named a type with nothing to reflect. The\n\
                     reflection surface describes a struct's fields or an enum's\n\
                     variants, so the type has to be one this program declares,\n\
                     and a unit struct - which has no fields - has nothing to\n\
                     return.",
    ),
    (
        "GR0013",
        "A call gave an argument a name its callee does not declare, gave\n\
                     the same one twice, wrote a positional argument after a named\n\
                     one, or named an argument on a method more than one type\n\
                     declares differently. A name selects a parameter, so it has to\n\
                     name one, name it once, and - because the positions after a\n\
                     name are no longer in written order - be followed only by\n\
                     further names.",
    ),
    (
        "GR0014",
        "A parameter default was not a value known while compiling. The\n\
                     default is spliced into every call that leaves the parameter out,\n\
                     so it has to be a literal (`10`, `-1`, `true`, `\"\"`), a `const` or\n\
                     associated const, integer arithmetic over those, a `comptime`\n\
                     expression, a variant (`Mode::Fast`, `None`, `Some(4)`), a\n\
                     function, or a struct construction, tuple, array, or collection\n\
                     literal built from those. Every name in it is resolved where the\n\
                     function is declared, so each call receives the value the\n\
                     declaration means. A call to a function, a closure, a `static`,\n\
                     or another parameter's value is computed at run time and rejected.",
    ),
    (
        "GR0015",
        "A call left a parameter with neither an argument nor a default.\n\
            Once names and defaults are in play the argument count is a poor\n\
            description of the problem - a call can supply the declared\n\
            number of arguments and still leave a parameter unfilled - so\n\
            this names the parameters instead. Give each one a value,\n\
            positionally or by name, or declare a default for it.",
    ),
    (
        "GR0016",
        "A path named a dependency package that this file does not import.\n\
            A dependency's module is reached only through the import that\n\
            names the package it comes from, so `use \"example.com/lib\"`\n\
            states the provenance the bare path leaves implicit. Add the\n\
            import, or alias it with `use \"example.com/lib\" as name`.",
    ),
    (
        "GR0017",
        "A `break` or `continue` has no loop to act on: either none encloses\n\
                     it, or the label it names is not on any enclosing loop. A closure\n\
                     body is a separate function, so a loop outside it is not a target.",
    ),
    (
        "GR0018",
        "A path named one of the compiler-known calls - `println`,\n\
            `format`, `panic`, and the rest of the fixed set. Each expands\n\
            where it is written and the runtime binds no callable for it,\n\
            so the path has nothing to call or pass as a value. Write it\n\
            as `name(..)`; it needs no import.",
    ),
    (
        "GR0019",
        "Two dependency packages are reached under one module name. A `-` is\n\
            not part of an identifier, so a package name carrying one is\n\
            reached from source as the same name with `_` in its place -\n\
            which two packages can share (`a/pgsql-gos` and `b/pgsql_gos`\n\
            both become `pgsql_gos`). Every path headed by that name would be\n\
            ambiguous. Give one of them a name of its own in\n\
            `[dependencies]`, or import each through `use \"id\" as name`.\n\
            The same holds for a dependency reached under a name the package\n\
            already gives a module or an item at its root (`src/trace.gos`\n\
            beside a dependency named `trace`): rename the module, or give\n\
            the dependency another name in `[dependencies]`.",
    ),
    (
        "GR0020",
        "A `fn` or a binding was declared under one of the compiler-known\n\
            call names - `println`, `format`, `matches`, and the rest of the\n\
            fixed set. Each expands where it is written, so the declaration\n\
            could never be reached. Give it a name of its own.",
    ),
    (
        "GR0021",
        "A std free function was called with its data argument in the slot\n\
            it occupied before every module took its data first. The call\n\
            still means what it did, so nothing else in the body is\n\
            affected; write the data argument first, which is what makes\n\
            `iter::map(xs, f)` read as the `xs.map(f)` it stands for.",
    ),
    (
        "GR0022",
        "A `match` arm's pattern is a single name that no variant, struct,\n\
            or const in scope answers, and it is one or two edits from a\n\
            variant's name. A single name matches a value when it resolves to\n\
            a unit variant, a struct, or a const, whatever its case, and binds\n\
            otherwise, so this arm would match every value. Write the variant\n\
            to match it, or a lowercase name to bind the value.",
    ),
    (
        "GR0023",
        "A function whose body walks `typeInfo::<T>()` over its own type\n\
            parameter, codes it through a typed serde turbofish\n\
            (`json::decode::<T>`), or calls such a function with it is\n\
            specialised once per type it is called with, and the call is what\n\
            names that type. A call without a turbofish names\n\
            none, so there is no specialisation for it to reach. Write the type\n\
            at the call: `describe::<Point>(p)`.",
    ),
    (
        "GR0024",
        "A `use path::*` whose path names no enum of this program. A glob\n\
            import brings every variant of an enum into scope, as in\n\
            `use shapes::Kind::*`; a module's items are imported by name, as in\n\
            `use shapes::{area, Point}`.",
    ),
    (
        "GR0025",
        "An or-pattern's alternatives bind different names. Whichever\n\
            alternative matches, the arm reads the same names, so a name one\n\
            alternative binds and another does not would be unbound when that\n\
            other one matched. Bind the name in every alternative, or match the\n\
            alternatives in separate arms.",
    ),
    (
        "GR0026",
        "A field default reads `self` or another field of its struct. A\n\
            default is evaluated when a literal leaves its field out, before the\n\
            value it belongs to exists, so there is no `self` and no other field\n\
            to read: `struct S { a: i64 = 1, b: i64 = a + 1 }` has no `a` when\n\
            `b`'s default runs. A default may call functions and build values of\n\
            its own; a value that depends on other fields is computed where the\n\
            struct is built, or by a constructor function.",
    ),
    (
        "GT0001",
        "The type checker could not reconcile two types it expected to\n\
                     match. The primary label shows the location of the mismatch;\n\
                     the `note:` line names the conflicting types.",
    ),
    (
        "GT0002",
        "The type checker could not find a method with the supplied\n\
                     name on the receiver type. Check for a typo, a missing `use`,\n\
                     or a trait impl that lives in an unreachable module.",
    ),
    (
        "GT0003",
        "An operator (`+`, `*`, `==`, …) was applied to a type that does\n\
                     not implement it. Either change the operand type or implement\n\
                     the trait that backs the operator.",
    ),
    (
        "GT0004",
        "A `match` expression does not cover every possible value. Add\n\
                     an arm for the pattern(s) listed under `help:`.",
    ),
    (
        "GT0005",
        "The `as` cast is restricted to a whitelist of conversions:\n\
                     numeric <-> numeric, `bool`/`char` -> integer, `u8` -> `char`,\n\
                     a fieldless enum -> an integer type holding every variant's\n\
                     discriminant, and same-type no-ops. Struct, payload-carrying\n\
                     enum, and String sources are rejected. Use a conversion\n\
                     method when you need serialisation; `as` does not run code.",
    ),
    (
        "GT0006",
        "A struct field access (`x.field`) referenced a name that the\n\
                     receiver type does not declare. Check the field name or the\n\
                     receiver's actual type - generics and inference often resolve\n\
                     this once the surrounding code is more constrained.",
    ),
    (
        "GT0007",
        "A `Result<T, E>` expression was used as a statement without its\n\
                     value being handled. If the operation failed the error is\n\
                     silently ignored, which is almost always a bug.\n\n\
                     Three ways to fix this:\n\
                     - Propagate with `?`: `do_something()?` (requires the\n\
                       enclosing function to return `Result`).\n\
                     - Match explicitly: `match do_something() { Ok(v) => …, Err(e) => … }`.\n\
                     - Acknowledge and discard: `let _ = do_something()` - this\n\
                       silences GT0007 but leaves the error unhandled; only\n\
                       appropriate when the operation is best-effort.\n\n\
                     SPEC §9 requires every `Result` value to be handled.",
    ),
    (
        "GT0008",
        "An expression, type, or pattern nested past the type-checker's\n\
                     hard recursion limit. Emitted on adversarial input that\n\
                     survives parsing; rewrite the construct with smaller helpers\n\
                     so the typechecker stays within its guard.",
    ),
    (
        "GT0009",
        "An integer literal overflows the value range of its declared\n\
                     type-suffix (e.g. `300i8`, `99999999999999999999i64`). The\n\
                     literal is treated as `TyKind::Error` so downstream typing\n\
                     does not cascade; pick a wider suffix or shrink the literal.",
    ),
    (
        "GT0010",
        "A string escape that the parser accepted but cannot be validly\n\
                     decoded (out-of-range `\\u{...}`, surrogate code point,\n\
                     non-ASCII `\\x..`). Fix the escape so the resulting Unicode\n\
                     scalar value is in range.",
    ),
    (
        "GT0011",
        "A `<T: Bound>` clause names a trait the resolver does not know\n\
                     about. Check the spelling, or bring the trait into scope so\n\
                     the bound can be enforced.",
    ),
    (
        "GT0012",
        "An enum declares more variants than the one-byte heap\n\
                     discriminant can index (256). Split the enum or group\n\
                     variants into nested enums.",
    ),
    (
        "GT0013",
        "A closure was passed to a std combinator the checker has no\n\
                     signature row for, so its parameter type cannot be inferred.\n\
                     Annotate the parameter (`|x: String| ...`) or bind the\n\
                     payload through a typed `match`.",
    ),
    (
        "GT0015",
        "A std free function was used as a first-class value, but the\n\
                     signature catalogue carries no fixed parameter list for it, so\n\
                     it cannot be rewritten into the closure that calls it. Write\n\
                     the closure yourself: `|x| f(x)`. A compiler-known call is not\n\
                     a function and reports GR0018 instead.",
    ),
    (
        "GT0016",
        "`json::render` / `json::encode` was handed an enum value (often\n\
                     a `Result` missing its `?`). Enums have no JSON form; unwrap\n\
                     first, or use `to_json::<T>` for a struct.",
    ),
    (
        "GT0017",
        "A generic call instantiates a type parameter with a concrete\n\
                     type that does not implement a required trait bound. Add the\n\
                     `impl Trait for Type` or pass a type that already does.",
    ),
    (
        "GT0018",
        "A call supplied the wrong number of arguments for the callee's\n\
                     declared arity. The VM aborts on this and the native backend\n\
                     drops or zero-fills the mismatched arguments, so it is\n\
                     rejected at check time. Pass exactly as many arguments as the\n\
                     function declares parameters.",
    ),
    (
        "GT0019",
        "A path `Enum::Variant` named a variant the enum does not\n\
                     declare. The resolver leaves the path unresolved and the\n\
                     program faults at runtime; check the variant spelling against\n\
                     the enum declaration.",
    ),
    (
        "GT0021",
        "`value[index]` was used on a type that cannot be indexed. Only\n\
                     `[T]`, `[T; N]`, `Vec<T>`, and `String` support indexing. The\n\
                     VM faults (GX0001) and the compiled tier reads through the\n\
                     value as a base pointer (segfault), so it is rejected at check.",
    ),
    (
        "GT0022",
        "`value(args)` was used on a type that is not callable. Only `fn`\n\
                     items, `fn(..)` pointers, and `Fn(..)` values can be called.\n\
                     The VM faults (GX0001) and the compiled tier emits a call\n\
                     through a non-function symbol, so it is rejected at check.",
    ),
    (
        "GT0023",
        "`value.N` positional access was used on a non-tuple, or `N` is\n\
                     past the tuple's arity. The VM faults (GX0004) and the compiled\n\
                     tier reads out-of-object memory, so it is rejected at check.",
    ),
    (
        "GT0024",
        "A `type` alias expands to itself through a cycle (`type A = B;\n\
                     type B = A`), so it has no underlying type. Every use is\n\
                     ill-typed, so it is rejected at check.",
    ),
    (
        "GT0025",
        "A `#[derive(...)]` named a trait that synthesizes nothing.\n\
                     Gossamer value types compare, order, hash, and copy by value\n\
                     automatically, so only Debug, Default, PartialEq, Eq,\n\
                     PartialOrd, and Ord are derivable; everything else is either\n\
                     automatic or implemented with `impl Trait for T`.",
    ),
    (
        "GT0027",
        "A `match` / `if let` arm patterns a `json::Value` scrutinee with a\n\
                     `json::Value::Object(..)` / `::Array(..)` / `::Int(..)` (etc.)\n\
                     constructor. `json::Value` is an opaque dynamic-document handle\n\
                     with no matchable discriminant, so the pattern silently falls\n\
                     through on the VM and faults on the compiled tiers. Rejected at\n\
                     check; read the document with the dynamic accessors instead\n\
                     (`json::as_i64` / `json::as_str` / `json::get` / `json::keys`).",
    ),
    (
        "GT0028",
        "`.downgrade()` was called on a by-value type with no runtime RC\n\
                     header - a scalar (`i64` / `bool` / ...), an `Option` /\n\
                     `Result`, or another packed value. `Weak<T>` is a non-owning\n\
                     pointer into a reference-counted allocation, so the compiled\n\
                     tiers read a header off the value's bits and fault (SIGSEGV),\n\
                     while the VM returns a bogus handle. Rejected at check;\n\
                     downgrade a heap aggregate (struct / payload enum) instead.",
    ),
    (
        "GT0029",
        "An `option::*` or `result::*` combinator received its data argument\n\
                     in the wrong position. These functions are data-last: pass the\n\
                     closure first and the `Option` or `Result` value last.",
    ),
    (
        "GT0030",
        "An assignment targeted a binding that was not declared `mut`.\n\
                     Bindings are immutable by default, so a place rooted at one\n\
                     cannot be written with `=` or a compound `+=` / `-=` / ... .\n\
                     Declare it `let mut name`, or `mut name` in a parameter list or\n\
                     pattern. A number, `bool`, or `char` that a `match` takes out of\n\
                     a `&mut` value is a copy, so `mut` would change only the copy:\n\
                     replace the part that holds it through the reference instead.\n\
                     Writing through a `&mut T` reference stays allowed regardless of\n\
                     the pointer binding's own mutability.",
    ),
    (
        "GT0031",
        "An assignment targeted a place reached through a read-only\n\
            reference. Source code has no shared `&` (GP0055), so only a\n\
            reference the toolchain makes is read-only; write through a\n\
            `&mut` reference to a mutable place instead.",
    ),
    (
        "GT0032",
        "A mutable reference was requested for a place rooted at an immutable binding.\n\
                     Declare the source binding `mut` before taking `&mut`.",
    ),
    (
        "GT0033",
        "A nominal struct or enum value was destructured without naming its\n\
                     declared struct or variant. Use the named pattern so field layout\n\
                     cannot be bypassed by an anonymous tuple pattern.",
    ),
    (
        "GT0034",
        "A struct constructor used syntax that does not match its declaration.\n\
                     Named structs use braces and named fields; tuple structs use\n\
                     parentheses and positional fields.",
    ),
    (
        "GT0035",
        "A struct initializer omitted a required field. Supply every declared\n\
                     field, or use an explicit constructor that provides defaults.",
    ),
    (
        "GT0036",
        "A struct initializer specified the same field more than once. Remove\n\
                     the duplicate so each field has exactly one value.",
    ),
    (
        "GT0037",
        "A struct initializer supplied more positional values than the type has\n\
                     fields. Remove the extra values or use the correct constructor.",
    ),
    (
        "GT0041",
        "A lazy iterator was formatted or printed directly. Consume it with a\n\
                     terminal such as `.collect()`, `.count()`, or `.fold(...)` first.",
    ),
    (
        "GT0042",
        "A lazy iterator binding was used after an adapter or terminal consumed\n\
                     its state. Build a fresh iterator for the second traversal.",
    ),
    (
        "GT0043",
        "A second named mutable reference would overlap an active `&mut` binding.\n\
                     Named mutable references are exclusive for their lexical scope.\n\
                     End or narrow the earlier borrow before taking another `&mut` to the\n\
                     same root binding.",
    ),
    (
        "GT0044",
        "A generic function's return type parameter could not be inferred from\n\
                     its arguments or expected result. Add an explicit type annotation\n\
                     or turbofish type argument.",
    ),
    (
        "GT0045",
        "The `?` operator was used on a value that is not `Option` or `Result`,\n\
                     or in a function whose return type cannot propagate that family.\n\
                     Handle the value explicitly or change the enclosing return type.",
    ),
    (
        "GT0046",
        "A call omitted `&mut` for a parameter that can modify its argument.\n\
                     Ensure the source binding uses `let mut`, then pass its place as\n\
                     `&mut value`. An existing `&mut T` value can be forwarded directly.",
    ),
    (
        "GT0047",
        "A plain `let` used an irrefutable assignment position with a literal or\n\
                     another pattern that may fail. Use `if let` or `match` for a\n\
                     refutable pattern, or bind the value to a name.",
    ),
    (
        "GT0048",
        "A `let &...` or `let &mut ...` pattern was applied to a non-reference\n\
                     initializer. Borrow the initializer explicitly, or remove the\n\
                     reference marker to bind the value directly.",
    ),
    (
        "GT0049",
        "A bare `[T]` names an unsized slice and cannot be stored as a local,\n\
            field, or return value. A parameter takes `[T]` directly, and\n\
            `&mut [T]` writes through to the sequence it views. For a local,\n\
            drop the annotation, or write `[T; N]` for a fixed-size array or\n\
            `Vec<T>` for a growable one.",
    ),
    (
        "GT0050",
        "A method that changes sequence length or capacity was called on a fixed array or slice. Those operations require `Vec<T>`. Arrays and mutable slices can still mutate existing elements and use non-resizing methods.",
    ),
    (
        "GT0051",
        "A fixed array length was not known at compile time. Array lengths are part of `[T; N]`, so `[value; N]` requires a constant `N`. Use an explicit `Vec<T>` construction when the length is only known at runtime.",
    ),
    (
        "GT0052",
        "A reference would escape the lexical storage boundary that keeps its\n\
                     referent valid, such as a return, aggregate field, closure,\n\
                     channel, or goroutine. Keep the reference local or pass an owned\n\
                     value across that boundary. A closure passed straight to an eager\n\
                     sequence method (`xs.map(|x| x + self.base)`) runs before the\n\
                     call returns, so it may read a reference.",
    ),
    (
        "GT0053",
        "An access conflicts with an active lexical reference to the same root\n\
                     binding. End or narrow the existing borrow before reading,\n\
                     mutating, resizing, or borrowing that place incompatibly.",
    ),
    (
        "GT0054",
        "A reference pattern attempted to copy an aggregate referent by value.\n\
                     Bind the reference itself, or destructure the owned aggregate\n\
                     without a reference pattern.",
    ),
    (
        "GT0056",
        "A method was called on a generic parameter that none of its trait\n\
                     bounds declares. A parameter stands for every type a caller\n\
                     may supply, so its bounds are the whole of what it can do.\n\
                     Bound the parameter by a trait that declares the method.",
    ),
    (
        "GT0058",
        "A trait impl leaves out a method the trait declares without a\n\
                     default body. A call through the trait lowers to a direct\n\
                     call to each declared method, so every one needs a body.\n\
                     Add the missing method to the impl, or give it a default\n\
                     body in the trait.",
    ),
    (
        "GT0059",
        "A trait impl leaves out an associated type or constant the trait\n\
                     declares without a default. A projection through the trait\n\
                     has to land on a concrete item, so every impl supplies one.\n\
                     Add it to the impl, or give the trait a default.",
    ),
    (
        "GT0060",
        "A path projected an associated item that nothing in scope declares.\n\
                     Check the spelling against the trait's associated types and\n\
                     constants, or bound the parameter by the trait that declares\n\
                     the item.",
    ),
    (
        "GT0061",
        "An associated item reached through a trait has several candidate\n\
                     impls and none is singled out. Pin an associated type with\n\
                     an equality constraint on the bound, as in\n\
                     `T: Iterator<Item = i64>`; for an associated constant, name\n\
                     the concrete type or give the trait a default.",
    ),
    (
        "GT0062",
        "A value with no textual form was passed to a format macro: a\n\
                     runtime handle (`sync::Map`, `http::Client`, a middleware\n\
                     `Handler`), a function or closure, or a channel endpoint.\n\
                     Format an accessor, a call result, or the values that pass\n\
                     through the endpoint instead.",
    ),
    (
        "GT0063",
        "A method was called from outside the module whose `impl` block\n\
                     declares it, and the method is not `pub`. A method's\n\
                     visibility is declared on the method itself inside the\n\
                     `impl`, independently of the type's visibility: a `pub`\n\
                     type may keep private helpers. Add `pub` (or\n\
                     `pub(package)`) to the method, or call it through a public\n\
                     one.",
    ),
    (
        "GT0064",
        "A value from a `#[must_use]` function, or of a `#[must_use]`\n\
                     type, was used as a statement and discarded. The attribute\n\
                     marks values whose whole point is the value: dropping one\n\
                     means the call did nothing observable, or a guard was\n\
                     released immediately.\n\n\
                     Bind it (`let guard = acquire()`), consume it, or discard\n\
                     it deliberately with `let _ = expr`.",
    ),
    (
        "GT0065",
        "A struct field was read or written from outside the module that\n\
                     declares the struct, and the field is not `pub`. A field's\n\
                     visibility is declared on the field itself, so a `pub`\n\
                     struct may keep private ones: the type is part of the API\n\
                     while its representation is not.\n\n\
                     Add `pub(package)` or `pub` to the field, or reach it\n\
                     through a method the declaring module provides.",
    ),
    (
        "GT0066",
        "`.into()` was written between two types with no conversion\n\
                     behind it. A newtype (`newtype Id = i64`) converts\n\
                     to and from its own representation for free, because the\n\
                     two share one runtime value. A fixed array converts into\n\
                     the `Vec` of its element. Any other pair - including two\n\
                     distinct aliases over the same representation - needs an\n\
                     explicit `impl From<Source> for Target`.\n\n\
                     The same code covers `.into()` / `.try_into()` with no\n\
                     target at all. A conversion's target comes from the use\n\
                     site, never from the receiver, so a call nothing\n\
                     annotates has nothing to convert to. Annotate the\n\
                     binding, pass the call to a typed parameter, or return\n\
                     it.",
    ),
    (
        "GT0067",
        "A `for` loop's subject is not a sequence. A `Result` or an `Option`\n\
            holds at most one value and carries no element type: take the value\n\
            out first - with `?`, a `match`, `if let Some(v) = ..`, or\n\
            `unwrap_or(..)` - and iterate that. A `Deque`, `Queue`, `Stack`,\n\
            `MaxHeap`, or `MinHeap` is walked by taking its elements in turn:\n\
            `while let Some(x) = q.pop() { .. }` (`pop_front` on a `Deque`). Any\n\
            other type is walked through its `next`: implement `Iterator` for\n\
            it, or loop over one of its fields.",
    ),
    (
        "GT0068",
        "A `Deque`, `Queue`, `Stack`, `MaxHeap`, or `MinHeap` named an\n\
            element it cannot hold. Each holds one 8-byte slot per element, so\n\
            the element is a scalar: an integer of any width, `f32` / `f64`,\n\
            `bool`, or `char`. A `String`, a container, or an aggregate is\n\
            held in a `Vec`, or reached through a key in a `Map`. A heap also\n\
            orders its elements, comparing a slot as a signed 64-bit value, so\n\
            it declines `u64` / `usize`, whose range runs past what that\n\
            comparison orders.",
    ),
    (
        "GT0069",
        "A parameter wrote `&` in its pattern rather than in its type.\n\
            `fn f(&m: Map<String, i64>)` declares a parameter that takes a\n\
            map by value and then destructures it as a reference, where\n\
            `fn f(m: Map<String, i64>)` was meant. A parameter's type is\n\
            what declares whether the call passes a reference; `&` in the\n\
            pattern destructures a reference the type already names, so over\n\
            a non-reference type it has no referent to bind. Move the `&`\n\
            into the type, or drop it to take the value.",
    ),
    (
        "GT0070",
        "An `impl` header named a trait nothing declares. `impl Bogus for S`\n\
            reads as a promise to satisfy `Bogus`, but with no declaration to\n\
            check against, the block's methods are only inherent methods under\n\
            a misleading header - a misspelled trait name compiles clean and\n\
            nothing dispatches through it. Declare the trait, correct the\n\
            spelling, or drop the trait name to write a plain `impl S` block.\n\
            The built-in traits an `impl` may name are the operator traits\n\
            (`Add`, `Index`, `Neg`, ...), the conversions (`From`, `TryFrom`,\n\
            `Into`, `TryInto`), and `Display` / `Debug`.",
    ),
    (
        "GT0071",
        "A trait name was written where a type belongs. `fn f(x: Display)`\n\
            names behaviour, not a value's shape, and Gossamer has no `dyn`,\n\
            so there is no value whose type a bare trait is. Bound a generic\n\
            parameter by the trait instead - `fn f<T: Display>(x: T)` - or\n\
            name the concrete type the parameter takes.",
    ),
    (
        "GT0072",
        "An `impl Trait for Type` block defined an item the trait does not\n\
            declare. The header promises exactly the trait's contract, so an\n\
            extra `fn` would become an inherent method under a misleading\n\
            heading - `impl Display for Point { fn show(..) }` reads as part\n\
            of `Display` while nothing dispatches to it through the trait.\n\
            Move the item into an inherent `impl Point { .. }` block, or\n\
            declare it in the trait so every implementor supplies it.",
    ),
    (
        "GT0073",
        "Two implementations supply the same trait for the same type, so a\n\
            call through the trait has two bodies to reach and no rule picks\n\
            one. A `#[derive(Debug)]` counts as one of them: the derive\n\
            synthesizes the same rendering a written `impl Debug for T`\n\
            supplies. Keep one - merge the blocks, or drop the derive.",
    ),
    (
        "GT0075",
        "A shared `&` applied to a range index, or `&mut` applied to a range\n\
            of a `String`. `&mut seq[a..b]` over a Vec, array, or slice is a\n\
            mutable window of type `&mut [T]`: writes through it land in the\n\
            sequence. Any other borrow of a range would reference the fresh\n\
            copy the index makes. Pass the copy `seq[a..b]` to read it, or\n\
            `&mut seq[a..b]` to a `&mut [T]` parameter to write through it.",
    ),
    (
        "GT0078",
        "An assignment targets an expression that names no place. Only a\n\
            binding, a field, an index, or a dereference is writable - a\n\
            literal, a call result, and any other temporary name nothing to\n\
            write through. A destructuring assignment applies the same rule\n\
            to every element of its tuple; write `_` for an element to\n\
            discard.",
    ),
    (
        "GT0079",
        "A `Box<T>` / `Rc<T>` / `Arc<T>` wrapper was written. Every value is\n\
            heap-shared and reference-counted already, so the wrapper names no\n\
            choice the writer has to make. Write the inner type; `--fix`\n\
            strips the wrapper.",
    ),
    (
        "GT0080",
        "`String::parse` was called. The parse surface is one method per\n\
            type, such as `to_i64`, `to_u8`, `to_f64`, and `to_bool`: each\n\
            parses the whole string and returns an `Option<T>`. Add\n\
            `.ok_or(..)` where a `Result` is wanted. `--fix` rewrites the call.",
    ),
    (
        "GT0081",
        "An `enum Name : uN` named a width too narrow for its variants. A\n\
            declared width is exact - it is what the discriminant is stored\n\
            in - so it is never widened silently. Write a width that holds\n\
            every variant, or drop it and let the compiler pick.",
    ),
    (
        "GT0082",
        "A reference was passed where the parameter takes the value. A\n\
            parameter that is not `&mut` takes the value, and a reference\n\
            names one rather than being one, so the compiled tiers would\n\
            hand the callee the address. Write `*x`.",
    ),
    (
        "GT0083",
        "An assignment wrote through `*x` where `x` is not a reference. `*`\n\
            reaches the place a reference names, and a value has no such\n\
            place, so the write would reach nothing. Write the binding\n\
            directly, or make the parameter `&mut T` and pass `&mut` at the\n\
            call site.",
    ),
    (
        "GT0084",
        "An `impl` header named a trait the language supplies itself. Hashing,\n\
            copying, release, marker safety, and the `Into` / `TryInto` /\n\
            `IntoIterator` directions are decided by the language, not chosen\n\
            per type, so the block would declare a contract nothing dispatches\n\
            through and the behaviour would stay as it was. The diagnostic\n\
            names what the language does and what to write in the block's\n\
            place - a `From` impl on the target, a `defer`, an inherent\n\
            method - or remove the block.",
    ),
    (
        "GT0085",
        "A heap - a `MinHeap` or `MaxHeap` - named an element whose type\n\
            writes its own `cmp`. A heap keeps its elements in the order they\n\
            went in and reads them back with no comparator to call, so the\n\
            order the type declares would silently not be the order it\n\
            answers. A sequence orders on demand and does route through the\n\
            type's `cmp`, and a `BTreeSet` or `BTreeMap` seats its entries by\n\
            it: sort a `Vec<T>`, use a sorted set, or key the heap on a value\n\
            that carries the order.",
    ),
    (
        "GT0086",
        "A `spawn` was written in a function with no `cohort { }` of its own.\n\
            `spawn` attaches its child to the cohort the goroutine is inside at\n\
            that moment, which is dynamic state a signature says nothing\n\
            about: the child joins whatever cohort the caller happens to be\n\
            in, and the root cohort - whose extent is the process - when there\n\
            is none. Open a `cohort { }` around the spawns and the code that\n\
            collects from them. `main` is exempt: the root cohort's extent is\n\
            main's own, so a child there does not outlive the scope that owns\n\
            it.",
    ),
    (
        "GT0087",
        "`wrapping_add` or `wrapping_mul` was called as a method. Wrapping\n\
            arithmetic has one spelling, the operator: write `x +% y`,\n\
            `x -% y`, or `x *% y`, which wrap at the operands' declared width\n\
            on every tier. `--fix` rewrites the call.",
    ),
    (
        "GT0088",
        "A call to a function with a const generic parameter gave it no\n\
            value. A const parameter takes its value from the call: an explicit\n\
            `f::<4>(..)` argument, or the length of an array argument whose\n\
            type names it. Name the value with a turbofish.",
    ),
    (
        "GT0089",
        "A `Simd` or `Mask` vector named an element type, a lane count, or an\n\
            operation the vector type does not support. `Simd<T, N>` takes\n\
            `i8`, `u8`, `i16`, `u16`, `i32`, `u32`, `i64`, `u64`, `f32`, or `f64`\n\
            lanes and `N` of 2, 4, 8, or 16 (16 for lanes of 32 bits or fewer);\n\
            `Simd::splat`, `Simd::load`, `Simd::load_or`, `Simd::from_bits`, and\n\
            `Mask::from_bitmask` take their lane count from the annotated type,\n\
            and a swizzle's indices are a literal list, each below the lanes it\n\
            picks from.",
    ),
    (
        "GT0090",
        "A parallel adapter runs its callback on many workers at once, so the\n\
            callback must be one whose purity the compiler can decide: a closure\n\
            literal with a pure body, or a named pure function. A callable reached\n\
            through a binding is not decidable at the call site. A closure that\n\
            writes a container it captured is rejected for a stronger reason: the\n\
            capture is by managed reference, so every worker would write the same\n\
            container. Collect the results instead and combine them afterwards, or\n\
            use `cohort { }` with `spawn` for work that must perform effects. A\n\
            `par_chunks_mut` callback may also write the chunk it is handed.",
    ),
    (
        "GT0091",
        "`m.range(r)` on a `BTreeMap` reads its bounds from the range written\n\
            in the call, and each bound is a key: `m.range(\"b\"..\"d\")` over\n\
            `String` keys, `m.range(lo..=hi)`, `m.range(lo..)`, `m.range(..hi)`, or\n\
            `m.range(..)`. A range stored in a binding carries no bounds a key\n\
            can be compared with, so write the range in place.",
    ),
    (
        "GT0092",
        "A field was read from a closure parameter with no annotation, and\n\
            the closure is never handed to anything that says what it takes, so\n\
            nothing decides the parameter's type. The field's layout depends on\n\
            that type: annotate the parameter, `|r: http::Request| r.path`, or\n\
            pass the closure where its parameter type is known.\n\
            \n\
            The same code marks a pattern on a `&mut` value whose payload type is\n\
            decided only later: `let mut o = None`, then `if let Some(x) = &mut o`,\n\
            then `o = Some(1)`. A number binds as a copy and a list as a `&mut`,\n\
            so write the type at the declaration: `let mut o: Option<i64> = None`.",
    ),
    (
        "GT0093",
        "`?` hands an error of the operand's type to a function that answers\n\
            a different one. It converts when the function answers\n\
            `errors::Error` (any error, by its text) or a type with an\n\
            `impl From<E> for T` taking exactly the operand's error type. Otherwise\n\
            write that impl, change the function's error type, or convert first\n\
            with `.map_err(..)`.",
    ),
    (
        "GT0094",
        "A closure passed to a `[rust-bindings]` function's callback parameter\n\
            has a parameter or result whose type nothing in the program decides.\n\
            The binding's signature does not name its callback's types, and a\n\
            compiled program calls the closure through each type's register\n\
            class, so annotate each parameter (`|s: String| ..`) or use it in a way\n\
            that fixes its type.",
    ),
    (
        "GT0095",
        "An `impl` block names one of its own type parameters as its self type\n\
            (`impl<T: Named> Describe for T`), which would implement the trait for\n\
            every type. Gossamer declines blanket impls: write the `impl` for each\n\
            type that needs the trait, or take the bound in a generic function\n\
            (`fn describe<T: Named>(x: T) -> String`).",
    ),
    (
        "GT0096",
        "Two `impl` blocks define a method of the same name on one type: two\n\
            inherent blocks, an inherent block and a trait impl, two trait impls,\n\
            or impls for two instantiations of one generic type. A call names a\n\
            method by its receiver's type and the method's name, so only one body\n\
            could ever answer it. Rename one of the methods. `Display` and `Debug`\n\
            each define `fmt` without colliding, because `{}` and `{:?}` choose\n\
            between them.",
    ),
    (
        "GT0097",
        "A function declared in an `unsafe extern \"C\"` block is called\n\
            outside an `unsafe { }` block. The compiler cannot see what a\n\
            native function does with its arguments, so the call site states\n\
            that its author vouches for the call: `unsafe { strlen(s) }`.",
    ),
    (
        "GT0098",
        "A parameter or return type of a foreign function has no C\n\
            representation. A parameter is a scalar (an integer up to 64 bits,\n\
            `bool`, `f32`, `f64`), an `ffi::Ptr<T>` or `Option<ffi::Ptr<T>>`\n\
            (a `T *` that may be NULL), a C function pointer `Fn(..) -> R`, a\n\
            `#[repr(C)]` plain-data struct (passed by value, as C passes it), a\n\
            slice `[T]` of scalars or `#[repr(C)]` structs (a pointer to the\n\
            first element, read-only), or `&mut` one of these: `&mut` a scalar\n\
            or pointer is an out-parameter C writes back, and `&mut [T]` or\n\
            `&mut` a struct is a pointer whose writes come back. A return type\n\
            is a scalar, `()`, an `ffi::Ptr<T>`, an `Option<ffi::Ptr<T>>`, or a\n\
            `#[repr(C)]` plain-data struct.",
    ),
    (
        "GT0099",
        "An effect-looking attribute (`#[pure]`, `#[readonly]`, `#[effect]`,\n\
            `#[blocking]`, `#[nonblocking]`) is written on a foreign function.\n\
            Every foreign call is `unsafe` and has the foreign effect, whatever\n\
            the native function does, and the scheduler hands a worker off when\n\
            a foreign call blocks, so no declaration says either. Drop the\n\
            attribute.",
    ),
    (
        "GT0100",
        "A function declared in an `unsafe extern \"C\"` block is named as a\n\
            value: stored, passed, or returned rather than called. A foreign\n\
            function has no Gossamer body to point at; wrap the call in a\n\
            Gossamer function and pass that instead.",
    ),
    (
        "GT0101",
        "A function declared in an `unsafe extern \"C\"` block is active when\n\
            building for wasm32, where no native library exists to call into.\n\
            Gate the declaration with `#[cfg(not(target_family = \"wasm\"))]`\n\
            and give wasm32 a Gossamer implementation.",
    ),
    (
        "GT0102",
        "A library in the build declares functions in an `unsafe extern \"C\"`\n\
            block, and the root project's `project.toml` refuses native code\n\
            with `ffi = false`. Each library that does - the project, or a\n\
            dependency by its id - is reported once, with a label at every\n\
            declaration in the file that holds it. Remove `ffi = false` from\n\
            the root project's `[project]` table (or set it to `true`) after\n\
            reviewing what the declarations call; a dependency's own `ffi` key\n\
            does not count. Without the key a project allows native code, and\n\
            the standard library's own native calls are never refused.",
    ),
    (
        "GT0103",
        "An `std::ffi` operation that touches or forges native memory -\n\
            `ffi::read`, `read_at`, `write`, `write_at`, `alloc`, `free`,\n\
            `read_bytes`, `read_cstr`, `write_bytes`, `to_c_bytes`,\n\
            `fn_from_ptr`, `Ptr::from_address`, `Handle::from_ptr`, or\n\
            building a `Ptr` or `Handle` from an integer - is outside an\n\
            `unsafe { }` block. The compiler cannot check what the address\n\
            points at, so the call site says it vouches for it.",
    ),
    (
        "GT0104",
        "A foreign type, declared `type Name` in an `unsafe extern` block, is\n\
            used as a value: constructed, read or written through\n\
            `ffi::read`, or taken or answered by value by a foreign\n\
            function. Its layout belongs to the native library; reach it\n\
            only as `ffi::Ptr<Name>`, or `Option<ffi::Ptr<Name>>` where the\n\
            API allows NULL.",
    ),
    (
        "GT0105",
        "`ffi::Ptr<T>`, or an `ffi` memory operation over `T`, names a type\n\
            with no C layout, such as `String` or `Vec<u8>`. A pointee is a\n\
            scalar, an `ffi::Ptr`, `ffi::c_void`, a foreign type, or a\n\
            `#[repr(C)]` struct of plain data.",
    ),
    (
        "GT0106",
        "A value holding an `ffi::Ptr` or `ffi::Handle` is the answer of a\n\
            `comptime` block or is serialized. A native address means\n\
            nothing after compilation or in another process. Keep the\n\
            pointer at run time and store or send the data it points at.",
    ),
    (
        "GT0107",
        "A C function pointer parameter, written `Fn(..) -> R` in an\n\
            `unsafe extern` block, has a parameter or result with no C form.\n\
            A callback takes and answers scalars, `ffi::Ptr`, and\n\
            `Option<ffi::Ptr>`.",
    ),
    (
        "GT0108",
        "The argument for a C function pointer is a closure, or a function\n\
            whose signature differs from the declared one. Native code calls\n\
            a callback with no environment, so it is a top-level `fn` with\n\
            exactly the declared signature, passed by name; state it needs\n\
            travels through its `void *` argument as an `ffi::Handle`.",
    ),
    (
        "GT0109",
        "`ffi::offset_of::<T>(path)` cannot locate the field. The path is a\n\
            string literal naming a field of the `#[repr(C)]` plain-data struct\n\
            `T`, with `.` between the fields of nested structs\n\
            (`\"header.len\"`); the offset is computed while compiling, so a\n\
            path built at run time, or a field `T` does not have, is rejected.",
    ),
    (
        "GT0110",
        "An `ffi::Union<(A, B, ..)>` is a C union of its listed members. Each\n\
            member is plain data with a C layout (a scalar, an `ffi::Ptr`, a\n\
            fixed array, a `#[repr(C)]` struct, or another union), listed once,\n\
            and `Union::new`, `get`, and `set` take one of those member types:\n\
            the union is chosen by type, so a type it does not list, or one it\n\
            lists twice, has no meaning.",
    ),
    (
        "GT0111",
        "A C global declared `static NAME: T` in an `unsafe extern` block is\n\
            named anywhere but as the argument of `ffi::addr_of`, or\n\
            `ffi::addr_of` is given something other than a foreign static. The\n\
            global lives in native memory; reach it through its address,\n\
            `unsafe { ffi::read(ffi::addr_of(NAME)) }` and\n\
            `unsafe { ffi::write(ffi::addr_of(NAME), value) }`.",
    ),
    (
        "GT0112",
        "A foreign function in a project whose `gossamer-version` predates 0.67\n\
            takes a plain `#[repr(C)]` struct parameter. Before 0.67 such a\n\
            parameter passed a pointer to a copy of the struct (C `const T *`);\n\
            from 0.67 it passes the struct by value, as C, Rust, and Go spell it.\n\
            A C function that takes a pointer is declared with `&mut T` and\n\
            called with `&mut` the value, which `gos check --fix` writes; one that\n\
            takes the struct by value keeps the plain spelling once the project's\n\
            `gossamer-version` names 0.67 or later.",
    ),
    (
        "GT0113",
        "A function marked `#[export]` or `#[export(\"symbol\")]` cannot be\n\
            called from C as written. An exported function is a free, non-generic\n\
            `fn` (not a method), its symbol is a C identifier no other export\n\
            uses, and its parameters and result are what the C ABI carries:\n\
            scalars, `ffi::Ptr`, `Option<ffi::Ptr>`, and `#[repr(C)]` plain-data\n\
            structs. A buffer crosses as an `ffi::Ptr` and a length, which the\n\
            function reads through `unsafe { ffi::View::new(ptr, len) }`.",
    ),
    (
        "GT0114",
        "A spawned closure writes a binding it captured. A spawned closure\n\
            runs on another goroutine, so it takes a snapshot of each capture\n\
            where the `spawn` is written, and the write changes only the\n\
            goroutine's snapshot. Answer the value through `join()`, send it on a\n\
            channel, or keep it in a `sync::MutexCell`.",
    ),
    (
        "GT0115",
        "An `impl Sub for T` names a trait declared `trait Sub: Super`, and `T`\n\
            has no `impl Super for T`. A supertrait is part of the trait: every\n\
            type that implements the subtrait implements the supertrait too, so a\n\
            bound on the subtrait can rely on it. Add the supertrait's `impl`.",
    ),
    (
        "GT0116",
        "A shift by a literal amount outside `0..BITS` of the shifted type, such\n\
            as `x << 64` on an `i64` or `b >> 8` on a `u8`. A shift amount must be\n\
            below the type's width; at run time an amount out of range panics. To\n\
            take the amount modulo the width, write `<<%` or `>>%`.",
    ),
    (
        "GT0117",
        "A method call on a generic parameter names a method two of its traits\n\
            declare: two bounds, or a bound and one of its supertraits. A type has\n\
            one method per name (GT0096), so no type can implement both traits;\n\
            rename the method in one of them.",
    ),
    (
        "GT0118",
        "A callable runs on another goroutine, but it captures a binding the\n\
            code around it can still reach: one something writes, or one held by a\n\
            callable whose captures are not visible where it crosses, such as a\n\
            call's result, a field, a reassigned binding, or a closure's parameter.\n\
            A closure written at the `spawn` snapshots what it captures; any other\n\
            callable carries the bindings themselves. Spawn a named function or a\n\
            closure written at the `spawn`, and answer values through `join()`, a\n\
            channel, or a `sync::MutexCell`.",
    ),
    (
        "GT0119",
        "A call that needs an OS descriptor, such as `term::size` or\n\
            `fd::wait_readable`, takes the `fs::File` it belongs to, so the file\n\
            stays open while the call uses it. A descriptor read off the file with\n\
            `fd()` names whatever the OS reuses it for once the file closes; pass\n\
            the file itself. A bare integer names only a standard stream (0, 1,\n\
            or 2). A descriptor foreign code answered is `fs::File::from_raw(n)?`\n\
            when the program takes it over (the file closes it) or\n\
            `fd::Borrowed::from_raw(n)` when its owner keeps it open.\n\
            `gos check --fix` rewrites the argument.",
    ),
    (
        "GT0120",
        "A websocket connection is a `websocket::Conn`, a handle that closes\n\
            with its last holder; a parameter declared `i64` was passed where a\n\
            websocket call takes one. Declare it `websocket::Conn`, as a handler's\n\
            `fn handle(&self, ws: websocket::Conn)` does. `gos check --fix`\n\
            rewrites the declaration.",
    ),
    (
        "GT0121",
        "`&mut x` was passed where the parameter takes a value of its own.\n\
            A parameter that is not `&mut` holds a value of its own, and a `mut`\n\
            parameter writes only that copy, so nothing the callee writes would\n\
            reach `x`. Declare the parameter `&mut T` to have its writes reach\n\
            `x`, or pass `x` to hand the callee a value of its own.",
    ),
    (
        "GT0122",
        "A `[rust-bindings]` item answers a `#[derive(GosStruct)]` struct, and\n\
            the program declares no type of that name. The struct crosses field\n\
            by field into the program's struct that shares its name, so declare\n\
            `struct Name { .. }` with the Rust struct's fields, in the same order\n\
            and with the same types.",
    ),
    (
        "GT0123",
        "An ordering comparison (`<`, `<=`, `>`, `>=`) or an ordering method\n\
            (`sort`, `binary_search`, `min`, `max`) named a value whose type has no order: a\n\
            `Map`, a hash `Set`, a `json::Value`, or a sequence, tuple, or\n\
            `Option` / `Result` holding one. Compare with `==` / `!=`, or order\n\
            by a key the language orders (`sort_by_key`).",
    ),
    (
        "GT0124",
        "A typed serde call names a type holding a value with no JSON form.\n\
            The calls are `json::decode::<T>`, `json::encode::<T>`,\n\
            `json::from_value::<T>`, and the toml and yaml forms; the value is a channel, a function, a\n\
            handle, a `Result`, or a map keyed by other than `String`. Scalars,\n\
            `String`, `json::Value`, `Vec`, fixed arrays, tuples, `Option`,\n\
            `Map<String, V>`, and structs and enums of those (generic ones\n\
            included) code; decode the rest as `json::Value`.",
    ),
    (
        "GT0125",
        "A typed serde call names no type to decode into.\n\
            `json::from_value(value)` and `json::decode(text)` (and the `yaml::` and\n\
            `toml::` decodes) decode into the type their turbofish names\n\
            (`json::from_value::<Weather>(value)`), or the type a `let` declares\n\
            for the result (`let w: Weather = yaml::decode(text)?`).",
    ),
    (
        "GT0126",
        "An encode names a value whose type is, or holds, a type parameter.\n\
            `json::encode`, `json::encode_pretty`, `json::to_value`, `yaml::encode`,\n\
            and `toml::encode` write a value through a walk generated for one\n\
            concrete type, as `json::encode::<T>` does, so `fn text<T>(v: T) {\n\
            json::encode(v) }` has no walk to run. Name the parameter in a\n\
            turbofish, `json::encode::<T>(v)`, and the function is specialised\n\
            for each type its callers name (`text::<User>(u)`); or call the\n\
            encoder where the type is concrete and pass the text in.",
    ),
    (
        "GT0127",
        "A method of a trait impl does not match the trait's declaration of\n\
            it: its receiver (`self`, `&self`, `&mut self`, or none), its\n\
            parameter count, a parameter's type, or its return type differs. A\n\
            call through the trait passes and expects what the trait declares,\n\
            so the impl's method has to take and answer exactly that, with\n\
            `Self` meaning the implementing type. This holds the same for a\n\
            method written in a type's body (`struct S: Trait { fn m(..) }`):\n\
            a body function whose name a listed trait declares implements it,\n\
            and never falls back to an inherent method.",
    ),
    (
        "GT0128",
        "A generic function is named as a value, or called, with a type\n\
            argument nothing in the program fixes: `let f = id` with `f` never\n\
            called, or `fn none<T>() -> Option<T>` called where its answer is\n\
            never used. Every tier runs one instantiation of the function, so\n\
            each type argument has to be known. Name it with `id::<i64>`, give\n\
            the binding a function type (`let f: fn(i64) -> i64 = id`), or use\n\
            the value where its type is fixed.",
    ),
    (
        "GT0129",
        "A binding declared without a value (`let mut x: i64`) is read on a\n\
            path that has not assigned it. The value a `let` leaves out is\n\
            supplied by an assignment after it, so every path that reaches a\n\
            read has to assign the binding first: `if n > 5 { x = 10 }`\n\
            followed by a read of `x` reaches the read with no value when `n\n\
            <= 5`. Give the binding a value where it is declared, assign it in\n\
            every branch (an `else` included), or move the read inside the\n\
            branch that assigns it. A closure or a `defer` reads its bindings\n\
            where it is written, so they have to be assigned before it.",
    ),
    (
        "GT0130",
        "A `String`'s character is written by index: `s[0] = 'j'`. A `String`\n\
            is read by index (`s[i]` is a `char`) and never written in place,\n\
            since a character's UTF-8 width can differ from the one it would\n\
            replace. Build the new text instead: `s = s.replacen(old, new, 1)`,\n\
            or edit a `Vec<char>` from `s.chars().collect()` and join it back\n\
            with `cs.map(|c| c.to_string()).join(\"\")`.",
    ),
    (
        "GT0131",
        "A user type is written by index: `w[0] = 2` where `W` implements\n\
            `Index`. Its `index` method answers a value, so `w[i]` reads it but\n\
            names no storage to write. Write the field `index` reads from\n\
            (`w.items[i] = v`), or give the type a method that sets an element.",
    ),
    (
        "GT0132",
        "A `static mut` is read or written outside an `unsafe { }` block.\n\
            Every goroutine reaches the one cell with no lock, so two\n\
            goroutines writing it at once lose updates, and a `Vec`, `Map`, or\n\
            `String` held there can be torn. The `unsafe` block is the access\n\
            site vouching that nothing else touches the static at the same\n\
            time: `unsafe { COUNT += 1 }`. Keep state goroutines share in a\n\
            synchronized `static` instead: `static COUNT: sync::AtomicI64 =\n\
            sync::AtomicI64::new(0)` or `sync::MutexCell`.",
    ),
    (
        "GT0133",
        "An index the compiler can evaluate (a literal, a `const`, an\n\
            immutable binding a constant initializes, or arithmetic on them)\n\
            names no element of a fixed-size array: `[10, 20, 30][5]`, or\n\
            `t[i]` after `let i = 5`. The access would panic every time it\n\
            runs. Use an index in `0..N` for an array of `N` elements, or a\n\
            `Vec` and `get(i)` when the length is not fixed.",
    ),
    (
        "GT0134",
        "Integer arithmetic the compiler can evaluate has no value in its\n\
            type: an operation overflows, divides by zero, shifts by an amount\n\
            outside `0..BITS`, or a non-wrapping `as` casts a constant that\n\
            does not fit (`300 as u8`). A `const` or `static` initializer is\n\
            evaluated in its declared type at every step, as it would run, so\n\
            `const SPAN: i64 = 1_000_000_000 * 60 * 60 * 24 * 365 * 300`\n\
            overflows `i64` at its last multiplication; arithmetic in a body\n\
            whose operands are literals, constants, and immutable bindings of\n\
            them is checked the same way, as is any division by a constant\n\
            `0`. Each would panic every time it runs. Widen the type, change\n\
            the operands, or use a wrapping operator (`+%`, `*%`, `as%`) where\n\
            wrapping is meant.",
    ),
    (
        "GT0135",
        "A statement follows one that never completes: `return`, `break`,\n\
            `continue`, a call of `panic`, `todo`, `unimplemented`, or\n\
            `unreachable`, or an expression of type `!` such as\n\
            `process::exit(..)`, a `loop` nothing breaks out of, or an `if` /\n\
            `match` whose every branch leaves. The later statement can never\n\
            run. Delete it, or move it before the statement that leaves the\n\
            block.",
    ),
    (
        "GT0136",
        "A comparison (`==`, `!=`, `<`, `<=`, `>`, `>=`), or comparisons\n\
            joined by `&&` / `||`, is written as a statement, so its answer is\n\
            computed and dropped (CWE-482). `count == 5` on its own line\n\
            almost always meant the assignment `count = 5`, an `assert(count\n\
            == 5)`, or a condition. Write the one that was meant.",
    ),
    (
        "GT0137",
        "A map literal spells the same constant key twice, `{\"a\": 1,\n\
            \"a\": 2}`, or a set literal the same element twice. A map holds\n\
            one value per key, so the later entry silently replaces the\n\
            earlier one, and a set holds each element once. Keep one entry for\n\
            each key.",
    ),
    (
        "GT0138",
        "A `Map` key or `Set` element type is, or holds, a type with a\n\
            hand-written `impl PartialEq`, and the container never calls that\n\
            `eq`. A hashed `Map` / `Set` hashes and compares keys\n\
            structurally, field by field, and a `BTreeMap` / `BTreeSet` seats\n\
            them by `cmp`, which is structural unless the type writes its own.\n\
            Either way the container keeps two keys `eq` calls equal. Key on\n\
            exactly what `eq` compares (a tuple of those fields), or give the\n\
            type an `impl Ord` whose `cmp` answers 0 exactly when `eq` is true\n\
            and use a `BTreeMap` / `BTreeSet`.",
    ),
    (
        "GT0139",
        "An inner `let` hides an outer `let mut` binding that nothing assigns.\n\
            Nothing assigns the outer binding, borrows it mutably, or calls a\n\
            method on it, and the inner `let` declares a second binding, so the\n\
            outer one keeps its value and its `mut` is never used: `let mut status = \"pending\"`,\n\
            then `if ok { let status = \"done\" }`, leaves `status` pending.\n\
            Assign the outer binding (`status = \"done\"`), or drop its `mut`\n\
            and give the inner binding a name of its own.",
    ),
    (
        "GT0140",
        "A statement calls a method that answers a new value and changes\n\
            nothing, and drops that value: `name.to_uppercase()` on its own\n\
            line leaves `name` as it was. The methods of `String`, `Vec`, an\n\
            array, `Map`, `Set`, a number, a `char`, an `Option`, and a\n\
            `Result` that build a new value (`trim`, `replace`, `map`,\n\
            `filter`, `len`, `contains`, `abs`, ...) are refused this way;\n\
            the ones that change their receiver (`push`, `sort`, `insert`,\n\
            `clear`) are not. Bind the value, assign it back, or pass it on.",
    ),
    (
        "GT0141",
        "`&` or `|` (or `&=` / `|=`) with `bool` operands. Both sides are\n\
            evaluated, where `&&` and `||` stop at the first that decides, so\n\
            a guard such as `(s.len() > 0) & (s[0] == 'a')` still runs the\n\
            index it was written to protect. Write `&&` or `||`. `^` (exclusive\n\
            or) on `bool` stays legal: it has no short-circuit form.",
    ),
    (
        "GT0142",
        "`==` or `!=` compares a computed float, the result of arithmetic or\n\
            a call, with a literal its type cannot hold exactly, such as `0.1`\n\
            or `0.3`. A float holds binary fractions, so `0.1 + 0.2` rounds to\n\
            a neighbour of `0.3` and `a == 0.3` is false. Compare within a\n\
            tolerance, `(a - 0.3).abs() < 1e-9`. A literal the type holds\n\
            exactly (`0.5`, `0.0`, `1.0`) stays legal, as does comparing a\n\
            binding set straight from the same literal.",
    ),
    (
        "GT0143",
        "A struct or enum is sorted, compared with `<` / `<=` / `>` / `>=`,\n\
            passed to `min` / `max`, or used as a `BTreeMap` / `BTreeSet` key\n\
            or a heap element, and declares no order. Equality is structural\n\
            and automatic, but an order is a choice the type makes:\n\
            `#[derive(PartialOrd, Ord)]` orders by the fields in declaration\n\
            order (variants by declaration order), and `impl Ord` writes a\n\
            `cmp` of its own. `gos check --fix` adds the derive. To order by\n\
            one field without declaring an order, sort by a key:\n\
            `sort_by_key(|p| p.x)`.",
    ),
    (
        "GT0144",
        "A mutex guard is used for something other than its own `unlock()`.\n\
            `let guard = m.lock()` holds the lock to the end of the block that\n\
            binds `guard`, which releases it at every exit, panics included.\n\
            A guard passed to a function, returned, stored, or copied would\n\
            outlive that release. Call `guard.unlock()` to release the lock\n\
            sooner, and take another guard where the lock is needed again.",
    ),
    (
        "GT0145",
        "`impl Drop` names a generic type or an enum.\n\
            A type with `impl Drop` is a shared handle over one record of its\n\
            fields, so it is a struct whose field types are known where it is\n\
            declared. Hold the cleanup in a `runtime::Guard` field to give a\n\
            generic type or an enum one.",
    ),
    (
        "GT0146",
        "`clone()` of a value whose type has `impl Drop`.\n\
            `let b = a` shares one value, and `drop` runs once when the last\n\
            reference goes; a clone would be a second value owning the same\n\
            resource, released a second time. Build a new value with its own\n\
            resource instead.",
    ),
    (
        "GT0147",
        "A `{v:.N}` precision on a value that is neither a number nor text.\n\
            On a float it fixes the digits after the point, on an integer it\n\
            writes that many zeros after the point, and on a `String` it keeps\n\
            the first N characters. An `Option`, a collection, a struct, a\n\
            `bool`, or a `char` has no such reading: format the number inside\n\
            it, or drop the precision.",
    ),
    (
        "GT0148",
        "A negative index the compiler can evaluate (a literal, a `const`,\n\
            an immutable binding a constant initializes, or arithmetic on them)\n\
            on a `Vec`, a slice, or a `String`: `xs[-1]`. An index counts from\n\
            0, so the access would panic every time it runs. Read from the end\n\
            with `xs[xs.len() - 1]`, or `xs.last()` for an `Option`.",
    ),
    (
        "GT0149",
        "An index of a `Vec`, a slice, an array, or a `String` that is not\n\
            an integer: `xs[1.5]`, `xs[true]`, `xs[\"a\"]`. Any integer type\n\
            indexes (`i64`, `i32`, `u8`, `u64`, ...). Convert the value to an\n\
            integer, or keep the values in a `Map` to look them up by key.",
    ),
    (
        "GT0150",
        "A variant's discriminant (`A = 5`) that is not an integer constant,\n\
            that repeats another variant's value, or that sits on an enum whose\n\
            variants carry fields. A discriminant is the number `as` converts\n\
            the variant to; a variant without one takes the value after the\n\
            variant before it, counting from 0. Give each variant a distinct\n\
            constant, or drop the discriminants and match on the variants.",
    ),
    (
        "GT0151",
        "A standard-library name written as a type that is not one: a\n\
            constant such as `math::PI`, or a name from the runtime's own API\n\
            that no Gossamer value has. Write the type the value has instead:\n\
            `i64` for a signal or a `time::SystemTime`, `json::Value` for a\n\
            parsed YAML document, `String` for a middleware configuration,\n\
            and `(Sender<T>, Receiver<T>)` for a channel.",
    ),
    (
        "GT0152",
        "An `Option` or a `Result` rendered as text: a `{}` placeholder,\n\
            `println(x)`, `format(\"{}\", x)`, or `x.to_string()`. Neither has text of\n\
            its own, since `None` or `Err(..)` would print as those words in\n\
            the middle of the output. Take the value out first with\n\
            `x.unwrap_or(..)`, `if let Some(v) = x`, `match x`, or `x?`, or write\n\
            `{x:?}` to show `Some(..)`, `None`, `Ok(..)`, or `Err(..)` on purpose;\n\
            `gos check --fix` writes `{x:?}` when no type inside the value has an\n\
            `impl Display` of its own. A value inside a collection or a struct\n\
            keeps printing as it is built (`#[Some(1), None]`). A generic\n\
            function that renders its type parameter with `{}` is checked at\n\
            each call: the call that makes the parameter an `Option` or a\n\
            `Result` is reported, with the line that renders it.",
    ),
    (
        "GT0153",
        "A call passes `&mut` to an element of a binding (`&mut grid[i]`,\n\
            `&mut grid[i].cells`, a mutating method on `grid[i]`) and, in the\n\
            same call, something that uses the binding while the callee holds\n\
            the element: a closure argument that captures it, or another `&mut`\n\
            into it. The element is the callee's alone until the call returns,\n\
            so the binding may not be read, written, resized, or borrowed again\n\
            through anything else during it. A plain argument such as\n\
            `grid.len()` is read before the call starts and is allowed. Read what\n\
            the call needs into a binding first, or split it into two calls. A\n\
            use only execution can show, through a closure stored earlier,\n\
            stops the program with the same message.",
    ),
    (
        "GT0154",
        "`*` was used on a value, such as `*x` where `x` is a binding or a\n\
            closure parameter. `*` only reads through a `&mut` reference. On a\n\
            value it does nothing, so remove it. `--fix` removes the `*`.",
    ),
    (
        "GT0155",
        "A struct or enum contains itself with nothing in between, so every\n\
            value of it would need another value of the same type and none can\n\
            be built. Hold the inner value in an `Option`, a `Vec`, or an enum\n\
            with a variant that does not contain it.",
    ),
    (
        "GT0156",
        "`fn main` returns something other than `()` or `Result<(), E>`.\n\
            When `main` returns, the program exits with status 0, or 1 if it\n\
            returned `Err`. To exit with another status, call `process::exit(n)`.",
    ),
    (
        "GT0157",
        "A value was assigned to a `&mut` reference binding, as in `r = v`\n\
            where `r: &mut T`. Writing through the reference is `*r = v`, which\n\
            replaces the value `r` refers to. Pointing `r` at another place is\n\
            `r = &mut other`. `--fix` writes the `*`.",
    ),
    (
        "GT0158",
        "`&mut r` was written where `r` is already a `&mut` reference, such as\n\
            a list tail bound by matching on a `&mut` list. Pass `r` itself.\n\
            `--fix` drops the `&mut`.",
    ),
    (
        "GT0159",
        "Code wrote through a `Frozen<T>`: it assigned a field, called a\n\
            mutating method on it or a field, or took `&mut` of a field. A\n\
            `Frozen` value is read-only. To change it, call `.get()`, change the\n\
            copy, and freeze it with `Frozen::new`.",
    ),
    (
        "GT0160",
        "A type name was written where a value is expected: a primitive such\n\
            as `i64`, a prelude or standard library type such as `Vec` or\n\
            `time::Duration`, an enum, a trait, a `type` or `newtype` name, or a\n\
            type parameter. A type is named in a type position (`let n: i64`)\n\
            or as the head of a longer path (`i64::MAX`, `Shape::Circle(2.0)`).\n\
            Write the value: a literal, a constructor, or a variant.",
    ),
    (
        "GT0161",
        "A `for` loop walked `&mut` of a map, a set, or a `String`. Those\n\
            hand the loop their elements to read, so the `&mut` does nothing.\n\
            To change a map's values, write by key:\n\
            `for k in m.keys() { m[k] += 1 }`. `--fix` drops the `&mut`.",
    ),
    (
        "GT0162",
        "An `eq`, `cmp`, `partial_cmp`, `fmt` or `hash` written for a type with\n\
            a const parameter used that parameter, and no array field of the\n\
            type has it as its length. Lists, maps, sorting and printing call\n\
            these methods with the values alone, so the parameter is unknown\n\
            there. Store it in a field when the value is built, and read the\n\
            field.",
    ),
    (
        "GX0001",
        "An operation received a value of an incompatible type. The\n\
                     diagnostic names the type that was required and the type\n\
                     and value that were supplied. Add an explicit conversion\n\
                     or use operands of the same type.",
    ),
    (
        "GX0002",
        "A name resolved at parse/resolve time to nothing callable at\n\
                     runtime. Usually means a stdlib builtin is not wired into the\n\
                     execution path that reached the call.",
    ),
    (
        "GX0003",
        "A call supplied the wrong number of arguments for the callee's\n\
                     declared arity. Fix the call site or update the declaration.",
    ),
    (
        "GX0004",
        "A checked runtime bounds operation or numeric conversion could\n\
                     not produce a valid result. Integer division and modulo\n\
                     by zero are panics and use GX0005 instead.",
    ),
    (
        "GX0005",
        "Explicit `panic(...)` or an assertion failure aborted the\n\
                     program. Wrap the fallible operation in a `Result` path if the\n\
                     failure is recoverable.",
    ),
    (
        "GX0006",
        "A `match` expression failed to match any arm at runtime. The\n\
                     exhaustiveness checker catches most of these statically; a\n\
                     `GX0006` at runtime means a refinement check slipped through.",
    ),
    (
        "GX0007",
        "The execution path (interpreter or native) does not yet\n\
                     implement the construct reached. File the example and use\n\
                     the other path in the meantime.",
    ),
    (
        "GX0008",
        "A goroutine's recursion outgrew the memory its call frames may use.\n\
                     The bytecode VM keeps suspended frames on the heap, up to 1 GiB\n\
                     per goroutine; compiled code runs on the goroutine's stack, whose\n\
                     guard turns exhaustion into this error. Every tier reports it the\n\
                     same way. Direct or mutual recursion without a reachable base case\n\
                     is the most common cause: add the terminating condition, or turn\n\
                     the recursion into a loop over an explicit `Stack`.",
    ),
    (
        "GX0009",
        "The configured execution budget was exhausted. This limit is used by\n\
                     fuel-enabled hosts such as the playground to stop unbounded\n\
                     programs. Reduce the work or fix the non-terminating loop.",
    ),
    (
        "GX0010",
        "A `comptime` region reached a capability its compile-time policy\n\
                     withholds. Compile-time evaluation runs with the privileges of\n\
                     whoever started the compile, so `--comptime-io` bounds what it\n\
                     may touch: `none` denies all I/O, `confined` (the default)\n\
                     permits reads under the source tree and denies writes, process\n\
                     spawn, network, and environment mutation, and `full` restores\n\
                     unrestricted evaluation. A project pins its own posture with\n\
                     `project.comptime-io` in `project.toml`; the toolchain takes\n\
                     the more restrictive of the manifest and the command line, so a\n\
                     manifest can tighten the posture and can never loosen it.\n\
                     Move the work out of the comptime region, read a file from\n\
                     inside the project, or pass `--comptime-io=full` deliberately.",
    ),
    (
        "GX0011",
        "A wait was entered that nothing can end on this build. The browser\n\
                     playground runs the VM on a single thread and settles every\n\
                     goroutine at its spawn, so a channel receive, a `WaitGroup`, or\n\
                     a `Barrier` that expects a goroutine still to run waits for one\n\
                     that has already finished. Send before receiving, size a barrier\n\
                     for the goroutines that actually arrive, or run the program with\n\
                     `gos`, where goroutines run concurrently.",
    ),
    (
        "GX0012",
        "The program called `process::exit`. A wasm module has no process of\n\
                     its own to end, so the browser playground stops the run and\n\
                     reports the status the program asked for. Native builds end the\n\
                     process and never raise this.",
    ),
    (
        "GX0013",
        "A foreign function declared to answer `ffi::Ptr` answered NULL, or\n\
            native code stored NULL through an out-parameter declared\n\
            `&mut Ptr`. Declare the result or out-parameter\n\
            `Option<ffi::Ptr<..>>` when the C API can produce NULL.",
    ),
    (
        "GX0014",
        "An `ffi::Handle` was used after `release` or `take`, or a pointer\n\
            native code handed back is not a live handle. The handle's value\n\
            is gone, so the program stops rather than reading freed memory.",
    ),
    (
        "GX0015",
        "A standard-library function failed an internal check of its own\n\
            while running, so it has no value to answer and the program\n\
            stops. This is a defect in Gossamer, not in the program: report\n\
            it with the input that reached it.",
    ),
];

/// Returns the explanation text for `code`, or `None` when the code
/// is not in the registry. Lookup is case-sensitive on the canonical
/// upper-case form; callers should pre-uppercase user input.
#[must_use]
pub fn explain(code: &str) -> Option<&'static str> {
    REGISTRY
        .binary_search_by_key(&code, |(k, _)| *k)
        .ok()
        .map(|i| REGISTRY[i].1)
}

/// Returns every code currently registered, in registry order.
pub fn codes() -> impl Iterator<Item = &'static str> {
    REGISTRY.iter().map(|(k, _)| *k)
}
