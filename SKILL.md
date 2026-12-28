# Gossamer - Skill Card

Drop this file into a model's context to teach it idiomatic Gossamer. For
anything not covered here, ask the toolchain (section 2) instead of guessing.

## 1. What Gossamer is

A fast-compiling language with deterministic memory management (reference
counting, cycle collection, `arena { }` regions - no borrow checker, no
lifetimes, no GC pauses). Syntax is Rust-flavoured; the runtime is Go-shaped
(goroutines, channels). Files end in `.gos`, the toolchain is `gos`, and a
project carries a `project.toml`. `gos run` runs on the bytecode VM and JIT
and `gos run --native` builds and runs the native binary `gos build` makes,
with the same output on every tier; `gos feature-status` says which surface
is settled.

## 2. Lean on the toolchain

- `gos mcp` (e.g. `claude mcp add gossamer -- gos mcp`) exposes `check`,
  `execute`, `build`, `test`, `fmt`, `doc`, `explain`, `lint`, `fix`,
  `audit`, `feature_status`, and navigation (`hover`, `definition`,
  `references`, `workspace_symbols`). `check`, `execute`, `fmt`, `doc`,
  `lint`, and `fix` take an inline `source` string; `execute` with
  `native: true` runs the native tier. Use `hover` for "what is this",
  `explain CODE` for any diagnostic, `doc` for a module's exports. This card
  is its `gossamer://skill-card` resource.
- Without MCP: `gos check FILE`, `gos run FILE`, `gos explain CODE`,
  `gos doc std::<module>`. `gos check --fix` applies the rewrites diagnostics
  carry.
- `gos check` is necessary, not sufficient: `gos run` proves semantics on
  the VM, and `gos run --native` on the native tier.
- Each job has one spelling. A second one (`iter::map(xs, f)`, `max(a, b)`,
  `Vec::new()`, `Map::insert(m, k, v)`, `P { x: x }`, several `use` lines,
  a `str` type) is a `GL0071`-`GL0078` or `GL0081` warning, and
  `gos lint --fix` rewrites it. A std function removed as a second
  spelling (`strings::trim(s)`, `option::map(o, f)`,
  `sort::binary_search(xs, t)`) is `GL0079`, an error that
  `gos check --fix` rewrites into the method.

## 3. Cheat sheet

```gossamer
const PI: f64 = 3.14159

struct Point {
    x: f64
    y: f64 = 0.0

    fn norm(&self) -> f64 { (self.x * self.x + self.y * self.y).sqrt() }
}
struct Pair(i64, i64)

trait Area { fn area(&self) -> f64 }

enum Shape {
    Circle(f64)
    Rect { w: f64, h: f64 }
}

impl Area for Shape {
    fn area(&self) -> f64 {
        match self {
            Shape::Circle(r) => PI * r * r
            Shape::Rect { w, h } => w * h
        }
    }
}

fn sum(xs: [i64]) -> i64 {
    let mut acc = 0
    for n in xs { acc += n }
    acc
}

fn main() {
    let total = sum([1, 2, 3])
    let label = f"total: {total}"
    println(label)
    let area = Shape::Circle(2.0).area()
    println(f"a circle of radius 2 covers {area:.2}")
    let p = Point { x: 1.5 }
    println(f"{p.x} {p.y} {p.norm()}")
}
```

## 4. Not Rust: values, parameters, assignment

There is **no ownership transfer, no borrow checker, no lifetimes**. Reason
about values.

- **Every parameter is by value, and the caller is safe.** Passing a
  collection copies nothing a callee only reads, and the callee cannot change
  what the caller holds. A `mut` parameter writes the callee's own value.
  `&mut T` is the one form that writes back, and the call site spells it:
  `extend(&mut items)`. There is no shared reference: `&T` in a type is
  GP0054 and `&x` in an expression is GP0055, and `*x` on a value is GT0154
  (`*` reads only through `&mut`); `gos check --fix` drops each. While a
  call holds `&mut` to an element (`f(&mut grid[i], ..)`,
  `grid[i].push(..)`), nothing else may use `grid`: a closure argument capturing it is GT0153, and one only execution
  shows stops the program; `grid.len()` as an argument is read first and fine.
  A `match` on a `&mut` value binds a list or struct part as a `&mut`
  (`*next = ListNode::End` replaces it) and a number as a copy, so change a
  node's number by replacing the node: `*node = Link(*next, v + 1)` (GL0083).
- **Assignment gives a value of its own**: after `let b = a`, `b.push(3)`
  leaves `a` alone. `clone()` is only for a second value from one you still
  write. Passing a value twice needs no clone.
- **`Frozen<T>` shares one read-only value**: `Frozen::new(site)`. A copy
  costs one count, so use it for large values many places read
  (configuration in every request). `site.name`, `site.urls.resolve(p)`,
  `site.routes[i]`, and `for r in site.routes` read in place; `site.get()`
  copies it out. Writing through it is GT0159.
  Use `impl Drop` for cleanup, not for sharing.
- **A closure names its captures**: it reads their current values and its
  writes reach them, whatever the type (`xs.for_each(|x| count += x)`). No
  `move`. A spawned closure is the exception: it takes a snapshot of each
  capture at the spawn, and writing one inside it is GT0114 - answer the
  value through `join()`, a channel, or a `sync::MutexCell`. A closure stored
  in the value it captures (`o.callback = Some(|| o.x)`) is a cycle never
  freed (GL0063): capture it weakly, `[weak o] || ..`, where `o` in the body
  is an `Option` (`None` once the value is gone). A closure that reads a
  reference (`&mut self`) is GT0052, except one handed to an eager sequence
  method (`self.items.map(|x| x + self.base)`), which runs before the call
  returns.

```gossamer
fn tally(mut xs: Vec<i64>) -> i64 { xs.push(1); xs.len() }
fn extend(xs: &mut Vec<i64>) { xs.push(1) }

let mut items = #[1, 2]
tally(items)           // items is still #[1, 2]
extend(&mut items)     // items is now #[1, 2, 1]
```

| Rust habit | Gossamer |
|---|---|
| `vec![a, b]` | `#[a, b]` (`[a, b]` is a fixed array) |
| `HashMap::new()` + `insert` | `{"k": 1}`, or `{}` empty |
| `HashSet` | `#{a, b}` |
| `include!` / `#[path]` | a file IS a module - reach it with `use` |
| `"text".to_string()`, `&str` | a literal already is a `String`; there is one string type |
| `format!("{}", x)`, `println!` | `f"{x}"`, `println(..)` - no `!` on any call |
| `impl Display` to print | `{}` renders every type; `impl Display` only overrides |
| `let (a, b) = pair` | `let a, b = pair` |
| `x.wrapping_add(y)` | `x +% y` |
| `x as u8` to truncate | `x as% u8` (`as` panics when it does not fit) |
| `Arc<T>` of read-only shared state | `Frozen<T>` |
| `Rc<RefCell<_>>`, `move`, lifetimes | none: capture is automatic, RC is the memory model |

## 5. Writing it

**Names and imports**
- Import everything you name: `use std::{env, fs}` before `env::args()`;
  `use util::add` for a sibling file; `use intcode` before any `intcode::`
  path of a `[dependencies]` package (a `-` in its name becomes `_`). Always
  spell full std paths (`std::encoding::json`). One `use { .. }` groups
  several paths: `use {util::add, std::{env, fs}}`. Prelude types,
  collections, variants, and builtin calls need no import.
- Plain functions for free-standing logic; methods only when state belongs to
  a type. A function that answers a value declares `-> T` (GL0055).
- A type's primary API (constructors, accessors, invariant checks, core
  operations) goes in its body, after its fields or variants; its extended
  API (trait impls, optional or platform-specific code, large method groups)
  goes in `impl` blocks. Decide by meaning, not length; both spell the same
  program. A body may also list traits after the name
  (`struct S: Bench { limit: i64  fn run(&mut self) {..} }`): a body function
  a listed trait declares implements it, any other is inherent, and a name two
  listed traits declare (`fmt` of `Display` and `Debug`) is GP0069. A trait on
  a type declared elsewhere, or one with bounds of its own
  (`impl<T: Ord> Trait for S<T>`), needs a standalone `impl`.
- A trait impl holds the trait's items only (GT0072), with the trait's
  signatures (GT0127); one block per `(trait, type)`. A type has one method
  per name across all its impls (GT0096).

**Bindings and control flow**
- `let` by default, `let mut` near its one update site; `x += 1`, never
  `x = x + 1`. `if`, `match`, and `loop { break v }` are expressions.
  An inner `let x` hiding an outer `let mut x` that nothing assigns is
  GT0139: assign the outer one, `x = ..`.
  `let mut x: T` with no value must be assigned on every path before a
  read (GT0129).
- Destructure with plain lists: `let a, b = pair`, `let tx, rx = channel()`,
  `a, b = b, a` swaps. Parentheses only group nested patterns:
  `for (k, v) in m`, `let a, (b, c) = 1, (2, 3)`.
- `if let` / `while let`; let-chains `if let Some(x) = a && x > 0 { .. }`;
  `let Some(x) = opt else { return }` (the else must diverge).
- A single name in a pattern means what it resolves to, as in Rust: a
  variant, struct, or const is matched (`None =>`, `LIMIT =>`), any other
  name binds. `let`, `for`, and parameters take irrefutable patterns only
  (GT0047): `let Some(x) = opt` needs `else`. `use Kind::*` /
  `use Kind::{A, B}` import variants. Follow Rust's naming (`gos lint`).
  A name that mixes scripts (`is_аdmin`, a Cyrillic `а`) or renders like
  another name of the file is GP0071.
- Exhaustive `match`, no `_ =>` unless every other case means the same.
  Labeled loops: `'outer: for .. { break 'outer }`.
- `defer expr` runs at every exit of its block (end, `return`, `break`, `?`),
  last first, and when a panic unwinds through it, so a deferred `close`
  runs in a panicking goroutine too.
- A statement whose only work is a method answering a new value is GT0140:
  `name.to_uppercase()` alone leaves `name` as it was; bind or pass what it
  answers. `&` / `|` (and `&=` / `|=`) on `bool` is GT0141: write `&&` /
  `||`, which stop at the side that decides.
- Named and default arguments: `fn volume(width: i64, height: i64 = 2)`
  then `volume(2)`, `volume(width: 2, height: 3)`, or `volume(2, height: 3)`.
  A default is any value known while compiling, data included
  (`mode: Mode = Mode::Fast`, `parent: Option<Window> = None`,
  `size: Size = Size { w: 800, h: 600 }`, `tags: Vec<String> = #[]`); a
  call or another parameter is GR0014.
- Semicolons only separate statements on one line. To continue an
  expression on the next line, end the line with its operator (`a &&` then
  `b`); `|>` is the one operator that may begin a line. A line starting
  with `&`, `*`, `-`, `|`, or `||` begins a new statement, so a closure on
  its own line is a closure (GP0067 when nothing reads it); any other
  operator there is GP0066, let-chain `&&` included.
- Delimited lists use commas on one line and newlines when multiline.

**Strings and formatting**
- `f"..."` interpolates any expression, with an optional spec after the
  first top-level `:`: `f"{name}"`, `f"{xs.len()} items"`,
  `f"{acct.balance * 1.1:.2}"`, `f"{m["k"]:>8}"`, `f"{n:x}"`, `f"{s:?}"`.
  `{{` / `}}` write braces; an expression with a `:` of its own goes in
  parentheses. Use it wherever values read in place, in prints and
  assignments alike.
- `format("{} of {}", xs.len(), total)` (and `println`, `print`,
  `eprintln`, `panic` with the same arguments) fills `{}` placeholders in
  order, or names a binding or field path (`"{total}"`); a template built
  once and filled from several places. Specs: `{:*>8}`, `{:08}`,
  `{:x}` `{:b}` `{:o}`, `{:.2}`, `{:+}`, `{:e}`; no positional `{0}`.
  `.N` applies to a number (an integer keeps its digits: `7.00`) or a
  `String` (its first N characters); on an `Option` it is GT0147, so
  unwrap first.
- `{}` renders any value but an `Option` or a `Result`, nested collections,
  structs, and enums included, each in the spelling that builds it
  (`#[1, 2]`, `{"a": 1}`, `#[Some("x")]`, `P { n: 1 }`), the same on every
  tier. `Stack`, `Queue`,
  `Deque`, and the heaps print their name before their elements
  (`Stack [1, 2]`), and a top-level whole float prints without its `.0`
  (`{}` writes `3.0` as `3`). `{:?}` differs in three places only: it
  quotes a top-level `String` or `char` (`"hi"`, `'x'`), which shows empty
  strings and stray whitespace, it keeps a top-level whole float's `.0`,
  and it shows the structure of a type whose `Display` is overridden. Write `{}` unless you need one of those.
  `impl Display for T { fn fmt(&self) -> String }` overrides `{}` and
  `to_string()`; `impl Debug for T { fn fmt }` overrides `{:?}`. An
  `Option` or a `Result` itself rendered as text (`{}`, `println(opt)`,
  `opt.to_string()`, a generic `{x}` whose `T` is one) is GT0152: take the
  value out (`name.unwrap_or("guest")`, `if let`, `match`, `?`), or write
  `{name:?}` where `Some(..)` / `None` is the text meant (`gos check --fix`
  writes it). Inside a collection or a struct it keeps its spelling.
- `"""` strings dedent to their closing delimiter; `f"""..."""` interpolates.
- Two index spaces: `s.len()`, `s[i]` (a `char`), and `for c in s` count
  Unicode scalars; `s.byte_len()`, `s.byte_at(i)` (an `i64`), `s.bytes()`,
  `s.substring(a, b)` use byte offsets (an offset inside a character panics).
  Never mix them. `s[i] = c` is
  GT0130: build new text (`s.replacen(old, new, 1)`). Neither is a
  grapheme cluster (`"👍🏽"` is two scalars): cut display text with
  `unicode::graphemes(s).take(n).join("")`.
- `s.to_i64()`, `to_u8()`, `to_f32()`, `to_bool()`, and the rest of the
  `to_<type>` family (every integer and float width) are strict parses
  answering an `Option`: `None` for a value outside the type's range.
  `String + String` copies; build long text with `+=` on a
  `String::with_capacity(n)` or a `bytes::Builder`.

**Numbers**
- Bare literals (`0`, `1.5`); suffix only without context. An integer
  literal never takes a float type: `#[1, 2.5]` is GT0001, so write `1.0`. `arr[i]` takes any
  integer type (`i64`, `i32`, `u8`, `u64`, ...) - no `as usize`; a negative
  constant index is GT0148, a non-integer one GT0149. `as` casts numeric to numeric, `bool`/`char`
  to int, and a fieldless enum to its discriminant (`Suit::Hearts as u8`;
  the position from 0 unless variants declare `Ok = 200`), and panics when the value does not fit, as `+` does on overflow:
  `300 as u8` and `1e20 as i64` panic (`cast overflow`). Say what a value
  that may not fit becomes: `v as% u8` keeps the low bits (and saturates a
  float), `v.clamp(0, 255) as u8` saturates, `v.try_into()` answers a
  `Result` to an integer type from an integer or a float (`Err` where `as`
  would panic), and to a fixed array `[T; N]` from a sequence of length `N`;
  `.unwrap()` and `?` read it directly. GL0062 marks each `as` that can panic.
- `%` keeps the sign of the value it divides, as in Rust: `-3 % 2 == -1`.
  Test oddness with `n % 2 != 0`; `n.rem_euclid(k)` answers `0..k` for
  every sign. `n % 2 == 1` on a value that may be negative is GL0064, an
  error (`gos check --fix` writes `n % 2 != 0`).
- `+ - *` panic on overflow on every tier and profile; `+%` `-%` `*%` (and
  `+%=`...) wrap at the declared width, and are the only way to wrap. Divide
  by zero panics, and so do a signed `MIN / -1` and `MIN % -1`
  (`x.checked_div(y)` answers `None` there) and a shift amount outside
  `0..BITS`; `<<%` / `>>%` take it modulo the width.
- `==` / `!=` between a computed float and a literal it cannot hold
  exactly (`a + b == 0.3`) is GT0142: compare within a tolerance,
  `(a - 0.3).abs() < 1e-9`. Exact literals (`0.5`, `0.0`, `1.0`) compare as
  written.
- Both operands of `+`, `<`, `==`, `&`, `a.min(b)`, `v.contains(x)` share one
  type: `u32 < i64` is GT0001, fixed with the cast that loses nothing
  (`a as i64 < b`; `gos check --fix` writes it). A literal must fit its
  operand's type (`u8 == 300` is GT0009); `-x` on an unsigned type is
  GT0001.
- Integers answer `checked_add`, `saturating_sub`, `overflowing_mul`, `pow`,
  `rem_euclid`, `signum`, `abs_diff`, `isqrt`, `count_ones`; a `char`
  answers `is_alphabetic`, `is_ascii_digit`, `to_digit(radix)`,
  `char::from_u32`; floats answer `mul_add` (one rounding) and `total_cmp`
  (a sign, for `sort_by`, NaN included). Limits: `i64::MAX`, `u8::MIN`,
  `f64::EPSILON`, `f64::NAN`.
- Past 64 bits, `i128` / `u128`; past 128, `math::big::Int`
  (`big::int_from_i64(n)`, then `+ - * / %` and comparisons); exact
  decimals, `math::Decimal`
  (`Decimal::parse("0.1")?`; `0.1 + 0.2 == 0.3`); exact ratios,
  `math::Rational` (`Rational::parse("1/3")?`, `r.to_f64()`).

**Types**
- `bool char i8..i128 u8..u128 isize usize f32 f64 String [T] [T; N]
  (A, B) Option<T> Result<T, E> &mut T`, user types, `Simd<T, N>`.
  `i128` / `u128` are checked like the other widths; `s.to_i128()` /
  `s.to_u128()` parse, and serde writes a value past 64 bits as a string.
- Structs build by their declared shape: `Unit`, `Pair(a, b)`,
  `Point { x: 1, y: 2 }`, and `Point { x, y }` fills each field from the
  binding of its name. A field may declare a default
  (`result: u32 = 0`, `rng: Rng = Rng::new()`), which a literal that leaves
  it out takes, built afresh per value; a default cannot read `self` or
  another field (GR0026). A struct whose fields all have defaults builds as
  `T {}` or `T::default()`, and a decode reads a missing key as the default.
  Structs, enums, tuples, and sequences compare structurally (`impl` of
  `eq` overrides). Ordering is declared: a struct or enum sorts, takes `<`,
  `min` / `max`, or keys a `BTreeMap` only with `#[derive(PartialOrd, Ord)]`
  (fields in declaration order) or an `impl Ord` writing `cmp` (GT0143;
  `gos check --fix` adds the derive). Recursive enums work
  directly: `enum List { Cons(i64, List), Nil }`; a struct that contains
  itself with no `Option`, collection, or such enum in between can never be
  built (GT0155). Two enums may share a variant name (`Conn::Ready`,
  `Job::Ready`); write `Enum::Variant` where a bare name would be ambiguous
  (GR0009).
- `#[derive(Debug, Default, PartialEq, Eq, PartialOrd, Ord)]`; `Clone`,
  `Hash`, `Copy`, `Display`, and serde are automatic, not derived.
  Conversions and operators are `impl From` / `TryFrom` / `Add` / `Mul` /
  `Index` ...; an operator takes one impl per right-hand type
  (`impl Mul<f64> for V2` beside `impl Mul for V2`).
- A struct with `impl Drop` (`fn drop(&mut self)`) is a shared handle:
  `let b = a` shares one value, a write through either name shows through
  both, and `drop` runs once, when the last reference goes. Values only a
  cycle of their own holds run `drop` when `runtime::collect_cycles()`
  reclaims it, in the order they were made. A binding holding
  one (or a `runtime::Guard`, an `fs::File`, or a container of any of these)
  lives to the end of its block; the cleanup runs when the statement that
  released the last reference ends. `let _g = lock()` keeps it,
  `let _ = lock()` releases it at once. No `clone()` of one (GT0146); a generic type or an enum holds a
  `runtime::Guard::new(|| ..)` field instead (GT0145).
- `type Id = i64` is transparent; `newtype UserId = i64` is a distinct type
  with its own methods, converted by `.into()`.
- Generics monomorphise: `fn f<T: A + B>(x: T)`, `where` clauses, generic
  structs, const generics `fn sum<const N: usize>(xs: [i64; N])`,
  associated types and consts, equality constraints `I: Iterator<Item = i64>`.
  No `dyn`, no blanket impls.
- Patterns: literals, ranges, or-patterns, `@` bindings, slices
  `[first, ..rest]`, guards.

## 6. Collections and iteration

- Literals: `#[1, 2]` Vec, `[1, 2]` fixed array, `{"k": 1}` Map, `#{1, 2}`
  Set; repeat forms `#[0; n]`, `[0; 4]`. `Queue`, `Stack`, `Deque`,
  `MinHeap`, `MaxHeap`, `BTreeMap`, `BTreeSet` build with `T::new()` /
  `T::from([..])`. Prefer the dedicated type for intent (`Stack` for LIFO,
  `MinHeap` instead of negated keys). One name each: `HashMap`, `VecDeque`,
  `BinaryHeap` are rejected. `collections::IndexMap` keeps insertion order
  (`keys` / `entries` in it) and `collections::BitSet` holds integers one bit
  each; both need a `use`.
- A parameter `[T]` takes an array, a `Vec`, or a view; `&mut [T]` writes
  through. `&mut xs[lo..hi]` is a window of `xs` (`fill(&mut px[2..6], 0)`),
  and `xs[1..4].sort()` sorts that part in place, as `xs[1..4][0] = 9`
  writes `xs[1]`; a bare `xs[lo..hi]` read is a copy. Only `Vec` resizes; `insert` / `remove` answer a `Result`.
- `for x in xs` over any collection - no `.iter()`, no `*x`.
  `for x in &mut xs { *x += 1 }` (`x.push(1)`, `x.n += 1`) writes a sequence's
  elements in place; over a map or a set it is GT0161 (`for k in m.keys() {
  m[k] += 1 }`). A `Result` or
  `Option` is not iterable: take the value first. A `Deque`, `Queue`,
  `Stack`, or heap is drained in turn: `while let Some(x) = q.pop()`. The
  loop walks `xs` as it was when the loop began; changing `xs` in the body
  changes it afterwards.
- Eager and lazy: `xs.map(f)` / `filter` on a sequence answers a `Vec`;
  `xs.iter()` answers a lazy `Iterator`, and ranges are iterators already:
  `(1..5).map(|i| i * i).sum()`. Adapters (`map filter take skip step_by
  enumerate rev zip chain flat_map filter_map take_while`) stay lazy;
  terminals (`collect sum count min max fold reduce any all find position
  join min_by_key`) end the chain. An adapter consumes its iterator - take a
  fresh `.iter()` per pipeline; `it.next()` advances in place. `collect()`
  ends an iterator, so a `Vec` has none (GT0002): write
  `xs.iter().map(f).collect()`. `collect()` into `Result<Vec<T>, E>` /
  `Option<Vec<T>>` stops at the first failure.
  `to_vec()` copies an array, slice, or set into a `Vec`.
- A type with `impl Iterator for T { type Item = X; fn next(&mut self) ->
  Option<X> }` works in `for` and gains the same adapters and terminals.
- Maps: any hashable value is a key; `m[k]` reads and writes, and so does a
  place below it (`m[k][i] = v`, `m[k].items.push(x)`, `f(&mut m[k])`);
  `m.inc(k)` / `m.inc(k, by)` counts in the map's integer value type and
  answers the new count; `m.or_insert(k, d)` fills; `m.iter()` walks pairs.
  `BTreeMap` / `BTreeSet` keep keys ordered and answer `first_key_value`,
  `pop_first`, and `range(lo..hi)`. A `Set`'s own order is unspecified: sort,
  or use `BTreeSet`, when order matters.
- Sorting: `xs.sort()`, `xs.sort_by_key(|p| p.score)` (`Reverse(k)` to
  descend), `sort_by` with a comparator answering a sign
  (`|a, b| a.name.cmp(b.name)`; integers, `char`, and `String` answer
  `cmp`). Every sort is stable: equal elements keep their order.
- Parallel twins of the eager walks: `par_map`, `par_filter`, `par_sum`,
  `par_reduce(identity, combine)`, with pure callbacks (GT0090 otherwise);
  answers do not depend on the machine. `img.par_chunks_mut(w, |row, px| ..)`
  writes disjoint chunks in place on every core.
- Callback shorthand: a std function names itself (`xs.map(math::abs)`),
  as do an associated function (`xs.map(Point::origin_at)`,
  `run(Counter::new)`) and a printer (`xs.for_each(println)`); anything
  else is a closure (`people.map(|p| p.name)`).
- `DynValue` holds data whose shape arrives at run time (`kind()`,
  `at(i)`, `as_i64()`...). `Weak<T>` via `x.downgrade()` / `w.upgrade()`;
  the referent stays alive until the function that took the weak returns.

## 7. The `|>` forward-pipe

`|>` composes free functions, which have no receiver to chain from; methods
chain on their own (`s.trim().to_lowercase()`), and a chain may feed a pipe.
`x |> f` is `f(x)`. A step that takes other arguments is a closure whose
parameter is the slot the value fills: `x |> |v| f(a, v)` is `f(a, x)`.
There is no `$`.

```gossamer
let n = 3 |> double |> |v| add(10, v) |> |v| bound(0, 100, v)
let shout = "  Hi  ".trim().to_lowercase() |> exclaim
```

## 8. Errors and panics

Fallible functions answer `Result<T, E>`; propagate with `?` (on `Option` in
an `Option` function; errors convert through `From`). Panic only for broken
invariants.

```gossamer
use std::{errors, fs}

fn load(path: String) -> Result<String, errors::Error> {
    fs::read_to_string(path).map_err(|e| errors::wrap(e, f"reading {path}"))
}
```

`errors::new(msg)` / `wrap(cause, msg)` / `is(err, needle)`; `{}` on an
error prints its whole chain, `.message()` the top; `runtime::backtrace()`
answers the call stack as text. A panic ends its
goroutine; in `main` it exits 101. `process::exit(code)` runs the pending
`defer`s of the calling goroutine's frames before the process ends
(`process::abort()` does not). Recursion is bounded by memory, not a
frame count: `main`'s stack and every goroutine's grow on demand to 1 GiB
(half the memory available where that is less), and past it a runaway
recursion is `GX0008` on every tier.

## 9. Concurrency

Goroutines live inside a **`cohort { }`**, which joins every child on every
exit and answers `Result<(), errors::Error>` - the first failure (by spawn
order) cancels the rest. `spawn(f)` answers a `JoinHandle<T>`
(`join()` -> `Result<T, String>`) and must sit lexically in a `cohort { }`
in its own function (GT0086); `main` is the one exemption. Channels carry
values; `close()` ends a `while let Some(v) = rx.recv()` drain.

```gossamer
use std::errors
use std::sync::channel

fn gather() -> Result<(), errors::Error> {
    cohort {
        let a = spawn(|| fetch("one"))
        let b = spawn(|| fetch("two"))
        println(format("{} {}", a.join()??, b.join()??))
    }
}

fn main() {
    let tx, rx = channel()
    spawn(|| { tx.send(1); tx.send(2); tx.close() })
    let mut total = 0
    while let Some(v) = rx.recv() { total += v }
    println(f"total: {total}")
}
```

- A send whose channel has no `Receiver` left completes at once and drops
  its value, so a worker racing others to answer one `recv` finishes when
  the receiver goes; `try_send` answers whether the value was taken. The
  last `Sender` going closes the channel, so a `while let Some(v) =
  rx.recv()` drain ends once every producer is done.
- In `main`, join what you name: `let task = spawn(..)` never joined is
  the error GL0065, since `main` would go on (and could exit) before the
  task's work is done; spawn a task meant to run on its own unbound.
  Goroutines `main` leaves running get up to 30 s at exit; ones parked
  where nothing can wake them are named and left at once.
- Headers: `cohort(policy: Policy::CollectAll)` / `Policy::Race`,
  `timeout: ms`, `isolation: Isolation::Thread`, `on_error: OnError::Log`.
  Cancellation is cooperative: a cancelled `recv` answers `None`, `sleep`
  returns early, `defer` runs; long pure computation polls
  `runtime::cohort_cancelled()`.
- `select { Some(v) = rx.recv() => .., None = rx.recv() => .., default => .. }`
  multiplexes (a receive answers `Option<T>`; a bare name binds it whole);
  `time::after(Duration::from_millis(n))` is a timeout arm.
- Global state goroutines share is a synchronized `static`
  (`static HITS: sync::AtomicI64 = sync::AtomicI64::new(0)`). A `static mut`
  is read and written only inside `unsafe { }` (GT0132), where the access
  vouches that nothing else touches it at the same time.
- State that goroutines share and that must change together lives in one
  `sync::MutexCell<T>`, of any type; a `sync::Mutex` guards code only.
  `update` runs its closure on a copy under the lock and stores the copy
  only when the closure returns, and `with(f)` reads the value under a
  lock other readers share, so a panic inside either leaves the value as it was and the lock
  free for the next goroutine, never poisoned: a half-done change never
  lands. `get()` answers a copy, `set(v)` replaces the value. Read-modify-write through `update`,
  never `x.set(x.get() + 1)`, which loses concurrent writes (GL0066), and
  hold no `Mutex` around a cell's calls (GL0070).

```gossamer
use std::sync::MutexCell

struct Ledger {
    debits: i64
    credits: i64
}

fn post(ledger: MutexCell<Ledger>, amount: i64) -> Ledger {
    ledger.update(|mut l| {
        l.debits += amount
        l.credits += amount
        l
    })
}

fn main() {
    let ledger = MutexCell::new(Ledger { debits: 0, credits: 0 })
    let worker = spawn(|| post(ledger, 50))
    let _ = worker.join()
    let l = ledger.get()
    println(f"{l.debits} {l.credits}")
}
```

- `let guard = m.lock()` holds a `sync::Mutex` to the end of the block and
  releases it at every exit (`return`, `?`, `break`, a panic);
  `guard.unlock()` releases it sooner, and a guard is used for nothing else
  (GT0144). A bare `m.lock()` holds it until `m.unlock()`. Two locks taken
  in opposite orders on two paths, followed through calls
  (`transfer(a, b)` beside `transfer(b, a)`), are GL0082. A lock released
  while a panic unwinds is poisoned: every later `lock()` panics naming
  that panic, which is why state a lock protects belongs in a `MutexCell`.

- `sync::RwLock<T>` keeps a value many goroutines read at once and one at a
  time writes: `with_read(|v| ..)` returns what the closure returns, and
  `with_write(|mut v| { ..; v })` stores what it returns, leaving the value as
  it was if the closure panics.
- `sync::Map<K, V>` is a map goroutines share: `get(k)` returns a copy,
  `insert(k, v)` stores, and `update(k, |v| ..)` replaces one value in place.
- `std::sync` also has `Mutex` (a lock around code, not a value), atomics,
  `WaitGroup`, and `Once`; `sync::with_timeout(f, ms)`,
  `sync::shield(f)`. There is no OS-thread spawn API.
- Worker threads start as goroutines call for them, up to one per core
  (`runtime::set_max_procs(n)` sets the cap, as Go's `GOMAXPROCS`), and an
  idle program's threads sleep, so a daemon costs no CPU between events.
- Goroutines are cooperatively scheduled. They yield at channel, lock, and
  sleep operations, and compiled code also polls at the head of each loop
  nest; a nest that is counted all the way down and calls none of the
  program's functions runs to completion first.

## 10. Standard library

Discover signatures with `hover` / `gos doc std::<module>`. Areas:

- Core: `fmt io env fs path os process time context flag errors bytes
  bufio`. `process::run(prog, args)` executes without a shell;
  `Command::new(p).arg(a).stdout(Stdio::Piped).spawn()?` (after
  `use std::process::{Command, Stdio}`; also `env`, `dir`, `status`,
  `output`) answers a `Child` that reads, writes, and waits;
  `process::look_path(name)` answers the `PATH` match or `None`.
  `time::Instant`, `Duration`, `time::Time` (an instant with its UTC offset,
  RFC 3339; `t.format("%Y-%m-%d %H:%M")?` and `time::parse(layout, text,
  location: Some(loc))?` use strftime directives; `t.add_date(0, 0, 1)?` is the next calendar day, while
  `t + Duration` of whole days is GL0069). `bufio::Writer::new(file)`
  buffers writes, flushed before any other call on the file, at its last
  release, and at exit; `bufio::Reader::new(file)` answers `read_line` /
  `lines`. `fs::read_dir` entries carry `is_file`, `size`, `path` -
  do not re-query. `fs::copy_dir`, `fs::move` (across filesystems too), `fs::symlink` /
  `read_link`, and `fs::disk_space(path)?.available` cover tree work;
  `fs::temp_dir(prefix, parent: Some(dir))` makes a fresh
  folder (in the system temp root without `parent`).
- Text: `strings strconv utf8 unicode regex`.
- Encoding: `json yaml toml xml csv base64 base32 hex pem binary`. Typed
  serde: `json::decode::<T>(text)?` / `json::encode(v)` for any type with a JSON form: structs and enums (generic ones
  too), `Vec<T>`, `Map<String, V>`, `Option`, tuples, `[T; N]`, scalars.
  Declare only the members you read; unknown ones are ignored, so a small
  wrapper (`struct Env { current: Current }`) reaches a nested value, or
  navigate dynamically and finish with `json::from_value::<T>(sub)?`. Fields
  take `#[rename("key")]`, `#[skip]`, `#[default]`, `#[default(value)]`;
  types take `#[rename_all("camelCase")]`, enums `#[tag("type")]`, variants
  `#[rename]`; `Option<Option<T>>` tells missing from `null`. A NaN or an infinity has no JSON number, so
  encoding a value holding one answers `Err`. Encoding keeps
  declaration order (`sort: true` sorts) and answers a `Result`
  (`json::encode(v)?`); encode where the type is concrete, not over a type
  parameter (GT0126). A free function may code its type parameters by
  turbofish (`fn decode<T>(s: String) -> Result<T, errors::Error> {
  json::decode::<T>(s) }`, `json::encode::<T>(v)`): each call names every
  type, `decode::<User>(s)`, `convert::<Order, Receipt>(s, f)`, and runs a
  copy made for them, across packages too. Errors name the path: `current.temp: expected f64,
  found string`. A repeated object key is an `Err` naming it, on
  `json::parse`, `decode`, and their YAML twins, unless
  `duplicate_keys: json::DuplicateKeys::UseFirst` (or `UseLast`) picks one. Untyped: `json::parse` + `get`/`at` (both `Option`) and
  `as_f64`, `json::pointer(doc, "/a/b/0")`, `json::entries(obj)` (an
  `Option` of the `(key, value)` pairs); `json::to_value(v)?`. A stream of
  values (NDJSON, a large export) reads one value at a time:
  `let mut d = json::Decoder::new(file)`, then
  `while let Some(v) = d.next()? { .. }`, or `d.next_text()?` handed to
  `json::decode::<T>`. `yaml::` and `toml::` mirror
  it (`parse`, `encode`, `decode::<T>`, `encode::<T>`); `to_json_text` /
  `from_json_text` convert text. No size cap by default
  (`json::set_max_size(n)`).
- Web: `net` (`lookup`, `net::netip::Prefix` for CIDR ranges,
  `net::mail::parse_address` / `parse_address_list` with `{}` on an
  `Address` writing its header form, and `lookup_mx` / `lookup_txt` / `lookup_srv` /
  `lookup_cname` / `lookup_addr` for DNS records), `http` (client `http::get`, server `http::serve(addr,
  handler)`, `http::router`; HTTPS with mutual TLS, SNI, and live
  certificate reloads through `http::serve_tls_config(addr,
  tls::ServerConfig::new(cert, key, client_ca: Some(ca))?, handler)`; one
  `http::Server` takes `listen(addr)` and `listen_tls(addr, config)` and its
  one `serve(handler)` answers both, `.reloadable(true)` frees a stopped
  server's handler, for a development server that serves again, and
  `.on_panic(|r, p| ..)` answers a request whose handler panicked from the
  `http::Panic`'s `message` and `backtrace` (no hook, or one that panics
  too, leaves the plain 500);
  `r.header_value(name)` reads a request header whatever its case, `""` when
  absent, and `r.query_value(name)` the first decoded value of a query
  parameter, an `Option`), `http::websocket` (`websocket::upgrade(r, handler)` inside an
  `http::serve` handler turns that connection into a WebSocket), `mime`, and
  `text::template` / `html::template` (`Template::parse(src)?` then
  `t.render(value)?`, Go template syntax; a missing field is an `Err`;
  `html::template` escapes by context). HTML parsing into a tree,
  sessions, CSRF checks, JWTs, field validation, HTTP/3, and tracing are
  not in std.
- Terminal: `term` (`is_terminal(fd)` tests the descriptor it is given;
  `size`, `enter_raw`, `read_input`, and `resized` take one optionally,
  `STDOUT` for `size` / `resized` and `STDIN` otherwise). A descriptor is an
  `os::fd::Descriptor`: the `fs::File` of an opened `/dev/tty` when stdin is
  piped, kept open while the call uses it, or `term::STDIN` / `STDOUT` /
  `STDERR`. `os::fd` (`wait_readable`,
  `wait_writable`, same argument; a descriptor a foreign call answered as an
  integer is `fs::File::from_raw(n)?`, owned and closed with the file, or
  `fd::Borrowed::from_raw(n)`, never closed), `os::signal`
  (`on(signal::SIGWINCH)`; `n.wait()` answers false once its cohort is
  cancelled or `n.stop()` runs), `process::run_inherit` (hand the terminal
  to a child), `process::exec` (hand over the process), `term::read_password(prompt)`, `unicode::char_width` / `str_width`. Restore state with
  `runtime::at_exit(f)`.
- Scratch space: `fs::TempDir::new(prefix)?` / `fs::TempFile::new(prefix)?`
  (`parent: Some(dir)` makes either inside a chosen folder)
  remove themselves at their last release (`keep()` to retain). Limits:
  `sync::Semaphore::new(n)`, `let _p = sem.acquire()`. Periodic work:
  `time::Ticker::new(d)`, `while let Some(n) = t.recv()`. Commands:
  `strings::shell_split` / `shell_quote`. Numbers: `math::mean`, `median`,
  `stdev`, `quantiles`, `erf`, `gamma`, `comb`, `math::Complex`;
  `rand::range(rng, lo, hi)`, `rand::choose(rng, xs)`, `rand::shuffle`.
- Also: `sort`, `math`, `crypto::{sha256, sha384, sha3_256, hmac (with
  constant-time `verify_*`), aead, ed25519, ecdsa (P-256 / P-384), ecdh
  (X25519 / P-256 / P-384), mlkem (768 / 1024), xwing (ML-KEM-768 with
  X25519: the key exchange that stays secret against a quantum computer),
  rsa (sign / verify, encrypt_oaep_sha256, generate), kdf (hkdf_sha256 /
  sha384), x509 (self_signed, issue, csr, revocation_list, `extensions:`,
  PKCS#1 / SEC1 / encrypted PKCS#8 import), password, rand}` (an ECDH,
  ML-KEM, or X-Wing secret is a `SharedSecret` that prints redacted: derive
  keys with
  `hkdf_sha256(..)`), `hash`, `uuid`, `compress`, `archive`, `metrics`, `slog`,
  `image` (`image::decode(bytes)?` PNG / JPEG / GIF into an `Image` value;
  `img.pixel(x, y)`, `img.resize(w, h)?`, `img.encode_png()?`;
  `image::set_max_pixels(n)` bounds every image),
  `testing`, `runtime`, `pprof`, `database::sql` (a driver is a binding,
  or a type implementing `sql::Driver` passed to `sql::register_native`),
  `ffi` (C types and strings for foreign calls).

```gossamer
use std::http
use std::http::router

let r = router::Router::new()
    .get("/", handler_fn)
    .get("/ping", |_r| Ok(http::Response::text(200, "ok")))
http::serve("0.0.0.0:8080", r)?
```

## 11. Comptime, arenas, HTML

- `comptime { }` blocks, `comptime fn`, and `comptime` parameters run while
  compiling and fold to constants; `typeInfo::<T>()` answers the fields as
  `(name, type)` pairs; `codegen(s)` splices generated source.
- `arena { }` bump-allocates an object graph freed at the block's exit;
  nothing inside may escape (GM0003).
- HTML lives in its own `.html` file, read at run time or embedded with a
  `comptime` read.

## 12. Testing

```gossamer
#[cfg(test)]
mod tests {
    #[test]
    fn add_adds() { assert_eq(super::add(2, 3), 5) }
}
```

`assert(cond[, msg])` / `assert_eq(a, b[, msg])`. A test that records no
assertion fails, unless it answers `Result` and reaches `Ok`. `gos test` also
runs fenced code in `//` doc comments; `gos test --native` runs the same tests
from native executables, each unit's in one, as `gos build` makes them. Test
a decoder against saved input by reading it in the test:
`json::decode::<Weather>(fs::read_to_string("testdata/london.json")?)?` inside
a test that answers `Result`.

## 13. Projects and the toolchain

```
project.toml    # [project] id/version/gossamer-version; [dependencies];
                # [registries] default; [rust-bindings]
src/main.gos    # binary entry (lib.gos for a library; dir/mod.gos = module)
src/bin/x.gos   # a [[bin]] program beside the library (`[[bin]] name = "x"`)
tests/          # integration tests
```

- A package ships a library and commands together: `[lib] name = "kit"` and
  one `[[bin]] name = "tool"` table per program (`src/bin/tool.gos`, or
  `path = ".."`). A program writes `use kit`; `gos build` builds each into
  `target/<profile>/<name>`, and `gos run --bin tool args` runs one.
- Versions: `x.y.z` pins, `^x.y.z` accepts it or later. The entry file may
  hold top-level statements instead of `fn main`.
- C functions through `unsafe extern "C" { fn strlen(s: [u8]) -> usize }`
  blocks, called inside `unsafe { }`; `type Handle` declares an opaque C
  type, reached as `ffi::Ptr<Handle>` (`Option<Ptr<..>>` where C may answer
  NULL). Parameters are scalars, pointers, out-parameters (`&mut i32`,
  `&mut Option<Ptr<T>>` for `T **`), callbacks `Fn(..) -> R` filled with a
  named `fn` (any thread may run one), `[T]` / `&mut [T]` of scalars or
  structs, `#[repr(C)]` structs and `ffi::Union<(A, B)>` by value (`&mut S`
  for `S *`); a struct is a result too. `static NAME: T` in the block is a C
  global, reached as `ffi::addr_of(NAME)`.
  Memory through a `Ptr` is copied inside `unsafe`: `ffi::read`, `write`,
  `read_at`, `read_bytes`, `read_cstr`, `alloc` / `free`. Callback context is
  an `ffi::Handle::new(value)` passed as `h.as_ptr()`; `ffi::fn_addr(f)`
  fills a function-pointer field, `ffi::View::new(p, n)` reads C memory in
  place. `gos bindgen --c lib.h` writes the declarations for a header.
- C the package carries goes under `[native] sources = [..]` (`include`,
  `defines`); declarations without `#[link]` reach it on every tier.
- `#[export]` / `#[export("sym")]` on a free `fn` makes a C symbol;
  `[lib] kind = ["staticlib", "cdylib"]` builds the archive, shared library,
  and `include/<name>.h` (which also declares `<name>_shutdown()`).
- `[features]` (`default`, `dep:x`, `x/feat`; `binding/feat` for a Cargo
  feature of the package's own `[rust-bindings]` crate), `optional = true` and
  `features = [..]` on a dependency, `#[cfg(feature = "f")]` on items and
  `use`, `--features a,b` / `--no-default-features` on every command. `#[link(name = "z",
  search = "dir")]`, `#[link_name = "sym"]`, and `#[cfg]` per platform;
  `ffi::last_errno()` (C `errno`) and `ffi::last_os_error()` (`GetLastError`
  on Windows); `gos check --target TRIPLE` checks another platform's
  declarations. Native code is allowed by default; `ffi = false` under
  `[project]` refuses it, and GT0102 then lists every library and file
  that declares one.
- Rust crates through `[rust-bindings]` (`gos new ID --template binding`,
  `#[gos_module("name")]`).
- Time zones come from the host's zoneinfo. A program also carries every zone
  it spells in a string literal (`Location::lookup("Europe/Paris")`), used only
  where the host has none (a `scratch` image); `tzdata = "all"` under
  `[project]` carries the whole database for names read at run time, and
  `tzdata = "none"` carries nothing.
- `std::pprof` CPU and heap profiles of a native program stop at the first
  runtime frame unless it links a runtime with frame pointers:
  `gos build --frame-pointers`, or `frame-pointers = true` under
  `[project]`, builds one from the toolchain's sources with `cargo` once and
  caches it.
- `gos run FILE [ARGS]`, `gos build [--release] [-g]`, `gos test`,
  `gos fmt`, `gos lint`, `gos doc`, `gos new/init/add/fetch/publish`,
  `gos keygen`, `gos registry serve`, `gos env`,
  `gos serve [DIR] [--port 8000] [--bind 127.0.0.1]` (static files over
  HTTP), `gos repl` (`%i name` documents a symbol). Native builds need
  LLVM 18-22.

## 14. When in doubt

Run it (section 2). Spec: `SPEC.md`. Examples: `examples/`, starting with
`hello_world.gos`, `function_piping.gos`, `concurrency.gos`.
