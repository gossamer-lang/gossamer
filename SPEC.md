# Gossamer Language Specification

> Status: draft. Models the current Gossamer language -
> a language targeting the 2026+ Rust ecosystem. The CLI toolchain is
> `gos` (single unified binary in the spirit of `go` or `cargo`).
> Source files use the extension `.gos`. The manifest file is
> `project.toml`; the lockfile is `project.lock`.

---

## 0. Contract status

This document distinguishes three lifecycle levels:

- **Stable**: a feature named Stable by `gos feature-status` has a
  compatibility commitment under §17. Stable language syntax and semantics in
  this document are normative. A Stable entry runs on every tier, and every
  item a Stable module exports is exercised by a fixture.
- **Experimental**: the syntax or API is implemented on every tier and
  documented, but may change incompatibly or gain limits in a later release.
  Experimental APIs are not part of the compatibility promise.
- **Deprecated**: the entry still works, and a lint names its replacement,
  which `gos check --fix` applies. Removing a Deprecated entry needs a new
  major version.

Every entry `gos feature-status` lists is exercised by at least one fixture;
`gos feature-status --check` fails on an entry no program runs. Withdrawn
surface is not listed: a removed spelling keeps a diagnostic naming its
replacement instead, and the declined features are listed in §17.5.

The generated `gos feature-status` registry is authoritative for the status
of individual language and standard-library entries. This specification is
authoritative for the semantics of Stable language constructs; it does not
silently promote a manifest entry merely because it is documented here.

Standard-library modules default to Experimental unless the `gos feature-status`
registry marks them Stable. Network protocols, databases, templates,
archive formats, process launching, and platform drivers are not promoted to
Stable without a section of this document of their own. In particular,
compatibility aliases do not become Stable merely because they remain wired.

---

## 1. Introduction

Gossamer is a general-purpose, automatically memory-managed, statically
typed programming language with first-class concurrency. It supports the
explicit target tiers in §11.1, compiles to a single self-contained binary, and
shares Go's runtime model (M:N goroutine scheduler, channels, automatic
memory management). Its surface syntax, type system, and error-handling
discipline are taken from Rust (2024 edition): `fn` declarations, `let`
bindings, `struct`/`enum`/`trait`/`impl`, pattern matching, `Option` and
`Result`, the `?` operator, monomorphized generics.

Gossamer deliberately omits:

- Lifetimes and the borrow checker (automatic memory management
  removes the need).
- Manual memory management.
- `nil`/`null` of any kind.
- Raw pointers in safe code.
- Exceptions.

The language is designed so that:

- **Character economy.** Fewer keystrokes per idea. Gossamer aims to
  be a human-friendly and an AI-friendly language. Given two
  equally-clear forms, the shorter one wins.
  Concrete consequences:
  - One line-comment syntax (`//`), not three (`//`, `///`, `//!`).
  - One block-comment syntax (`/* */`), not three.
  - Short keywords where unambiguous (`fn`, not `function`; `use`, not
    `import`; `mut`, not `mutable`).
  - Punctuation over keywords when equally clear (`|>` over `pipe`).
  - No ceremonial scaffolding: no empty `init()` functions, no class
    boilerplate, no annotation blocks where a sigil suffices.
  This principle resolves style disputes: when two forms are otherwise
  equivalent, pick the one with fewer characters.
- **Expressiveness via functional combinators.** Character economy
  cuts ceremony out of programs; expressiveness keeps the remaining
  programs at the expression level instead of dropping them to
  procedural loops with named accumulators. The forward pipe `|>`
  (§4.6) is one half of this; a comprehensive `std::iter` /
  `std::option` / `std::result` surface (§10.4) is the other. The
  rule of thumb: a data transformation should read top-to-bottom as
  a chain of named stages, not as a `for` loop building up a `let
  mut` accumulator. `for` loops keep their place for side-effects
  and complex state; transformations should compose. Every stdlib free
  function takes its data first, so `strings::shell_quote(word)` reads
  in the order a method would, and a `|>` step names the slot the
  value fills so `x |> |v| f(a, b, v)` reads as `f(a, b, x)`. A free
  function that only restated a method was removed (GL0079). Sequence
  transformations are written one way, as method chains:
  `xs.filter(p).map(f).sum()`.
- A single pass over the source file classifies it into tokens.
- A single recursive-descent parser produces an AST without
  context-dependent parsing tricks beyond bounded lookahead.
- The type system is decidable and cheap to check (no higher-rank types,
  no higher-kinded types, no type-level computation beyond const
  evaluation of sizeof-like queries).
- Compile-speed goals are measured by the checked-in performance suite. Native
  debug and release builds both use LLVM; Cranelift is reserved for in-process
  JIT tier-up under `gos`.

Notation follows the Go specification's EBNF conventions. Lowercase
productions are lexical terminals; CamelCase productions are grammatical
non-terminals.

---

## 2. Source representation

Source files are UTF-8 encoded Unicode and have extension `.gos`. Files are
module-oriented; they do not contain a Go-style `package` declaration. Project
identity and dependencies are declared in `project.toml` (§6.4 and §16).

```
newline        = U+000A
unicode_char   = any Unicode code point except newline
letter         = unicode_letter | "_"
decimal_digit  = "0" ... "9"
```

Whitespace is any sequence of U+0020, U+0009, U+000D, U+000A. Statements are
separated by a newline after expressions that do not continue on the next
line, by a surrounding block delimiter (`{ ... }`), or by a semicolon between
two statements on the same authored line. A semicolon is a separator, never a
terminator: it is invalid before a newline, `}`, or end of input.
A `{` that begins a line opens a block; a struct literal opens its brace on
the line of its path (`Point {`).

### 2.1 Comments

- Line: `// ... <newline>`
- Block: `/* ... */` (may not nest).

There is no separate doc-comment syntax. A run of `//` comments
immediately preceding an item (no blank line between) is its
documentation; a run of `//` comments at the very top of a file is the
module's documentation. Tooling reads these by position. This keeps one
comment form instead of three (`//`, `///`, `//!`).

A Unicode bidirectional embedding, override, or isolate control (U+202A to
U+202E, U+2066 to U+2069) anywhere in the source text, a comment or a literal
included, is `GP0070`: it reorders how the line displays without changing
what compiles. A literal spells one as an escape, `"\u{202E}"`. The
directional marks U+200E, U+200F, and U+061C reorder nothing and are allowed.

### 2.2 Tokens

Four classes: identifiers, keywords, literals, punctuation. The longest
legal match rule applies.

### 2.3 Identifiers

```
identifier = letter { letter | unicode_digit } .
```

Identifiers are case-sensitive. `_` alone is the "discard" pattern and
is not a binding.

An identifier reads as the name it is (Unicode UTS #39). One that draws its
letters from more than one script, such as `is_аdmin` with a Cyrillic `а`,
or whose letters render like a different identifier of the same file, is
GP0071: an editor shows the two alike, so the code a reader checks is not
the code that runs. ASCII names, and the scripts written together (Han with
Hiragana and Katakana, Han with Hangul), are one script.

Visibility follows Rust: items are private by default. Public items use
the `pub` keyword, and `pub(package)` restricts an item to the declaring
package (§6.3a). Gossamer does not use Go's capitalization-based
visibility rule.

### 2.4 Keywords

Reserved:

```
as        async     await     break     const     continue
crate     else      enum      extern    false     fn
for       if        impl      in        let       loop
match     mod       mut       pub       return    self
Self      static    struct    super     trait     true
type      unsafe    use       where     while     yield
```

Reserved but currently unused (future extensions): `async`, `await`,
`crate`, `yield`, `package`. `extern` appears only in an `unsafe extern
"C"` block (§12).

Contextual, never reserved:

```
arena     cohort    comptime  defer     newtype   packed    select
```

Each of these is a keyword only where its construct can start and an
ordinary identifier everywhere else, so a binding, field, parameter,
method, or function may carry any of these names. What claims each one:

| Word | Claimed when |
|---|---|
| `arena` | directly before `{`, in statement position |
| `cohort` | directly before `{`, or before a parenthesised header followed by `{` |
| `comptime` | directly before `{`, before `fn`, or before a parameter that is not its own `:` |
| `defer` | in statement position, directly before a name, a keyword, or `{` |
| `newtype` | directly before the alias name |
| `packed` | directly before `enum` |
| `select` | directly before `{` |

`use` is the sole path-binding keyword; there is no `import`. `package`
is reserved but has no role - source files do not declare a package;
see §6. `move` is **not** a keyword: Gossamer has no ownership
transfer, so the Rust-style `move` closure qualifier would be
meaningless. A closure names the bindings it captures, with no opt-in
needed: it reads their current values and its writes reach them. A spawned
closure takes a snapshot of each capture instead (§3.5).

### 2.5 Operators and punctuation

```
+  -  *  /  %
+%  -%  *%                          // wrapping arithmetic
&  |  ^  <<  >>
<<%  >>%                            // masking shifts
+= -= *= /= %= &= |= ^= <<= >>=
+%= -%= *%= <<%= >>%=
=  ==  !=  <  <=  >  >=
!  &&  ||
|>                                  // pipe (F#-style forward pipe)
.  ..  ..=  ...  ::  ->  =>
(  )  [  ]  {  }
,  ;  :  ?  #  @
```

Unlike Rust, Gossamer does not use `&` to mean "borrow". `&mut expr` takes
a writable reference to a place (see §4.3), and there is no shared
`&expr` (`GP0055`). As a prefix, `*expr` reads through a `&mut` reference
or a method's `self`; it works anywhere, not only inside an `unsafe`
block, and on a value it is `GT0154`. Method and field access reach
through a reference without a `*`.

### 2.6 Literals

Integer, float, string, char (rune), bool, unit (`()`).

```
int_lit     = decimal_lit | bin_lit | oct_lit | hex_lit
decimal_lit = digit { digit | "_" }
bin_lit     = "0b" bin_digit { bin_digit | "_" }
oct_lit     = "0o" oct_digit { oct_digit | "_" }
hex_lit     = "0x" hex_digit { hex_digit | "_" }

float_lit   = decimal_digits "." decimal_digits [ exponent ]
            | decimal_digits exponent
            | "." decimal_digits [ exponent ]
exponent    = ( "e" | "E" ) [ "+" | "-" ] decimal_digits

char_lit    = "'" ( unicode_char | byte_escape | unicode_escape ) "'"

string_lit  = "\"" { string_char | escape } "\""
triple_str  = "\"\"\"" { string_char | escape | newline } "\"\"\""
raw_string  = "r\"" { raw_char } "\"" | "r#\"" { raw_char } "\"#"
interp_str  = "f" ( string_lit | triple_str )

byte_lit    = "b'" byte_char "'"
byte_string = "b\"" { byte_char } "\""
```

A triple-quoted literal that spans lines strips the indentation its
body shares with its closing delimiter. Only whitespace may follow the
opening `"""` on its line (`GP0033` otherwise), and the newline after the
opening delimiter is not part of the value. When the closing `"""` sits
on a line of its own, that line contributes its whitespace to the
measure and the newline before it is not part of the value; when content
sits immediately before the closing delimiter, the value's last line has
no trailing newline. The measure is the longest leading-whitespace
prefix shared by every non-blank content line and by the closing
delimiter's line, compared as text so tabs and spaces never merge. A
whitespace-only line becomes empty. Escapes are decoded after the
indentation is removed, so `\n` in the body is a newline escape rather
than a line break. A single-line `"""..."""` takes its body verbatim.

An interpolated string `f"..."` (or `f"""..."""`) is a `String` built from
its body the way `format` builds one from a template: text outside braces
is copied, `{{` and `}}` write a brace, and each placeholder renders the
value of the expression inside it. A placeholder is `{expr}` or
`{expr:spec}` (`{total:>8}`, `{xs.len()}`, `{price * qty:.2}`,
`{m["k"]}`, `{n:x}`, `{v:?}`). The placeholder ends at the `}` that closes
it, past the expression's own brackets, strings, character literals, and
nested interpolated strings. The first `:` at the expression's top level
that is not half of a `::` starts the spec, which runs to that `}`; an
expression with a top-level `:` of its own is written in parentheses. In a
single-line literal a placeholder ends on its own line. Expressions are
evaluated left to right, each once, and rendered as `{}` (or the spec)
renders them. A placeholder with no expression (`{}`, `{:.2}`) is
`GP0063`, and a `{` or `}` that neither opens a placeholder nor is doubled
is `GP0065`. `f"x is: {x}"` is the value `format("x is: {x}")` answers, on
every tier.

An `Option` or a `Result` has no `{}` text: rendering one with `{}` (in an
interpolated string or a template), with `println(opt)`, or with
`opt.to_string()` is the error `GT0152`, since `f"hello, {name}"` with
`name: None` would read `hello, None`. Say what a missing value reads as
(`name.unwrap_or("guest")`, an `if let`, a `match`, `?`), or write
`{name:?}` where the `Some(..)` / `None` spelling is the text meant;
`gos check --fix` writes it when no type inside the value has an
`impl Display` of its own. A generic function that renders its type
parameter with `{}` is checked at each call, and the call that makes the
parameter an `Option` or a `Result` is the error. An `Option` inside a
collection, a tuple, or a struct renders in the spelling that builds it
(`#[Some(1), None]`).

A precision spec `.N` reads the value it formats: a float shows `N` digits
after the point, an integer of any width shows its exact digits followed by
`N` zeros after the point (`{u64::MAX:.1}` is `18446744073709551615.0`), and a
`String` keeps its first `N` characters. On any other type (an `Option`, a
collection, a struct, a `bool`, a `char`) it is `GT0147`.

Literal suffixes disambiguate type:

- `42i32`, `42u64`, `42usize` - typed integer literals.
- `3.14f32`, `3.14f64` - typed float literals.
- Untyped literals default to `i64` / `f64` unless context infers otherwise.

Integer literals may contain `_` as a visual separator anywhere after
the first digit and not adjacent to the decimal point or exponent
marker.

### 2.7 Statement termination

A block is a sequence of statements and an optional trailing expression.
A statement ends at the end of its line; `;` separates two statements
written on one line and is never written at the end of one. An
expression in the last position of a block is the block's value.

Example:

```
fn abs(n: i32) -> i32 {
  if n < 0 { -n } else { n }          // trailing expression, no ';'
}
```

The lexer emits tokens verbatim; the parser uses newlines, `;`, and
delimiters as separators.

Delimited lists use commas on one line and newlines across multiple lines.
This applies to every delimited list: function parameters and arguments,
closure parameters, struct fields and literals, enum variants and payload
fields, tuples and tuple types, `Vec` / array / `Map` / `Set` literals, tuple,
slice, and struct patterns, generic parameters and arguments, and `use` lists.
A comma at the end of a multiline entry is accepted for migration, but
`gos fmt` removes it.

A newline separates elements only in positions where a comma would, so a
parenthesised expression spanning lines stays that expression: `(\n a + b \n)`
is the sum, not a one-element tuple. The one-element tuple is still written
with its comma, `(a,)`.

A line break before a binary operator never continues an expression, with
one exception: `|>`, which may begin a line to continue a pipeline.

`return`, `break`, and `continue` at the end of a line end their statement:
the next line is a statement of its own, never their value.

- An operator that also begins an expression (`&`, `*`, `-`, `<`, `^`, `..`,
  `..=`, a closure's `|`, and `||`) begins a new statement, or a new element
  of a delimited list, when it is the first token on a line. A struct
  literal's `..base` on a line of its own is therefore its base. This holds inside
  parentheses too. A function can therefore end in a closure on its own
  line after a statement, with parameters or without (`let k = 2` then
  `|x| x * k`, or `|| k * 3`).
- Any other binary operator (`+`, `/`, `%`, `==`, `<=`, `&&`, `<<`, `+%`,
  ...) as the first token of a line is GP0066, in an `if` or `while`
  condition and a let-chain too.
- A closure written as a statement, which nothing binds, passes, or answers,
  is GP0067: `let ok = a` then `|| b` is that statement, never `a || b`.
- To continue an expression on the next line, end the line with the
  operator: `let ok = a &&\n    b`. `gos check --fix` moves a line-leading
  operator to the end of the line above.

So:

```
let s = read_file(path)?
s.lines() |> |v| v.for_each(handle)                      // two statements
let n = values
    |> sum
    |> |v| v * 2                                           // one pipeline
```

parses as a let, a pipe-expression statement, and a second let whose
pipeline spans three lines, not as `let s = read_file(path)? & s |> ...`.

> **Gotcha - a leading `-`, `&`, or `*` starts a new statement.** Splitting
> a binary expression as
>
> ```
> let total = subtotal
>     - discount        // parsed as a new statement `-discount`, NOT a subtraction
> ```
>
> binds `total` to `subtotal` and makes `-discount` a separate statement.
> Keep the operator at the **end** of the previous line:
>
> ```
> let total = subtotal -
>     discount          // continues correctly
> ```

An entry file's top-level statements follow the same termination rules.
They form the body of an implicit `fn main` (§6.10) and have no
tail-expression value: a trailing bare expression is an ordinary
statement whose value is discarded, and the implicit `main` returns
`()` unless a `?` operator forces `Result<(), errors::Error>`.

---

## 3. Types

### 3.1 Built-in primitive types

- Signed ints: `i8`, `i16`, `i32`, `i64`, `i128`, `isize`.
- Unsigned ints: `u8`, `u16`, `u32`, `u64`, `u128`, `usize`.
  (`i128` / `u128` are full 128-bit types on every tier - see the
  conformance note below.)
- Floats: `f32`, `f64`.
- `bool` (1 byte).
- `char` - a 32-bit Unicode scalar value (not a surrogate).
- `()` - the unit type, inhabited by the value `()`.
- `!` - the never type (uninhabited; result type of `panic`, `return`,
  infinite loops).

**The i64 runtime model.** Every integer type of 64 bits or less
(`i8`-`i64`, `u8`-`u64`, `isize`, `usize`) is represented at runtime
as a 64-bit signed value, on every tier. A value of a narrower type
never holds a value outside its declared range: an operation whose
64-bit result could leave that range answers at the declared width. An
explicit `as` cast checks that the value fits its target and panics with
`cast overflow` when it does not (`300 as u8` panics, `200 as u8 == 200`);
`as%` truncates to the target width and then extends by the target's
signedness instead (`300 as% u8 == 44`, `200 as% i8 == -56`). Consequences
of the model:

- `+`, `-`, and `*` raise the overflow panic when the result leaves the
  declared type width, on every tier and in every build profile: `gos`,
  `gos build`, and `gos build --release` all stop `200u8 + 200u8` with
  `attempt to add with overflow`. `+%`, `-%`, and `*%` are the wrapping
  spelling, and the only one: no setting makes the plain operators wrap, so
  `a + b` means the same thing in every program and every package.
- Unary `-` on a signed integer, unary `!` (the bitwise complement on an
  integer), and the bits `<<` moves past the width wrap at the declared
  width in every profile: `-(-128i8) == -128`, `!5u8 == 250`, and
  `200u8 << 2 == 32`. A signed `MIN / -1` and `MIN % -1` panic, as an
  overflowing `+` does (`attempt to divide with overflow`, `attempt to
  calculate the remainder with overflow`); `x.checked_div(y)` answers
  `None` there. `x.abs()` of a signed `MIN` panics too (`attempt to take an
  absolute value with overflow`), and `x.checked_abs()` answers `None`.
  Unary `-` on an unsigned integer is GT0001:
  `0 -% x` is the value that wraps, `-(x as i64)` the signed negation.
- `/` truncates toward zero and `%` answers a remainder with the sign of
  the value it divides, as in C, Rust, and Go: `-7 / 2 == -3` and
  `-7 % 2 == -1`. `x.rem_euclid(k)` answers the remainder in `0..k` for
  every sign, and `x.div_euclid(k)` the matching quotient. A comparison of
  `x % k` with a positive number, where `x` is signed and may be negative,
  is the error `GL0064`: `n % 2 == 1` is false for every negative odd `n`,
  and `n % 2 != 0` is the test that holds for every sign (`gos check --fix`
  writes it). The lint `signed_remainder` is `deny` by default; an item's
  `#[lint(warn(signed_remainder))]` or `#[lint(allow(..))]` relaxes it.
- `u64`/`usize` values use the same 64-bit payload as signed integers,
  but arithmetic, comparison, shifts, division/remainder, and display are
  type-aware on every tier. `as%` reinterprets or truncates to the target
  width (`(0 - 1) as% u64` prints `18446744073709551615`), and `as%` back to
  a signed type reinterprets the same bits; a plain `as` between them
  panics for a value the target cannot hold.
- A shift amount is a count of any integer type, and the result has the
  shifted operand's type. An amount outside `0..BITS` of that type panics
  with `attempt to shift left with overflow` (or `right`), as an
  overflowing `+` does, on every tier and in every profile; a literal
  amount outside it is GT0116 at compile time. `<<%` and `>>%` take the
  amount modulo the width instead (`1 <<% 70 == 1 << 6`, `3u8 <<% 9 == 6`),
  with `<<%=` and `>>%=` their compound forms. `>>` and `>>%` are the
  arithmetic (sign-propagating) shift on a signed type and the logical
  shift on an unsigned one.
- Float → int casts truncate toward zero and panic with `cast overflow`
  when the value is NaN or its truncation is past the target type's range
  (`255.9 as u8 == 255`, `-0.5 as u8 == 0`, `300.7 as u8` and
  `1e20 as i64` panic). `as%` saturates instead (`300.7 as% u8 == 255`,
  `-5.0 as% u8 == 0`, `1e20 as% i64 == i64::MAX`, NaN → 0).

The VM, the Cranelift JIT, and both LLVM profiles enforce the same behavior.

**Wrapping arithmetic.** `+%`, `-%`, and `*%` add, subtract, and multiply with
two's-complement wrapping at the operands' declared integer width, on every
tier and in every profile, and `+%=`, `-%=`, `*%=` are their compound forms.
Both operands share one integer type (a byte literal joins an integer operand,
as for `+`); any other operand type is GT0003. They bind like the operators
they wrap: `*%` at level 5, `+%` and `-%` at level 6.

```gossamer
fn djb2(text: String) -> u32 {
    let mut hash: u32 = 5381
    for b in text.bytes() { hash = (hash << 5) +% hash +% b as u32 }
    hash
}
```

**Checked and wrapping casts.** A plain `as` never changes a value
silently, as a plain `+` never wraps: a value its target cannot hold panics
with `cast overflow` on every tier and in every profile. A conversion meant
to lose information says how. `v as% u8` keeps the low bits, as `+%` wraps,
and on a float saturates; `v.clamp(0, 255) as u8` saturates an integer;
`x.round().clamp(0.0, 255.0) as u8` rounds and saturates a float; and
`v.try_into()` to an integer type, from an integer or a float, answers
`Ok(v as T)` or an `errors::Error` exactly where `as` would panic, for a
caller that handles the miss.

**Enum to integer.** A fieldless enum converts with `as` to an integer
type: the value is the variant's discriminant, the constant it declares
(`Ok = 200`) or, for a variant that declares none, one more than the variant
before it, counting from zero, as in Rust. With no declared discriminants
that is the variant's position (`Suit::Hearts as u8`). The target must hold
every variant's number, so the cast never fails; one too narrow is GT0005. A
discriminant is an integer constant (literals, `const` items, `-`, and
arithmetic) distinct from the other variants', on an enum whose variants
carry no fields; anything else is GT0150. Matching, storage, and a derived
`Ord` go by declaration order whatever the numbers.
The test is compiled only where the operand's form leaves it undecided: a
widening cast, a literal in range, a mask (`v & 0xFF`), a remainder or shift
that bounds it, and a `clamp` with literal bounds need none. Each cast that
keeps its test is reported by the `lossy_cast` lint (GL0062), whose help
names these spellings.

Wrapping arithmetic has this one spelling. `x.wrapping_add(y)` and
`x.wrapping_mul(y)` are not integer methods: a call reports GT0087 with the
operator rewrite. Other Rust integer arithmetic method families are not part of
Gossamer's method surface.

`i128` and `u128` are 128-bit integers on every tier, with the same
checked arithmetic as the narrower types: `+ - *` panic on overflow,
`+% -% *%` wrap at 128 bits, `/` and `%` panic on a zero divisor and on
`i128::MIN / -1`, a shift amount outside `0..128` panics, and `as`
panics where the value does not fit its target. Their literals run to
the full width (`170141183460469231731687303715884105727i128`). They
work everywhere a 64-bit integer does: struct fields, `Vec` elements,
`Option` / `Result` / enum payloads, map and set keys and values,
callbacks, `{}` and the `{:x}` / `{:b}` / `{:o}` specs, `to_string()`,
and the strict parses `s.to_i128()` / `s.to_u128()`, which answer an
`Option`. The JSON and other serde codecs write a value that fits 64
bits as a number and a wider one as a string of its digits, and read
either back. A value that fits a word costs what a word does; the
bytecode VM holds one up to 120 bits inline and boxes only a wider one.

Silent surprise is never part of the contract - the behaviour is
explicit two's-complement arithmetic at 64-bit width, not
"undefined."

**No implicit numeric widening.** All numeric conversions - widening or
narrowing - require an explicit `as` cast. `let bigger: i64 = small_i32`
is a type error; write `let bigger = small_i32 as i64`. This prevents
silent truncation, silent sign changes, and surprise precision loss.

The two operands of an arithmetic, bitwise, or comparison operator share
one type, so `a < b` with `a: u32` and `b: i64` is GT0001, whose help and
`gos check --fix` write the cast that loses no value (`a as i64 < b`).
When no integer type holds every value of both (`u64` with `i64`), the
help says which values each direction of cast gives up, and the choice is
the program's. The same holds for an integer method's second operand
(`a.min(b)`, `a.max(b)`, `a.clamp(lo, hi)`) and for the value an element
query asks about (`v.contains(x)`, `v.index_of(x)`, `v.count_of(x)`, a
`Set`'s `contains`, `insert`, and `remove`): it takes the receiver's
type. A shift's amount is the exception, since it counts bits.

`&` and `|` (and `&=` / `|=`) take integer operands; on `bool` operands
they are GT0141, since both sides would run where `&&` / `||` stop at the
side that decides. `^` on `bool` stays legal: it has no short-circuit form.

`==` / `!=` between a computed float (the result of `+ - * / %`, a call, or
a binding some write of which computes) and a literal the float type
cannot hold exactly (`0.1`, `0.3`) is GT0142: the computation rounds to a
neighbour of the decimal and the comparison is false. A literal the type
holds exactly (`0.5`, `0.0`, `1e3`) compares as written, and so does a
binding every write of which is a literal.

A statement whose only work is a built-in method answering a new value -
`name.to_uppercase()`, `v.map(|x| x * 2)`, `n.abs()` on `String`, a
sequence, `Map`, `Set`, a number, a `char`, an `Option`, or a `Result` - is
GT0140: the value is dropped and the receiver is unchanged.

An unsuffixed literal takes its type from where it is used, and must fit
that type wherever that is (GT0009): `x == 300` with `x: u8`, `n > -1`
with `n: u32`, and a `300 =>` arm in a `match` on a `u8` are all
rejected, as `let x: u8 = 300` is. An integer literal only ever takes an
integer type and a float literal a float type, so two that must share a
type are a mismatch (GT0001): `#[1, 2.5]`, `if c { 1 } else { 2.5 }`, and
`let mut v = 0` followed by `v = 2.5` are rejected, as `let v: f64 = 1` is.

**The `as` whitelist.** `as` is whitelist-checked (`GT0005`). The
permitted shapes are: numeric ↔ numeric (any integer or float type on
either side, `f32` sources included; float → int truncates toward zero
and is checked as above), `bool` → integer, `char` → integer, integer →
`char`, and same-type no-ops, each spelled `as` or `as%`. An integer →
`char` cast reads a value in `0..=255` as a Latin-1 character, the way
`s.byte_at(i) as char` renders a byte, and panics for any other value, whose
low byte `as%` keeps; a `char` → integer cast panics for a character past
the target's range. `char::from_u32(n)` converts a Unicode code point,
answering `None` for a value that is not one. Every other `as` shape is a
compile-time error.

### 3.2 Strings

`String` is a runtime-managed, growable UTF-8 string. It is mutable
through `push_str`, `+`, and similar methods. Because `String` is
runtime-managed, there is no `&str`/`String` split and no lifetime
parameter. String literals have type `String`.

`char` is a 32-bit Unicode scalar value. A `String` is not indexable by
`char`; iteration is via `.chars()` (an iterator of `char`) or
`.bytes()` (an iterator of `u8`). Byte-level substring operations go
through `.as_bytes()` which returns an owned `Vec<u8>`. `s.byte_at(i)`
answers the byte at offset `i` as an `i64`, and an offset outside the
string's bytes panics, as `s[i]` does past its scalars.

### 3.3 Collections (built-in generic types)

| Type | Semantics |
|---|---|
| `Vec<T>` | Owned growable sequence. |
| `[T; N]` | Owned fixed-size array. The length is part of its type. |
| `[T]` | Unsized slice. Ordinarily used as `&[T]` or `&mut [T]`. |
| `Map<K, V>` | Hash map. Analogue of Go's `map[K]V`. |
| `BTreeMap<K, V>` | Ordered map: a B+ tree keyed in the language's order, with `first_key_value`, `last_key_value`, `pop_first`, `pop_last`, and `range(lo..hi)`. |
| `Set<T>` | Unordered set. |
| `BTreeSet<T>` | Ordered set, with `first`, `last`, `pop_first`, `pop_last`, and `range(lo..hi)`. |
| `Deque<T>` | Double-ended queue. |
| `Queue<T>` | FIFO queue. |
| `Stack<T>` | LIFO stack. |
| `MaxHeap<T>`, `MinHeap<T>` | Priority heaps. |
| `Sender<T>`, `Receiver<T>` | Channel endpoints. Always come as a pair from `channel<T>()`. |

Arrays and Vec use value semantics. A writable Vec copy has independent
storage, including nested Vec elements. Slices are non-owning lexical views,
and Vec is the only sequence type that owns growable storage.

#### Collection literals

`#[a, b, c]` creates a `Vec<T>`. `[a, b, c]` and `[value; N]` create fixed
`[T; N]` arrays; `N` must be a compile-time constant. An index the compiler
evaluates (a literal, a `const`, or arithmetic on them) past either end of a
fixed array is `GT0133`. A map literal that spells one constant key twice
(`{"a": 1, "a": 2}`), or a set literal one element twice, is `GT0137`. An expected type can
shape either spelling into the other where the shapes agree. The repeat form
follows the same spelling as the list form: `[value; N]` is a fixed array and
`#[value; N]` is a `Vec`.

`Queue`, `Stack`, `Deque`, `MaxHeap`, and `MinHeap` have no literal form and
are constructed through their type, with `T::new()` for an empty container and
`T::from([a, b, c])` from a Vec literal. The retired `<[a, b]`, `[a, b]>`,
`^[a, b]`, and `_[a, b]` spellings are `GP0032`.

```gossamer
let words = ["yes", "wow"]
let fixed = #["m", "n"]
let zeros = #[0; 4]
fn count(xs: [String]) -> i64 { xs.len() }
let names: [String; 2] = ["m", "n"]
count(names)
let map = { "ada": 36, "grace": 37 }
let set = #{ "compiler", "runtime" }
let ordered: BTreeSet<String> = #{ "compiler", "runtime" }
```

Different array lengths are different types and do not silently join to Vec.
There is no implicit conversion between an owned array and Vec.

Shared and mutable references unsize in the same four places as Rust:
`&[T; N]` and `&Vec<T>` coerce to `&[T]`; `&mut [T; N]` and
`&mut Vec<T>` coerce to `&mut [T]`. Arrays, slices, and Vec share the
implemented slice surface, including queries, checked indexing helpers,
conversion with `to_vec`, and in-place ordering methods. Eager collection
combinators such as `map`, `filter`, `fold`, `sum`, and `take` are Vec methods;
arrays and slices use `iter()` before applying iterator combinators. Only Vec
exposes length- or capacity-changing methods. A mutable slice can modify
existing elements and use non-resizing mutable methods such as `swap`, `sort`,
`sort_by`, `sort_by_key`, `reverse`, and `fill`.

Every sort is stable on every tier: elements that compare equal (`cmp`
answers 0, or `sort_by_key` gives equal keys) keep their relative order, so a
sort by one key after a sort by another orders by both. A comparator answers a
sign as an `i64`; integers, `char`, and `String` answer `a.cmp(b)` in that
form, which is what an `impl Ord` writes field by field. `to_vec()` copies a
`Vec`, as it does an array or a set, so a range read such as
`xs[lo..hi].to_vec()` reads as written.

`.slice(start, end)` is a checked copying operation that returns
`Result<Vec<T>, errors::Error>`. It is not a borrowed sub-slice; the borrowed
form is the mutable window of §3.3b, which never escapes its lexical scope.
Sequence iteration yields
managed element values rather than element references; the iterator retains
its source state and detects structural mutation. An iterator over a `Vec`
follows that `Vec`: it answers each element as it is when the iterator reaches
it, whatever copies of the `Vec` were made meanwhile, and advancing it after
the length changed panics. An iterator over a fixed array is a value of its
own and answers the elements the array held when the iterator was made.

#### Element indexing

`xs[i]` on a `Vec`, a fixed array, a slice, or a `String` takes an index of
any integer type, signed or unsigned, of any width: `adj[v]` with `v: i32`
needs no cast. The index is compared with `0..len` as the value it is, and one
outside panics naming it (`vec index out of bounds: the len is 3 but the
index is -1`). An index of a type wider than `i64` (`u64`, `usize`, `i128`,
`u128`) whose value is past the `i64` range panics naming that value, since no
sequence is that long. A negative index the compiler can evaluate is
`GT0148`, and an index that is not an integer (`xs[1.5]`, `xs["a"]`) is
`GT0149`. A `Map` is indexed by its key type, not by these rules.

### 3.3a Slicing

A range in index position takes a subsequence:

```
let xs = #[1, 2, 3, 4, 5]
xs[1..3]     // #[2, 3]
xs[..2]      // #[1, 2]
xs[3..]      // #[4, 5]
xs[..]       // the whole sequence
xs[1..=3]    // #[2, 3, 4]
```

Arrays, slices, and `Vec` all accept it, and so does `String`.

**Bounds clamp; they do not panic.** `xs[1..99]` yields the elements that
exist. This is deliberate and differs from element indexing, which panics:
an out-of-range single index has no sensible answer, while an out-of-range
range has exactly one - the part that overlaps. It is also the rule
`substring` already follows, and slicing a `String` *is* `substring`.

**A `String` slice takes byte offsets** (§3.2), the same index space
`substring`, `byte_at`, and `as_bytes` use; an open end (`s[lo..]`) is the
byte length. An offset inside a character panics naming it, as `substring`
does, so the result is always valid text. `s.len()` and `s[i]` count
Unicode scalars, so do not mix the two spellings on non-ASCII text. A
`String` is read by index and never written by one: `s[i] = c` is GT0130,
since a character's UTF-8 width can differ from the one it would replace;
build the new text (`s.replacen(old, new, 1)`) instead.
Neither index space follows what a reader sees as one character: a
grapheme cluster such as `"👍🏽"` (a thumbs-up and a skin-tone modifier) or
`"é"` written as `e` plus a combining accent is several scalars, and a cut
between them leaves half of it. Text cut for display, such as a name
shortened to fit, is cut at cluster boundaries with
`std::unicode::graphemes(s)`, which answers the clusters in order
(`unicode::graphemes(name).take(n).join("")`), and measured with
`unicode::grapheme_count` or, for terminal columns, `unicode::str_width`.

### 3.3b Mutable windows

`&mut xs[lo..hi]` over a `Vec`, a fixed array, or a slice is a **mutable
window**: a `&mut [T]` naming those elements of `xs` itself rather than a
copy. Writes through it land in `xs`; it cannot resize, so it takes no
length- or capacity-changing method (GT0050). Its bounds clamp as a range
read's do.

```
fn fill(xs: &mut [u8], v: u8) { for i in 0..xs.len() { xs[i] = v } }

let mut px = #[0u8; 8]
fill(&mut px[2..6], 255)   // px is #[0, 0, 255, 255, 255, 255, 0, 0]
px[0..4].sort()            // a mutating method on a range acts on the window
let row = &mut px[4..]     // a named window, exclusive for its scope
row[0] = 7
```

- A window is a `&mut` borrow of its sequence's root: while it lives, the
  root is not otherwise read or written (GT0043, GT0053). A call may not pass
  a window beside a closure that captures its root or a by-value argument
  reading storage under it.
- One call may pass several windows of the same place - a binding reached
  through fields and through indexes that are bindings or literals - as a
  merge or a split does: `merge(&mut xs[..mid], &mut xs[mid..])`. Their
  bounds are evaluated once, and the call panics before it runs when two of
  them overlap.
- A range passed where the callee only reads the sequence
  (`total(xs[lo..hi])`) is the same window, read-only, rather than a copy.
- A mutating method on `xs[lo..hi]` (`sort`, `sort_by`, `sort_by_key`,
  `reverse`, `swap`, `fill`) acts on the window; any other method reads the
  copy the range index makes.
- A window of a window narrows the same storage.
- A named window takes its bounds, and every index on the way to its
  sequence, where it is named.
- A write through a range is a write through its window:
  `xs[lo..hi][i] = v`, `xs[lo..hi][i] += v`, `vs[lo..hi][i].field = v`,
  `&mut xs[lo..hi][i]`, and a mutating method on `g[lo..hi][i]` all reach
  `xs[lo + i]` (and its fields), below a map entry as anywhere else. The
  bounds clamp as a range read's do, and an index outside the window panics
  as indexing it would (`vec index out of bounds: the len is ..`).
- Only the mutable form is a window. `&xs[lo..hi]` and `&mut s[lo..hi]` on a
  `String` would reference a copy, and are GT0075.

### 3.4 Pointers and references

- `T` is a value. Primitive values copy directly. Owned arrays and Vec values
  remain usable after assignment or a by-value call. Each writable Vec copy
  has independent storage, including recursively nested Vec elements. There
  is no source-level ownership transfer or `move` keyword. A by-value
  container argument is given that storage where the callee could write it or
  let something derived from it outlive the call; a callee that provably does
  neither reads the caller's storage, so the call costs nothing the value's
  length.
- There is no shared reference. `&T` in a type is `GP0054` and `&expr` is
  `GP0055`, each with a fix that drops the `&`: an argument is passed
  without copying whatever its type, and a binding already holds a value
  of its own, so the sigil names no choice.
- `&mut T` is an exclusive, non-owning lexical view. It requires a writable
  source place and writes through to that place. It is the one reference a
  parameter takes, and it is spelled `&mut` at the call site too. A
  reference reaching a parameter that takes the value is `GT0082`, with the
  `*x` rewrite: a reference names a value rather than being one.
- `*` reaches the place a reference names. Over a value there is no such
  place: a write through one - `*x = v` where `x` is an `i64` - is
  `GT0083`, and a read is `GT0154`, whose fix drops the `*`.
- `[T]` is the sequence view a parameter names directly, and it accepts an
  array, a `Vec`, or another view. `&mut [T]` is the form that writes
  through to the sequence it views.
- A method receiver is `&self` (reads) or `&mut self` (writes). `&self` and
  `self` name the same value, since a receiver is reached without copying
  either way; only `&mut self` writes back.
- `Frozen<T>` shares one read-only value. `Frozen::new(v)` makes one. A copy
  costs one count and never copies the value, so use it for a large value
  many places read, such as configuration every request holds. Read fields
  and call `&self` methods on it directly; `.get()` returns a copy of the
  whole value. `{}` prints the value and `==` compares values. Writing through
  it is `GT0159`: assigning a field, calling a mutating method on it or a
  field, or taking `&mut` of a field. To change it, call `.get()`, change the
  copy, and freeze that. It is a value, not a reference: fields, collections,
  closures, channels, and goroutines can all hold one.

References are deliberately restricted because the runtime does not attach an
owning backing-allocation handle to every reference representation. A named
reference may borrow only a stable named place. A direct call may borrow a
temporary for the duration of that call. A reference cannot be returned,
nested in an owned local, field, container, channel, or closure, or sent to a
goroutine. These rules are checked with GT0052. A closure written directly as the argument of an eager
sequence method (`map`, `filter`, `filter_map`, `flat_map`, `for_each`,
`any`, `all`, `find`, `position`, `fold`, `reduce`, `count`, `partition`,
`retain`, `sort_by`, `sort_by_key`, `min_by_key`, `max_by_key` on a `Vec`,
array, or slice) runs before the method returns, so it may read a reference
such as `&mut self`; it still may not return one.

A named `&mut` reference remains active until its lexical scope ends. While
it is active, the source binding can be neither read nor written, and taking
another `&mut` to the same place conflicts with it. GT0053 reports these
conflicts. This is intentionally lexical rather than
non-lexical: put a view in a smaller block when source access must resume.

A mutable reference binding may be rebound directly to another stable named
place; the lexical record moves to the new root. Rebinding through another
reference or from a temporary is rejected.

Reference patterns are available wherever patterns are accepted. `&mut p`
matches a `&mut T` and `&p` the receiver of a `&self` method; each removes
one reference layer before matching `p`, and the mutability must match
exactly.
Extracting through a reference pattern follows Gossamer's normal value-copy
semantics. Scalars and aggregates are copied into independent values; the
pattern does not create another alias to the referent.

A `match`, `if let`, or `while let` on a `&mut` value binds each payload
that holds a list, struct, string, or collection as a `&mut` into the
value, and each number, `bool`, or `char` as a copy. `*next = ..` replaces
a part in place; assigning to a copied number changes only the copy
(`GL0083`), so a node's number changes by replacing the node through the
reference: `*node = Link(*next, v + 1)`. Assigning a value to a `&mut`
binding that is not `mut` is `GT0157` (write `*r = v`), and `&mut r` of
such a binding is `GT0158` (pass `r`).

Raw pointers (`*const T`, `*mut T`) are **not** part of the language
today: the type spellings do not parse (`GP0001`), and there is no safe
or unsafe way to construct one in Gossamer source. A foreign function
(§12) takes slices and `#[repr(C)]` structs, and a C pointer crosses as an
`ffi::Ptr<T>` (`Option<ffi::Ptr<T>>` where C may answer `NULL`), read and
written inside `unsafe` through `ffi::read`, `ffi::write`, and `ffi::View`.

`&mut T` has an implicit lexical lifetime. A named reference remains
active from its declaration through the closing brace of that scope. Gossamer
does not shorten this interval at the reference's last use, and safe code has
no explicit lifetime annotations. Their safety comes from the restrictions
above, not from automatic reference counting. Reference counting a container
is insufficient when a view points into storage that the container can
replace.

**`&mut` parameter semantics.** A `&mut T` parameter writes through to
the caller's storage on every tier, including scalar values, strings,
vectors, slices, structs, enums, and fixed-size `[T; N]` arrays. Element
writes, growth via `push` for growable vectors, `swap`, forwarding the
reference into a nested call, early-return paths, a struct field as the
argument place, and writes from a closure taking the parameter are all
visible in the caller's binding after the call returns. Calls do not create
mutable references implicitly. A writable place must appear as `&mut place`
at the call site; an expression already typed as `&mut T` can be forwarded
directly. A place reached through a map entry (`&mut m[k]`,
`&mut m[k][i].hp`) is written back to the entry when the call returns: the
value leaves the map for the length of the call, the callee writes it, and
it is stored back under the same key; a missing key panics as a read of it
does. Assignments and mutating method calls through a map entry
(`m[k][i] = v`, `m[a][b] += 1`, `m[k].items.push(x)`) follow the same rule,
with the right-hand side and the arguments evaluated first. A method call whose
answer is used (`let last = m[k].pop()`) writes the entry too. `let r = &mut
m[k]` and a `match` on `&mut m[k]` store the entry back when their block ends,
by a `return` or a panic included. Passing the same root twice as `&mut` in one call
(`f(&mut v, &mut v)`) is rejected. References cannot cross a goroutine
boundary, so `spawn(|| f(&mut v))` is rejected.

### 3.5 Function types

```
FnType = "fn" "(" [ TypeList ] ")" [ "->" Type ]
       | "Fn" "(" [ TypeList ] ")" [ "->" Type ]       // closure trait
       | "FnMut" "(" [ TypeList ] ")" [ "->" Type ]
       | "FnOnce" "(" [ TypeList ] ")" [ "->" Type ]
```

Plain `fn(...) -> ...` is a raw function-pointer shape. A bare named function
coerces to a compatible `Fn(...) -> ...` callback when passed to a higher-order
function or sequence combinator. `Fn`, `FnMut`, `FnOnce` are closure traits (as
in Rust). Closures that capture the environment satisfy the appropriate
closure trait and are heap-allocated. Closure capture does not currently
distinguish shared from exclusive environment access, so `Fn` and `FnMut`
collapse into essentially the same constraint; the distinction is retained
for readability and forward compatibility.

A closure names the bindings it captures, whatever their types. It reads a
capture's current value when it runs, and a write inside it (`count += 1`,
`s.push_str(t)`, `acc.items.push(x)`, `items = #[]`, `&mut n`) is a write to
the enclosing binding, which the code around the closure then reads. A
closure that outlives the function that made it keeps its captures alive,
and each evaluation of a closure expression names the bindings live at that
point, so a closure made in a loop body names that iteration's bindings.

Because a closure keeps what it captures alive, a closure stored in the value
it captures (`o.callback = Some(|| o.payload.len())`,
`handlers.push(|| handlers.len())`) forms a reference cycle that is never
freed: the `closure_self_cycle` lint (GL0063) reports the store. A capture
list makes the capture weak instead:

```
o.callback = Some([weak o] || match o {
    Some(o) => o.payload.len(),
    None => 0,
})
```

`[weak a, weak b] |params| body` captures a weak reference to each listed
binding, which must hold a struct, a payload-bearing enum, or another
reference-counted value (GT0028 otherwise). Inside the body each name is the
`Option` its reference upgrades to on that call: `Some` while the value
lives and `None` once it is gone. It is the same capture as a weak reference
taken by hand with `o.downgrade()` before the closure and `upgrade()`d inside
it.

A spawned closure (`spawn(|| ..)`) is the one exception. It runs on another
goroutine, so it takes a snapshot of each binding it captures where the
`spawn` is written, and a later write on either side does not reach the
other. A write inside a spawned closure to a binding it captured would
change only the goroutine's snapshot, so it is rejected with `GT0114`:
answer the value through `join()`, send it on a channel, or share an integer
through a `sync::MutexCell`. A synchronisation handle (a `Mutex`, a channel end, a
`sync::MutexCell`, an atomic) names the same object in every snapshot, so
calling one is not a write to the snapshot.

#### 3.5.1 Keyword arguments and parameter defaults

```
Param       = [ "comptime" ] Pattern ":" Type [ "=" ConstExpr ]
CallArg     = [ Ident ":" ] Expr
```

A call may name the parameter each argument fills, and a parameter may
declare a constant default.

```gossamer
fn volume(width: i64, height: i64 = 2, depth: i64 = 3) -> i64 { .. }

volume(2)                              // 2, 2, 3
volume(depth: 4, width: 2, height: 3)  // 2, 3, 4
volume(2, depth: 10)                   // 2, 2, 10
```

Both are spellings at the call site. Between name resolution and type
checking every call is rewritten into the order its callee declares:
named arguments are moved to their parameter's position and a parameter
the call omits has its default spliced in. The calling convention is
unchanged, and the bytecode VM, the JIT, and native builds compile the
identical positional call.

An argument label binds with `:`, as every keyed form does - a struct
field, a map entry, a `cohort` header setting. `name = value` at a call
site is `GP0045`, with the `:` rewrite.

A name must name a parameter of the callee and may be given once.
Positional arguments precede named ones: once a name is used, the
positions after it are no longer in written order, so every later
argument needs a name too. Violations are `GR0013`.

A default must be a value known while compiling: a literal - integer,
float, string, char, byte, or bool - optionally negated, a path to a
`const` item or an associated const, integer arithmetic over those, a
`comptime` expression, an enum variant (`Mode::Fast`, `None`), a
function, or a variant or struct construction, tuple, array, `Vec`,
`Map`, or `Set` literal built from those (`Some(4)`,
`Size { w: 800, h: 600 }`, `#[]`). A scalar const and integer arithmetic
fold to a literal before the default is spliced into the calls that omit
the parameter. Every name a default uses is resolved where the function
is declared, and each spliced copy keeps that meaning: a call site with
another `DEFAULT_TIMEOUT` or `Mode` in scope still receives the
declaration's. A default computed at run time - a call to a function, a
closure, a `static`, or another parameter's value - is rejected with
`GR0014`. Each call site receives its own copy, so no two calls share a
default value.

Methods and associated functions accept both forms. A method call is
rewritten against the declaration its receiver's type reaches, so an
unrelated type that declares a method of the same name with other
parameters does not affect it. A receiver whose type is a generic
parameter uses the declaration of the bounding trait. Only a receiver
whose type is not settled where the call is written, with declarations
that disagree, is reported as `GR0013`; passing every argument
positionally is always accepted.

### 3.6 Structs

```
StructDecl = [ "pub" ] "struct" Ident [ Generics ] [ StructBody ] [ WhereClause ]
           | [ "pub" ] "struct" Ident [ Generics ] [ "(" [ TypeList ] ")" ]
             ":" BoundList [ WhereClause ] TypeBody
StructBody = "{" [ FieldList ] [ TypeItems ] "}" | "(" [ TypeList ] ")"
TypeBody   = "{" [ FieldList ] [ TypeItems ] "}"
FieldList  = SingleLineFields | MultiLineFields
SingleLineFields = Field { "," Field }
MultiLineFields  = newline Field { [ "," ] newline Field } [ "," ] newline
Field      = [ "pub" ] Ident ":" Type [ "=" Expr ]
TypeItems  = ImplItem { newline ImplItem }
```

Struct values are allocated inline when they are local variables, but
may escape to the managed heap via escape analysis (any field mutation
through a `&mut T`, any storage in a channel, any capture by a closure that
outlives the caller, etc.).

A struct or enum that contains itself with nothing in between, directly or
through other structs, tuples, and non-empty arrays (`struct A { a: A }`, or
`A` holding a `B` that holds an `A`), has no value that can be built and is
`GT0155`. An `Option`, a collection, or an enum variant that does not
contain the type ends the chain: `struct Node { next: Option<Node> }` and
`enum List { Cons(i64, List), Nil }` are fine.

Example:

```
pub struct Point { pub x: f64, pub y: f64 }
struct Wrapper { first: i32, second: i32 }
struct Marker
struct Empty {}
struct EmptyTuple()
```

Struct declarations follow Rust's three shapes. A missing body declares a unit
struct, braces declare a named-field struct, and parentheses declare a tuple
struct. Empty named structs use `struct Empty {}` and empty tuple structs use
`struct EmptyTuple()`.

**Field defaults.** A field may declare a default after its type. A struct
literal may leave such a field out, and takes the default for it; it may
also write the field, overriding the default. A field without a default is
required in every literal, and a missing one is `GT0035` naming it.

```
struct Sieve {
    limit: i64
    result: u32 = 0
    rng: Rng = Rng::new()
}

let s = Sieve { limit: 10 }
let t = Sieve { limit: 10, result: 7 }
```

A default is any expression, calls included, and is evaluated at every
construction that leaves the field out, so each value gets one of its own:
two `Sieve { limit: 1 }` never share an `Rng`. Every name in a default
means what it means where the struct is declared, whichever module the
literal is in. A default cannot read `self` or another field of its
struct, which do not exist yet when it runs (`GR0026`). A default is
checked against the field's type once, at the declaration.

A struct whose every field declares a default answers `T {}` and
`T::default()`, both building it from those defaults; `#[derive(Default)]`
on it is redundant (`GL0061`), and a derived `default()` on any struct
builds a defaulted field from its default. Enum struct variants take field
defaults the same way (`Rect { w: f64, h: f64 = 1.0 }`, then
`Shape::Rect { w: 2.0 }`). A decode (`json::decode::<T>`, `yaml`, `toml`)
reads a missing key as the field's default when the field carries no
`#[default(..)]` of its own. Once built, a defaulted field is an ordinary
field: printing, equality, ordering, and hashing do not see defaults.

**Field-init shorthand.** A lone name in a struct literal fills the field of
that name from the binding of that name, beside `name: value` fields:

```
let x = 1.0
let p = Point { x, y: 2.0 }
```

**Evaluation order.** A literal's field values are evaluated in the order the
type declares its fields, whatever order the literal writes them in. This
holds for a struct and for a struct-shaped variant, on every tier.

**Functional record update.** A struct literal may spread a base value
with `..base` and override individual fields:

```
let origin = Point { x: 0.0, y: 0.0 }
let shifted = Point { x: 10.0, ..origin }
```

Explicit fields win over the base for the same name; exactly one `..base`
spread is allowed. Fields copied from the base share its heap children and
are retained, so the base stays usable after the update.

A spread references every field the literal does not name, so the whole
struct has to be visible here (§6.3a): a struct with any private field
cannot be updated from outside the module that declares it, exactly as it
cannot be constructed there.

### 3.7 Enums (sum types)

```
EnumDecl = [ "pub" ] [ "packed" ] "enum" Ident [ Generics ]
           [ ":" ( UIntType [ "+" BoundList ] | BoundList ) ]
           "{" VariantList [ TypeItems ] "}" [ WhereClause ]
VariantList = SingleLineVariants | MultiLineVariants
SingleLineVariants = Variant { "," Variant }
MultiLineVariants  = newline Variant { [ "," ] newline Variant } [ "," ] newline
Variant  = Ident [ "(" TypeList ")" | "{" FieldList "}" ]
```

Enum values carry a discriminant and the payload of the active variant.
The built-in `Option` and `Result` are defined as:

```
pub enum Option<T> { Some(T), None }
pub enum Result<T, E> { Ok(T), Err(E) }
```

**Representation.** A declaration says how wide the discriminant is
stored, and nothing else about the enum changes with it:

| Declaration | Width |
|---|---|
| `enum Foo { .. }` | the smallest byte-aligned width holding every variant: 8, 16, 32, or 64 bits |
| `enum Foo: uN { .. }` | exactly `N` bits |
| `packed enum Foo { .. }` | the smallest number of bits holding every variant |
| `packed enum Foo: uN { .. }` | exactly `N` bits |

`N` is any unsigned width from `u1` to `u64`, sub-byte widths included;
anything else after the colon reports `GP0050`. A width too narrow for
the variants reports `GT0081` and names the width they need - `packed
enum Dir: u1 { N, E, S, W }` needs 2 bits. Variants are stored by their
position from zero in declaration order, whatever numbers they declare for
`as`, and the discriminant occupies the low `N` bits of its storage with the
rest zero, on every tier.

`packed` is contextual: it is a keyword only directly before `enum`, so
a binding, field, or function may still be called `packed`.

Everything a program can observe is independent of the choice - the
variant a value names, `==`, ordering, matching, `{}` and `{:?}`,
serialization, use as a `Map` key, and storage in an array or a tuple all
behave the same at every width.

**Variant names.** A variant belongs to its enum, and `Enum::Variant`
always names it. Two enums may declare variants of the same name, in one
module or in different ones (`enum Conn { Ready, Error }` beside
`enum Job { Ready, Pending }`). A variant may also be written bare: a
bare name resolves to the variant of an enum the current module declares,
and otherwise to the variant of the one enum in the program that declares
it. A bare name that two enums in the current module declare, or that no
enum in the current module declares and two elsewhere do, is ambiguous and
reported as `GR0009` with the qualified spelling; an enum declared in
another module never makes a bare name in this module ambiguous. A variant
never collides with an item of the same name. (`Option` / `Result` do not
reserve `Some` / `None` / `Ok` / `Err` against your enums.)

### 3.8 Traits

```
TraitDecl = [ "pub" ] "trait" Ident [ Generics ] [ ":" BoundList ] "{" TraitItems "}"
TraitItem = FnSig
          | FnDecl                         // with default body
          | "type" Ident [ ":" BoundList ] [ "=" Type ]
          | "const" Ident ":" Type [ "=" Expr ]
```

Traits support:

- Required and default methods.
- Associated types and associated constants (see below).
- Bounds on trait generics.
- Supertraits (`trait Foo: Bar + Baz`). A type that implements `Foo`
  implements `Bar` and `Baz` too; an `impl Foo for T` without them is
  `GT0115`.
- Default methods.

**Associated types.** A trait declares `type Item`, optionally with a
default; each `impl` supplies one concrete type for it. A projection
`Self::Item` or `T::Item` names that type in a signature or a body:

```
trait Holder {
    type Item
    fn get(&self) -> Self::Item
}
impl Holder for Label {
    type Item = String
    fn get(&self) -> Self::Item { self.text }
}
fn shout<T: Holder>(h: T) -> T::Item { h.get() }
```

A projection resolves, in order, to an equality constraint on the bound
(`T: Holder<Item = String>`), to the concrete impl when the base names a
type (`Label::Item`, or `Self::Item` inside an impl), to the trait's
default, and finally to the trait's single implementor. It is a compile
error when several impls supply the item and no equality constraint picks
one (`GT0061`); write the constraint or name the concrete type. A
supertrait's associated items are reachable through the subtrait that
inherits them, since a projection resolves at check time rather than
through dispatch. An impl that omits an associated item the trait
declares without a default is rejected (`GT0059`), and a projection of an
item nothing declares is rejected (`GT0060`). Every projection resolves to a concrete type before
lowering, so all three tiers agree.

Not supported: generic associated types (`type Item<T>`), associated
types on `dyn Trait` (there are no trait objects, §3.11), and inferring a
projection across several candidate impls without a constraint.

**Associated constants.** A trait declares `const MAX: i64`, optionally
with a default; each impl supplies a value. Read one as `Type::MAX`,
`Self::MAX`, or `T::MAX` through a bound:

```
trait Bounded {
    const MAX: i64
    const STEP: i64 = 5
}
impl Bounded for Gauge { const MAX: i64 = 100 }
fn headroom<T: Bounded>(g: T) -> i64 { T::MAX + T::STEP }
```

Each associated constant becomes an ordinary constant, so its value is
folded identically on every tier. `T::MAX` follows the same resolution
order as a type projection: the trait's default, else the trait's single
implementor.

**Trait bounds on generic functions (static dispatch).** A generic
function may bound its type parameters by a trait and call the trait's
methods on a parameter receiver:

```
trait Shape {
    fn name(&self) -> String
    fn area(&self) -> i64
}
fn report<T: Shape>(s: T) -> String {
    format("{}: {}", s.name(), s.area())
}
```

Each call site instantiates the type parameters independently, so one
generic function serves any number of concrete types in a program. The
bound is enforced at the call site: passing a type with no matching
`impl` is a compile error (`GT0017`). A method called on a bound
parameter resolves to the trait method's declared return type. Every
instantiation is monomorphised and the trait-method call is lowered to
the concrete impl's symbol (`Square::name`), giving static dispatch that
is bit-identical across the bytecode VM, the Cranelift JIT, and the LLVM
AOT tiers. A type parameter may carry several bounds (`T: Read + Write`),
and methods resolve from any of them and from their supertraits: with
`trait BufRead: Read`, a `T: BufRead` parameter answers `read`. A method
that two of those traits declare is `GT0117`. The arguments are
struct-typed; `dyn Trait` and blanket impls are not part of static
dispatch.

Gossamer does **not** support:

- Higher-ranked trait bounds (`for<'a> ...`).
- Trait objects of any kind. There is no `dyn Trait` (§3.11), so
  object-safety / dyn-compatibility rules do not apply - polymorphism
  is monomorphised generic bounds only.

### 3.9 Impl blocks

```
ImplDecl      = "impl" [ Generics ] Type [ WhereClause ] "{" ImplItems "}"
ImplDeclTrait = "impl" [ Generics ] TraitRef "for" Type [ WhereClause ] "{" ImplItems "}"
```

Inherent impls attach methods/associated items to a type. Trait impls
declare that a type satisfies a trait, and define exactly the items the trait
declares: an item outside that contract is `GT0072`, a method whose receiver,
parameters, or return differ from the trait's declaration is `GT0127`, and a
`(trait, type)` pair implemented twice is `GT0073` (§3.13).

Method receivers:

- `fn m(self)` - receives the value by copy (Copy types) or by
  managed reference (heap types). The caller's binding remains
  usable after the call.
- `fn m(&self)` - shared access. With managed references this is
  just "pass the ref".
- `fn m(&mut self)` - writable access. Same runtime as `&self`; used by the
  type checker to forbid mutating method calls on non-writable places. It does
  not provide Rust lifetime or non-lexical-borrow analysis (§7.5).

**Methods in the type's body.** A type may declare its conformances and its
members in one place, as Swift and C# do, while traits and standalone `impl`
blocks keep their Rust meaning. A struct or enum may hold its methods,
associated types, and constants in its own body, after its fields or
variants, and list the traits they implement after its name:

```
pub struct Sieve: Bench {
    limit: i64
    result: u32 = 0

    fn run(&mut self, iteration_id: i64) { .. }
    fn checksum(&self) -> u32 { self.result }
    fn doubled(&self) -> i64 { self.limit * 2 }
}

enum Shape: Area {
    Circle(f64)
    Rect { w: f64, h: f64 }

    fn area(&self) -> f64 { .. }
}

struct Pair(i64, i64): Display { fn fmt(&self) -> String { .. } }
```

By convention the body holds a type's primary API (constructors, accessors,
invariant checks, and the operations that define it) and `impl` blocks hold
its extended API (trait implementations, optional or platform-specific code,
and large groups of specialized methods). Neither form is required.

This is the same declaration as the type followed by the `impl` blocks its
body stands for, and the two spellings mean the same program in every way:
the front end writes those blocks beside the type before anything resolves,
with each item keeping its own spans. A body function whose name exactly one
listed trait declares implements that trait; a name no listed trait declares
is an inherent method; a name two or more listed traits declare is
`GP0069` (`Display` and `Debug` both declare `fmt`: write one of them as a
standalone `impl`). Associated types and constants follow the same rule.
A function that matches a listed trait's name but not its signature is
`GT0127` against that trait, never an inherent method. A trait listed on the
type and also implemented by a standalone `impl` for the same type is
`GT0073`, and a listed trait whose required items the body leaves out is
`GT0058`, as for a standalone block. Only listed traits are implemented: a
body function that shares a name with a trait the type does not list is
inherent. A tuple struct takes a body only in the braced form after its
fields; a generic type lists traits over its own parameters, and an `impl`
that needs bounds of its own stays standalone. `gos fix --rewriter
impl-into-type-body` moves standalone blocks into the body and
`--rewriter type-body-into-impl` moves them back; `gos fmt` never moves
code between the forms.

### 3.10 Generics

```
Generics  = "<" GenericParam { "," GenericParam } ">"
GenericParam = LifetimeParam | TypeParam | ConstParam
TypeParam = Ident [ ":" BoundList ] [ "=" Type ]
ConstParam = "const" Ident ":" Type [ "=" Expr ]
```

Lifetime parameters exist syntactically only for FFI signatures that
mirror Rust crates - they are parsed and ignored by the type checker in
safe code. In normal code, lifetimes are never written.

Generic instantiation in expressions uses the turbofish `::<T>`:

```
let v = Vec::<i32>::new()
let tx, rx = channel::<String>()
```

The bare form `name<T>(...)` is also accepted when the parser can
disambiguate with one-token lookahead after the closing `>` (must be
`(`, `::`, or `{`).

A const parameter over an array length binds the length of a fixed-size
array parameter:

```
fn sum<const N: usize>(xs: [i64; N]) -> i64 {
    let mut acc = 0
    for x in xs { acc += x }
    acc
}
```

Each call supplies `N`: from the length of an array argument whose type
names it, or from an explicit turbofish (`zeros::<4>()`), and a call that
gives it neither reports `GT0088`. A caller's own const parameter may
supply a callee's (`fn outer<const M: usize>(xs: [i64; M]) -> i64 {
sum(xs) }`). Inside the body `N` is a value of its declared type
(`N`) and a repeat count (`[0; N]`); the body may iterate the
parameter and read `xs.len()`, and a function may take more than one const
parameter (`<const N: usize, const M: usize>`). A `-> [T; N]` result is a
fixed `[T; k]` array at the call site.

A struct, a tuple struct, or an enum may declare const generic parameters,
and a field or variant payload may name one as an array length
(`struct Ring<const N: usize> { items: [i64; N], head: i64 }`,
`enum Grid<const N: usize> { Filled([i64; N]), Empty }`). Each instantiation
of such a struct is laid out with its own length, so `Ring<3>`'s array is
stored inline in the struct, and every method and function that names the
type is specialised for the value. A variant
constructor takes each const argument from its payload the way a literal
takes it from its fields.
A struct literal takes each const argument from the length of the array field
that names it, from a caller's own const parameter it forwards, or from the
type the context expects (`let r: Ring<3> = ...`); a literal that gives it
none reports `GT0088`. A variant with no payload (`Grid::Empty`) takes each
const argument from the type the context expects. Methods in
`impl<const N: usize> Ring<N>` read `N` as a value, and a method call supplies
it from the receiver's type, whether written `r.capacity()` or
`Ring::capacity(r)`; a method's signature may name it
(`fn snapshot(&self) -> [i64; N]`), and its array result is a fixed `[T; k]` at
the call. An associated function with no receiver takes the block's const
arguments from the turbofish on the type it is called through
(`Ring::<3>::blank()`) or from the instantiation the context expects
(`let r: Ring<3> = Ring::new()`), and a call that names neither reports
`GT0088`. A method receives a const parameter as a value only when its body
names it.

Lists, maps, sorting, and printing call a type's `eq`, `cmp`, `partial_cmp`,
`fmt`, and `hash` with the values alone. Such a method can read a const
parameter only when an array field of the type has it as its length;
otherwise it is `GT0162`. Store the number in a field and read the field:

```text
struct Modulo<const M: i64> { v: i64 }           // GT0162 if `fmt` reads `M`
struct Modulo { v: i64, modulus: i64 }           // `fmt` reads `self.modulus`
```

All of this runs identically on the bytecode VM, the Cranelift JIT, and the LLVM AOT
tiers.

Monomorphisation specialises each `(def, substs)` pair independently
and runs identically on the bytecode VM, the Cranelift JIT, and the
LLVM AOT tiers. A generic parameter may be instantiated with a scalar
or with an aggregate - a struct, tuple, fixed-size array, `Vec<T>`,
`String`, or `f64` - and the aggregate is threaded by value through the
specialisation, including across recursive calls. Generic struct types
(`struct Wrapper<T> { value: T }`) and their `impl<T>` methods
specialise per instantiation on every tier. Bounds are static dispatch
and may be written several to a parameter (`T: A + B`), in the parameter
list or in a `where` clause, and a bound brings its supertraits' methods
with it; there is no `dyn Trait` and no blanket impl.

### 3.10a Lane vectors

`Simd<T, N>` is a fixed-width vector of `N` lanes of one scalar type, and
`Mask<N>` is its `bool` form. Both are prelude types. The lane type is `i8`,
`u8`, `i16`, `u16`, `i32`, `u32`, `i64`, `u64`, `f32`, or `f64`; `N` is 2,
4, or 8, and also 16 for lanes of 32 bits or fewer and for `Mask`. Any other
lane type or count, and any operation the lane type does not define, reports
`GT0089`.

A vector is built with `Simd::from_array([..])`, which takes `N` from the
array's length; `Simd::splat(v)`, whose lane count comes from the type the
context expects; or `Simd::load(xs, offset)`, which reads `N` lanes of a `Vec`,
slice, fixed array, or `ffi::View` and also takes `N` from the expected type.
`v.store(&mut xs, offset)` writes the lanes back. A load or store checks its
whole window once and panics with the same message on every tier when the
window reaches past either end, before any lane moves. `Simd::load_or(xs,
offset, fill)` never panics: a lane whose index lies outside `xs` is `fill`,
so a loop reads the tail of a sequence with the same code as its body.
`v.store_prefix(&mut xs, offset, n)` writes the first `n` lanes, each write
checked. `Simd::gather(xs, indices)` reads `xs[indices[i]]` into lane `i`,
each read checked.

`+`, `-`, and `*` apply lane by lane to float and integer lanes, `/` to float
lanes, `+%`, `-%`, `*%`, `<<`, `>>`, `<<%`, and `>>%` to integer lanes, and
`&`, `|`, and `^` to integer lanes and masks. A lane shift takes its amount
modulo the lane width, as `<<%` does. Both operands share one vector type,
which the result has too.

The methods on a vector:

- `to_array`, `min`, `max`, `abs`, and `sqrt` (float lanes).
- `lanes_eq`, `lanes_ne`, `lanes_lt`, `lanes_le`, `lanes_gt`, and `lanes_ge`,
  each answering a `Mask<N>`.
- `reduce_sum`, `reduce_min`, `reduce_max`, and, on integer lanes,
  `reduce_and` and `reduce_or`. `reduce_sum` folds its lanes in one fixed
  pairing order.
- On integer lanes, `saturating_add` and `saturating_sub` (clamped to the
  lane type's range) and `abs_diff` (answering the unsigned lane type of
  the same width). On float lanes, `mul_add(a, b)`, which computes
  `v * a + b` with one rounding.
- `cast::<U>()` converts each lane as `as` does (§3.1); `to_bits` answers the
  lanes' bits as the unsigned lane type of their width, and
  `Simd::from_bits(v)` reverses it.
- `widen_low` and `widen_high` convert the low or high half of the lanes to
  the lane type of twice the width, answering `N / 2` lanes;
  `a.narrow(b)` converts the lanes of `a` and then `b` to the lane type of
  half the width, answering `2 * N` lanes, with integers clamped to the
  narrower range and floats rounded.
- `v.swizzle([i, ..])` answers the lanes the literal indices name, and
  `a.concat_swizzle(b, [i, ..])` picks from the `2 * N` lanes of `a` then
  `b`; an index list's length is the result's lane count, and an index out
  of range is `GT0089`. `a.interleave(b)` answers the lanes of `a` and `b`
  alternating, as two vectors of `N`. On `u8` lanes, `v.swizzle_dyn(idx)`
  answers `v[idx[i]]` in lane `i`, and zero where `idx[i]` is `N` or more.

The methods on a mask: `select(if_true, if_false)`, `reduce_and`,
`reduce_or`, `any`, `all`, `to_bitmask` (a `u64` with lane `i` at bit `i`),
`Mask::from_bitmask(bits)`, and `first_set` (the lowest set lane as an
`Option<i64>`).

A function may be generic over the lane count, `fn dot<const N: usize>(a:
Simd<f64, N>, b: Simd<f64, N>) -> f64`, and every operation answers the same
bits on the bytecode VM, the Cranelift JIT, and the LLVM AOT tiers.

### 3.11 Dynamic dispatch

There is no `dyn Trait` and no trait-object type. `dyn` is not a
reserved word, and the `dyn Trait` type spelling does not parse
(`GP0001`). Polymorphism is provided by generic bounds with static
dispatch (§3.10): `fn f<T: Trait>(x: T)` monomorphises per call site.
A heterogeneous collection is modelled with an `enum` whose variants
carry the alternatives, matched exhaustively.

For closures, the callable trait type `Fn(args) -> ret` (§3.5) is the
one place a value of "some callable" is passed dynamically; it is a fat
pointer, but it is not spelled `dyn`.

### 3.12 Type aliases

```
TypeAlias = "type" Ident [ Generics ] "=" [ "new" ] Type
```

Without `new` the alias is **transparent**: the name is a second spelling
of the target and substitutes for it everywhere, so the two are the same
type and interchange freely. Aliases take parameters
(`type Pair<A> = (A, A)`). An alias that reaches itself is rejected
(GT0024).

```
type Id = i64
type Pair<A> = (A, A)
```

With `new` the alias is **opaque**: it declares a type of its own over an
unchanged representation. `newtype UserId = i64` makes `UserId` and
`i64` distinct, as are two opaque aliases of the same target. The
distinction exists only in the checker - the runtime value is the
representation, so an opaque alias adds no layout, no indirection, and no
cost on any tier.

```
newtype UserId = i64
```

An opaque alias converts to and from its own representation with
`.into()`, in both directions and without work. A fixed array converts
into the `Vec` of its element the same way. Every other pair requires an
`impl From` written for it; reaching for `.into()` without one is GT0066.

The target of `.into()` - and of the fallible `.try_into()`, which reaches
an `impl TryFrom` and answers `Result<B, E>` - comes from the use site,
never from the receiver. To an integer type from an integer or a float,
`.try_into()` is built in: it answers `Ok(v as T)` when `v` fits `T` (a
float truncated toward zero) and an `errors::Error` naming `T` when it does
not, NaN and the infinities included
(`let b: Result<u8, errors::Error> = v.try_into()`). From a `Vec`, slice,
or array to a fixed array `[T; N]` of its element it answers the array when
the length is `N` and an `errors::Error` naming both lengths otherwise.
Because `.try_into()` always answers a `Result`, `.unwrap()` and `?` on it
take their target from the use site too
(`let a: [i64; 3] = v.try_into()?`).
Any other pair with no `impl TryFrom` behind it is GT0066. An annotated binding, a typed parameter, and a
return position each fix it; a call none of them reach has no target at
all, which is GT0066 as well.

An opaque alias inherits equality, ordering, hashing, and formatting from
its representation, which is what lets it be a `Map` or `Set` key, sort,
and print. It inherits nothing else: the representation's methods
(GT0002) and operators (GT0003) are not part of it, and are reached by
converting or by writing an `impl` on the alias. Inherent and operator
`impl` blocks apply to an opaque alias as to any other type.

A struct field typed by either form of alias serializes as the
representation and decodes back to the alias (§10.3).

### 3.13 Derivable traits

A struct may be annotated with `#[derive(...)]` to have standard trait methods
generated automatically:

```
#[derive(PartialEq, Eq, Default, Debug)]
struct Point { x: i64, y: i64 }
```

The supported traits are `Debug`, `Default`, `PartialEq`, `Eq`, `PartialOrd`,
and `Ord`:

- `PartialEq` / `Eq` - `==` and `!=` compare field-by-field. (`Eq` is a marker
  requiring `PartialEq`.) Note structs / enums already compare by value with no
  derive (§3.12); the derive forces it for generic / container-field types.
- `PartialOrd` / `Ord` - `<` `<=` `>` `>=` order field-by-field (structs) or by
  variant rank then payload (enums). Ordering is declared, not automatic: a
  struct or enum is ordered - sorted, compared with `<`, passed to `min` /
  `max`, used as a `BTreeMap` / `BTreeSet` key or heap element, or bound by
  `Ord` - only with this derive or an `impl Ord` writing its own `cmp`
  (GT0143, whose `gos check --fix` adds the derive). A derived order needs
  every field ordered. Equality stays automatic for every type.
- `Default` - `Type::default()` builds a zero-valued instance (`0` / `false` /
  `""` / `[]` / each field type's own default; skipped when a field type has no
  derivable default).
- `Debug` - `{:?}` renders `Name { field: value, … }`.

A plain struct or enum whose fields all render gets that structural rendering
with no derive at all, on both channels: `Display` (`{}`) and `Debug`
(`{:?}`). A **generic** type does not: what its fields render as depends on
the arguments each instantiation supplies, so the declaration asks for the
rendering with `#[derive(Debug)]`. Formatting a generic type without one is
`GT0062`, on every tier.

`Display` and `Debug` are distinct contracts, exactly as in Rust. Each
declares one method that answers a `String`, and both are written `fn fmt`;
the `impl` header is what says which contract a block supplies. Neither
channel borrows the other's method, so `impl Display for T { fn fmt }` leaves
`{:?}` showing the synthesized shape and `impl Debug for T { fn fmt }` leaves
`{}` showing it. `x.to_string()` renders through `Display`, whether that is
the synthesized rendering or a written one; declaring the rendering as
`fn to_string` inside an `impl Display` block is `GP0053`, with the rewrite
that names it `fmt`.

An `impl Trait for Type` block defines exactly the items the trait declares. A
`fn` the trait does not declare is `GT0072` - it would become an inherent
method under a misleading header, reachable by name but never through the
trait - and belongs in an inherent `impl Type { … }` block or in the trait's
own declaration. One `(trait, type)` pair is implemented once: a second block
for the same pair, or an `impl Debug for T` competing with a
`#[derive(Debug)]` on `T`, is `GT0073`.

`Clone` is **not** derivable (`GT0025`): structs copy by value, so `let b = a`
copies and `a.clone()` is a universal builtin. `Hash`, `Copy`, `Display`, and
serde are likewise automatic; `From` / operators are written `impl Trait for T`.

The methods are synthesized as ordinary Gossamer `impl` source at parse time,
so they compile and run identically on every tier. Fields may be primitives,
`String`, `[T]`, **nested structs** (which derive the same traits), and the
struct may be **generic** (`struct Wrap<T> { … }`).

`#[derive(...)]` also works on **enums**, generic ones included, and on
variants with struct payloads. Tuple (`Circle(f64)`), unit (`Point`), and
struct-payload (`Rect { w, h }`) variants may be mixed freely:
`Clone`, `PartialEq` / `Eq`, `Debug` (`Rect { w: 2, h: 3 }`), and
`Default` (which selects the `#[default]` unit variant) all derive and
run identically on every tier.

A struct, tuple, fixed array, `Vec`, or float used as a `Map` / `Set` key is
hashed and compared by value on every tier - so two equal-valued keys at distinct
allocations resolve to the same entry - with no `#[derive(Hash)]`; hashing is
automatic, and `#[derive(Hash)]` is rejected (`GT0025`). The container keeps a
key of its own, so writing the binding a key came from afterwards never moves
a stored key. Float keys compare by IEEE total order, unlike Rust, which
has no float keys: `-0.0` and `0.0` are two keys, a NaN key finds itself, and
a `BTreeMap` orders negatives, `-0.0`, `0.0`, positives, then NaN.

Maps and sets key a struct with `impl Drop` by its fields and hold a
reference to it, like Rust's `Rc<T>`. Its `drop` runs when the last reference
goes, such as when you remove the key or drop the container. If you change a
key's fields through another reference after inserting it, the container may
not find it again.

A key type with a hand-written `impl PartialEq` is `GT0138` where the
container would never call that `eq`: a `Map` or `Set` hashes and compares
keys structurally, and a `BTreeMap` / `BTreeSet` seats them by `cmp`, which is
structural unless the type writes its own `impl Ord`. Key such a type by the
fields its `eq` compares, or give it a `cmp` that answers 0 exactly when `eq`
is true and key an ordered container.

---

## 4. Variables, expressions, statements

### 4.1 Bindings

```
LetStmt = "let" LetTargets [ ":" Type ] [ "=" ExprList ]
LetTargets = Pattern { "," Pattern }
ExprList = Expr { "," Expr }
```

- `let x = 1` - immutable binding, type inferred.
- `let mut x = 1` - mutable binding.
- `let a, b = pair` - destructuring.
- `let a, b = 1, 2` - the same list, written out element by element.
- `let a, (b, c) = 1, (2, 3)` - a nested element keeps its parentheses.
- `let Point { x, y } = p` - struct destructuring.
- `let Point { x: a, y: b } = p` - renamed struct destructuring.
- `let Nested { p: Point { x, y }, label } = n` - nested struct.
- `let Shape::Pair(m, n) = s` - enum / tuple-struct variant.
- `let &mut value = writable` - copy the value behind a mutable reference.
- `let (A(g, _) | B(g)) = v` - or-pattern (alternatives must bind the
  same names).
- `let x: i64 = 1` - annotated.

A `let` lists its targets separated by commas, and a list of two or more
binds the elements of a tuple value element-wise. Writing that list as a
parenthesised tuple pattern - `let (a, b) = pair` - reports `GP0042` and
carries the paren-free rewrite. Parentheses group a pattern only where one
sits beside others: a `match` arm, a `for` binding, a parameter, and a
nested element of the list itself.

A right-hand side may be written as a list too, in which case it is the
tuple its elements form: `let a, b = 1, 2` and `let a, b = (1, 2)` are the
same binding.

A `let` pattern must be irrefutable (it always matches); a refutable
pattern requires `let ... else { ... }` (the `else` block must diverge).
Irrefutable struct, nested-struct, variant, and or-pattern destructuring
bind correct values on the bytecode VM, the Cranelift JIT, and the LLVM
AOT tiers.

Shadowing is permitted, with one exception. A `let` in an inner block that
hides an outer `let mut` binding of the same name, where nothing assigns the
outer binding, borrows it mutably, or calls a method on it, is rejected with
`GT0139`: its `mut` says a write to the outer binding was meant, and the
inner `let` declares a second binding instead.

A `let` may leave out its value (`let mut x: i64`), and an assignment after
it supplies one. Every read of such a binding must follow an assignment on
every path that reaches it - each branch of an `if` or `match`, past a loop
that may not run - or the program is rejected with `GT0129`. A path that
cannot continue (`return`, `break`, `continue`, a `panic`) needs none. A
closure or a `defer` reads its bindings where it is written, so they must be
assigned there.

A comma-separated list on the left of `=` is a destructuring target: each
element is written from the matching element of the right-hand side, which
is evaluated in full before the first write. Every element must be a
writable place - a binding, a field, an index, a tuple position, or a
dereference - or `_`, which discards its element. Targets nest, and a
nested one keeps its parentheses. A compound operator pairs element-wise:
each place is read, combined with its own element of the right-hand value,
and written back.

```
a, b = b, a
p.x, xs[1] = 5, 6
head, (left, right) = 1, (2, 3)
_, kept = 99, 42
x, y += 2, 3
```

The left side of `=` is a pattern and the right side is an expression. This
makes the two uses of reference syntax complementary: `&mut place` in an
expression creates a mutable reference, while `&mut pattern` in a pattern
matches and removes a mutable-reference layer. Only `mut name` makes a binding
reassignable. For example, `let &mut value = reference` does not make `value`
reassignable; `let &mut mut value = reference` does.

For a simple top-level copy, `let value = *reference` is usually the clearest
spelling. Reference patterns remain useful and uniform when nested, such as
`let name, &mut count = entry`.

### 4.1a Constants and statics

```
ConstItem  = "const" Ident ":" Type "=" Expr
StaticItem = "static" [ "mut" ] Ident ":" Type "=" Expr
```

A `const` is a value fixed while compiling. An integer `const` or `static`
initializer is evaluated in its declared type at every step, as the same
arithmetic would run: a step that overflows, divides by zero, or shifts by an
amount outside `0..BITS` is `GT0134`
(`const SPAN: i64 = 1_000_000_000 * 60 * 60 * 24 * 365 * 300`). The wrapping
operators (`+%`, `*%`) and unary `-` wrap there as they
do at run time. The same evaluation reaches arithmetic in a function body
whose operands are literals, `const` items, and immutable bindings a constant
initializes: an overflow there, a division or remainder by a constant `0`,
and a non-wrapping `as` of a constant that does not fit its target
(`300 as u8`) would panic every time the line runs, and are `GT0134` too; a
constant index past a fixed array's end through such a binding is
`GT0133`.

A `static` is one cell for the whole program. A `static mut` is read and
written only inside `unsafe { }` (`GT0132`): every goroutine reaches the cell
with no lock, so the access site vouches that nothing else touches it at the
same time. State goroutines share lives in a synchronized `static`:

```gossamer
use std::sync

static HITS: sync::AtomicI64 = sync::AtomicI64::new(0)
static mut SETUP_RUNS: i64 = 0

fn record() { HITS.fetch_add(1) }
fn setup() { unsafe { SETUP_RUNS += 1 } }
```

An item may be declared inside a function body. Its name is seen only in the
block that declares it: by the block's other items wherever they are written,
and by its statements from the declaration on, as a `let` binding's is. Until
then a statement reads the name as it is meant outside the block. Otherwise it
is an ordinary item. It reads no local or parameter of the function around it, and a
`static` declared there is still one cell for the whole program.

```gossamer
fn next_id() -> i64 {
    static mut LAST: i64 = 0
    unsafe {
        LAST += 1
        LAST
    }
}
```

### 4.2 Expressions

Every construct except `let`, `use`, item declarations, and control
flow **statements with a trailing `;`** is an expression. Block
expressions return their tail expression:

```
let n = {
  let x = 2
  x * x
}
```

The control-flow constructs `if`, `match`, `loop`, `while`, `for`,
`unsafe { ... }`, and `{ ... }` are expressions. `while` and `for`
evaluate to `()`. `loop` can return a value via `break value`; a `loop`
left only by plain `break`s evaluates to `()`, and one nothing breaks out of
has type `!`.

**Evaluation order.** The arguments of a call, the elements of a literal, and
the two sides of an operator are evaluated left to right, and each is read when
its turn comes: in `f(m, m.remove(k))` the first argument still contains `k`.
Struct fields and named arguments follow the declaration's order. An
assignment evaluates its value first, then each index in the place it writes,
once: `xs[f()] += g()` runs `g`, then `f`.

A comparison (`==`, `!=`, `<`, `<=`, `>`, `>=`), or comparisons joined by
`&&` / `||`, written as a statement drops its answer and is `GT0136`: `count == 5` on its own line meant `count = 5`, an
`assert`, or a condition.

### 4.3 Reference expressions

`&mut expr` creates a writable reference and requires `expr` to be a
mutable place. It refers to the source place rather than copying it:
after `let r = &mut x`, a write through `r` is observable through `x`. A
fresh temporary, such as `&mut [1, 2]`, is also a writable source place.
`let r = &mut x` permits writes through `r` without permitting `r` itself
to be rebound. There is no shared `&expr` (`GP0055`): a binding or an
argument already reads the value without copying it.

`*expr` reads through a `&mut` reference (`&mut T -> T`); it is not
restricted to `unsafe` and there are no raw pointers to dereference. On a
value, `*` is `GT0154`. Dereference is also implicit at `.` and index
operators, so an explicit `*` is rarely needed.

### 4.4 Control flow

#### `if`

```
IfExpr      = "if" Condition Block [ "else" ( IfExpr | Block ) ]
Condition   = CondClause { "&&" CondClause }
CondClause  = "let" Pattern "=" Expr | Expr
```

An `if` without an `else` has type `()`. With `else`, both arms must
produce the same type (or one is `!`).

A condition is a let-chain: a sequence of clauses joined by `&&`, where
each clause is either a `let` binding (`let PAT = expr`, which matches a
refutable pattern against a scrutinee) or a boolean expression. The chain
holds when every clause holds: each `let` clause must match and each
boolean clause must be `true`. Earlier `let` bindings are in scope for
every later clause and for the body and `else` branch.

```
if let Some(x) = a && let Some(y) = b && x > 0 {
  use(x + y)
}
```

A `let` clause chain is `&&`-only: joining `let` clauses with `||`
without parentheses is a parse error (`GP0001`). The construct is a
front-end desugar into nested `match`, so it runs identically across all
tiers.

#### `match`

```
MatchExpr = "match" Expr "{" MatchArm { MatchSep MatchArm } [ "," ] "}"
MatchArm  = Pattern [ "if" Expr ] "=>" ( Expr | Block )
MatchSep  = "," | LineBreak
```

`match` is exhaustive. Non-exhaustive `match` is a compile error.
Arms on separate lines do not need commas. Same-line expression arms require
a comma; a block body also forms an unambiguous arm boundary.
Patterns support literals, wildcards (`_`), ranges, bindings,
struct/enum destructuring, and or-patterns (`A | B`). Ranges may be
closed (`1..=10`), exclusive (`1..10`), or open-ended: `..=hi` and
`..hi` (open start), or `lo..` (open end, covering up to the type maximum
inclusive). Literal and range patterns over an integer or `char` count
toward exhaustiveness by the values they cover, so arms whose ranges tile
the type need no `_` (`0..=127` and `128..=255` cover a `u8`; the `char`
ranges skip the surrogate code points no `char` holds). A guarded arm
does not count, and a missing span is reported as a range
(`100..=199`). An arm every value of which earlier unguarded arms already
match, a `_` after ranges that tile the type included, can never run and is
the error `GM0002`. An
inclusive marker requires an upper bound, so bare `..=` and `lo..=` are
parse errors. A bound is a literal or a primitive integer limit
(`i64::MIN..=-1`, `128..=u8::MAX`), which stands for its literal; any other
path as a bound is `GP0059`, and a named constant is matched with a guard.

```
match divide(a, b) {
  Ok(v) => println("got: {}", v),
  Err(e) => eprintln("err: {}", e),
}
```

#### `while`, `loop`, `for`

```
WhileExpr  = "while" Condition Block
LoopExpr   = "loop" Block
ForExpr    = "for" Pattern "in" Expr Block
```

A `while` condition is the same let-chain form as `if` (see above): a
sequence of `let PAT = expr` and boolean clauses joined by `&&`, with
earlier bindings in scope for later clauses and the body. The loop runs
while the whole chain holds.

`for` desugars to a loop that calls `.next()` on an iterator. Any type
implementing `Iterator<Item = T>` (see §10.4 on stdlib traits) can be
ranged over. The built-in ranges `a..b` and `a..=b` implement
`Iterator`.

A `for` over a collection walks the value it held when the loop began, as a
`let` copy of it would. A body that pushes onto, removes from, or writes
elements of the collection it walks changes the collection after the loop,
not which elements the loop visits: `for x in xs { if x == 2 { xs.remove(..) } }`
over `#[1, 2, 2, 3]` visits all four elements and leaves `#[1, 3]`.

A `for` over `&mut xs`, where `xs` is a `Vec`, a fixed array, a slice, or a
window of one, binds a `&mut` to each element in turn: `for row in &mut grid {
row.push(0) }` and `for n in &mut xs { *n += 1 }` write the elements in place,
whatever type they hold. A tuple or struct pattern binds a `&mut` to each part
it names (`for (a, b) in &mut pairs { *b += *a }`). A map, a set, and a
`String` give a loop their elements to read, so a `for` over `&mut` of one is
`GT0161`. Write a map's values by key: `for k in m.keys() { m[k] += 1 }`.

A `Result` or an `Option` is not a sequence, and a `for` over one is
rejected (`GT0067`). Each holds at most one value and carries no element
type, so such a loop would bind nothing and run zero times while whatever
its body read off the binding still type-checked. Take the value out
first - with `?`, a `match`, `if let Some(v) = ..`, or `unwrap_or(..)` -
and iterate that.

#### `break`, `continue`

`break [expr]` exits the innermost loop (value only valid in `loop`).
`continue` jumps to the next iteration. Labeled variants
(`'outer: loop { break 'outer; }`) are supported.

#### `return`

`return expr` exits the enclosing function. A bare `return`, or one at the
end of its line, returns `()`. A statement after one that never completes
(`return`, `break`, `continue`, a call of `panic`, `todo`,
`unimplemented`, or `unreachable`, or an expression of type `!` such as
`process::exit(..)`, a `loop` nothing breaks out of, or an `if`
whose every branch leaves) can never run and is `GT0135`.

#### `arena`

```
ArenaStmt = "arena" Block
```

`arena` is a contextual keyword (an identifier `arena` not followed by
`{` is an ordinary name). Every allocation made while the block runs is
bump-allocated into a fresh arena and freed wholesale when the block
exits, on every exit path - the construct desugars to
`runtime::arena_push()` plus a block-scoped
`defer runtime::arena_pop()`. The block is statement-position only and
yields `()`; a tail expression is evaluated and discarded.

Contract: a value allocated inside the block must not be referenced
after the block exits (no assignment to outer bindings, no stores into
outliving containers, no channel sends, no captures that outrun the
block). `Weak` references to arena values upgrade to `None`. Arenas
nest; inner arenas free at their own close brace.

#### `cohort`

```
CohortExpr   = "cohort" [ "(" CohortArgs ")" ] Block
CohortArgs   = CohortArg { "," CohortArg }
CohortArg    = "policy" ":" PolicyVariant
             | "timeout" ":" IntLiteral
             | "context" ":" ContextVariant
PolicyVariant  = "Policy" "::" ( "FailFast" | "CollectAll" | "Race" )
ContextVariant = "Context" "::" ( "Default" | "Isolated" )
```

`cohort` is a contextual keyword (an identifier `cohort` not followed by
`{`, or by a parenthesised header and `{`, is an ordinary name). Every
goroutine started with `spawn` while the block runs belongs to the
cohort, and the block cannot be left until each of them has finished:
a child cannot outlive the block that started it.

The block is an expression yielding `Result<(), errors::Error>`, so it
binds and composes with `?`. A tail expression in the body is evaluated
and discarded, as in `arena`. The construct desugars to
`runtime::cohort_push(..)`, a block-scoped `defer runtime::cohort_pop()`,
and a tail `runtime::cohort_join()`, so the join runs on every exit path
including `return`, `break`, and a `?` out of the middle of the block.

A child fails by panicking or by answering `Err`. Under the default
`Policy::FailFast` the first failure cancels its siblings and becomes the
cohort's `Err`; the reported failure is the one with the lowest spawn
index, not the first to arrive, so the answer never depends on completion
order or on which tier is running. `Policy::CollectAll` runs every child
and reports every failure; `Policy::Race` stops at the first success.

Cancellation is cooperative. A cancelled child observes cancellation as
an operation's ordinary "nothing more is coming" answer - a `recv`
reports `None`, the same answer a closed channel gives, and a `sleep`
returns early - so it leaves through its own normal exit path and its
`defer` frames and destructors run in order. Nothing is killed. Pure
computation is not a cancellation point; a CPU-bound child cooperates by
polling `runtime::cohort_cancelled()`. `timeout:` cancels the cohort once
the given number of milliseconds has passed.

`on_error:` decides what the cohort DOES with a child's failure, where
`policy:` decides when the block stops waiting. `OnError::Propagate` (the
default) makes the first failure the block's `Err`; `OnError::Log` names
every failure on stderr as it happens and the block answers `Ok`;
`OnError::Ignore` answers `Ok` and says nothing. No disposition makes a
child unaccountable: it is still counted, still drained, and a child that
never finishes is still named by the drain report.

`cancellable: false` exempts the cohort and everything under it from
cancellation - what a shielded region asks for. The exemption covers
cancellation only; the block still drains and still reports.

`drain: ms` bounds the wait for the children once the body is done, which is
a different question from `timeout:`, that bounds the body's own work. A
cohort with no `drain:` waits as long as its children take, because leaving
the block is the program's statement that they are finished. A drain that
gives up names what it left running.

`isolation: Isolation::Thread` runs each child on a dedicated OS thread for
its whole life, which is what synchronous Rust FFI and never-yielding
CPU-bound work need. `Isolation::Shared` is the default, and channels work
across both unchanged. The key names what it decides - whether a child owns
a thread - and leaves `context` to `context::Context`, the cancellation type
a cohort may one day inherit; the retired `context:` spelling reports
`GP0056` with the rewrite.

`runtime::cohorts()` answers one descriptor line per live cohort, oldest id
first, naming its id, parent, completion policy, error disposition, how many
children are outstanding, whether it is cancelled, and the spawn indices that
have not left. A child spawned with a `reason:` label is named by that label
beside its index. A cohort is enumerable so a program can say what it is still
waiting on without joining it. A drain that gives up names those same children
rather than only counting them. `runtime::root()` answers the root cohort's
line in that same shape - the one cohort every program has, and the one whose
drain bounds process exit.

`main` runs inside an implicit root cohort, so every `spawn` belongs to
one: no goroutine outlives the program, and a child failure that nothing
observed through its join handle is reported on stderr at exit instead of
vanishing. The root's policy is `CollectAll`, so one child's failure never
cancels another's work.

When `main` returns, the root cohort drains: the program waits for the
children `main` left running, up to 30 seconds, then exits without the ones
still running and names them on stderr. Children parked where nothing left
in the program can wake them (every remaining goroutine waiting on a
channel, a lock, or a join, with no timer, I/O, or outside thread able to
act) can never finish, so the drain names them and exits at once. The exit
status is the one `main` gave either way. `main` is exempt from `cohort { }`
for this reason, and so it is also where a task can be forgotten: a handle
bound by `let task = spawn(..)` and never used is `GL0065`, an error unless
an item's `#[lint(warn(unjoined_task))]` lowers it, since nothing waits for
that task's work before `main` goes on.

The root cohort is `main`'s alone. Its extent is the process, which is the
same extent `main` has, and is longer than any other function's - so a
`spawn` in a function other than `main` must be written lexically inside a
`cohort { }` in that same function body. Anywhere else it is `GT0086`. See
[Spawn scope](#spawn-scope).

```
fn gather() -> Result<(), errors::Error> {
  cohort {
    let a = spawn(|| fetch("one"))
    let b = spawn(|| fetch("two"))
    println("{} {}", a.join()??, b.join()??)
  }
}
```

#### `defer`

```
DeferStmt = "defer" Expr
```

`defer` is contextual (§2.4): it opens the statement only in statement
position and directly before a name, a keyword, or `{`, so a binding,
field, or function may still be called `defer`.

`defer` is **block-scoped**, following Swift and Zig rather than Go: a
deferred expression runs when control leaves its *enclosing block* - by
falling off the end, `return`, `break`, or `continue` - not when the whole
function returns. Within a block, deferred expressions run in LIFO order. The
argument is any expression, commonly a call or a `{ }` block.

```
fn read_all(path: String) -> Result<Vec<u8>, Error> {
  let file = os::open(path)?
  defer file.close()      // runs when this function's block exits
  file.read_to_end()
}
```

A panic unwinding a frame and `process::exit(code)` run the frame's pending
deferred expressions too: an exit unwinds the calling goroutine, innermost
frame first, and the process ends with `code` once its root is reached. A
deferred expression that calls `process::exit` replaces a panic in flight,
and the frame's other deferred expressions still run. `process::abort()`
ends the process at once.

Because the scope is the nearest `{ }`, a `defer` inside a loop body runs at
the end of *each* iteration:

```
while let Some(conn) = listener.accept() {
  defer conn.close()      // closed at the end of every iteration
  handle(conn)
}
```

Deferred expressions are **evaluated when they run**, not when registered:
they read the current value of any variable they reference at block exit (the
same capture rule as Swift/Zig). A deferred expression's own value and any
control flow inside it are discarded; a panic raised inside one propagates,
and the deferred expressions still pending run as it unwinds.

#### `spawn` / `join`

`spawn(f)` runs the callable `f` (a function or closure taking no
arguments) on a goroutine and returns a `JoinHandle<T>`, where `T` is
`f`'s return type. `handle.join()` blocks until the goroutine finishes
and yields its outcome as `Result<T, String>`: `Ok(value)` on a normal
return, or `Err(message)` if the goroutine panicked.

`spawn` is the only way to start a goroutine. Every one attaches to the
cohort it is written inside, so a goroutine never outlives the block that
started it and a failure nobody joined is still reported. There is no
detached form.

Ownership is fixed at the spawn and there is no re-parenting: nothing
moves a running goroutine from one cohort to another, so the block a
child belongs to is decided once, where it was written.

### Spawn scope

A `spawn` is an error unless one of these holds:

1. it is lexically inside a `cohort { ... }` block in the same function
   body, at any nesting depth and through any number of closures;
2. the enclosing function is `main`, including an entry file's top-level
   statements, which are a synthesized `main`.

Anything else is `GT0086`. Without the rule the attachment is dynamic
state: a function that spawns and opens no cohort of its own hands its
children to whatever cohort its caller happens to be inside, and to the
root cohort - whose extent is the process - when the program has none.
Neither side of the call says so, since the callee's signature does not
mention spawning and the caller cannot see what it took on. `main` is
exempt because the root cohort's extent IS main's extent, so a child
started there does not outlive the scope that owns it.

A method in an `impl` block is a function for this purpose, including one
named `main`. There is no escape hatch and no suppression attribute: a
helper that spawns workers and hands the handles back for its caller to
join is the shape the rule refuses, and the fix is to move the spawns into
the caller's cohort and have the helper take or answer a closure.

`spawn(f, reason: "..")` labels the goroutine. The label is text a report
prints: the cohort's enumeration and drain reports name a labelled child by
it in place of the bare spawn index, so what is still running reads as the
task the program meant rather than the slot it took.

A closure body runs on the child, so an operand that must be read where
the spawn is written is bound first:

```
let snapshot = xs[0]
spawn(|| worker(snapshot))
```

```
let h = spawn(|| compute())
match h.join() {
    Ok(v)  => use(v),
    Err(e) => report(e),
}
```

#### `select`

```
SelectExpr = "select" "{" SelectArm { "," SelectArm } [ "," ] "}"
SelectArm  = RecvPattern "=" RecvExpr "=>" ( Expr | Block )
           | SendExpr            "=>" ( Expr | Block )
           | "default"           "=>" ( Expr | Block )
RecvExpr   = Expr ".recv()"
SendExpr   = Expr ".send(" Expr ")"
```

`select` is contextual (§2.4): only the word directly before `{` opens
the expression, so a method or binding may still be called `select`.

`select` chooses exactly one of its communication operations to proceed,
pseudo-randomly among those ready. If none is ready and no `default`
arm exists, the goroutine blocks. Matches Go's select semantics.

Example (from examples.md):

```
select {
  Some(msg) = rx_msgs.recv() => println("message: {}", msg),
  Some(err) = rx_errs.recv() => println("error: {}", err),
}
```

The pattern on the left (`Some(msg)`) matches the `Option` returned by
`.recv()` (see §8.3).

### 4.5 The `?` operator

```
TryExpr = Expr "?"
```

If applied to `Result<T, E>`, it evaluates to `T` on `Ok`, or returns
`Err(From::from(e))` from the enclosing function on `Err`. If applied
to `Option<T>`, evaluates to `T` on `Some`, or returns `None` on `None`.
The enclosing function's return type must be `Result<_, E2>` (where
`E: Into<E2>`) or `Option<_>` respectively.

The HIR desugar tracks the enclosing function's declared return
type so the cross-type conversion is automatic. When the inner
expression's `Err` type differs from the enclosing function's
`Err` type the desugar inserts a call to `errors::Error::from`
(or any user-supplied `Into<E2>` impl when the typechecker
recognises one) on the propagated value. Result and Option are
disambiguated by inspecting the inner type's ADT name; ambiguity
falls back to the Result desugar. See
`feature-testing-examples/try_option_propagation.gos` and
`feature-testing-examples/try_err_conversion.gos` for end-to-end
coverage across all three tiers.

### 4.6 Pipe expression (F#-style forward pipe)

```
PipeExpr = Expr "|>" Expr
```

The forward-pipe operator `|>` composes **free functions**, which have no
receiver to chain from. The operator is **left-associative** and has very
low precedence (just above assignment), so `a |> f |> g` parses as
`(a |> f) |> g` and means `g(f(a))`.

A step either takes the piped value as its only argument, or is a closure
whose parameter is the slot the value fills. No argument order is
assumed, so a step reads the same whatever the callee's parameters are -
a stdlib function, one this program declares, or a method on an external
receiver.

Lowering rules:

1. `x |> path` where `path` resolves to a callable of arity 1:
   → `path(x)`.
2. `x |> path()` and `x |> recv.method()`, with no written arguments:
   → `path(x)` and `recv.method(x)`.
3. `x |> closure_expr` where `closure_expr` evaluates to a callable:
   → `closure_expr(x)` (arity must be 1). A closure written inline is the
   ordinary spelling of a step that fills a particular slot:
   `x |> |v| path(a1, ..., v, ..., an)` is
   `path(a1, ..., x, ..., an)`, and the same holds for
   `x |> |v| recv.method(a1, ..., v, ..., an)` and for a turbofish call
   `x |> |v| path::<T1, ..., Tk>(a1, ..., v, ..., an)`.
4. The parameter may sit anywhere the closure body reaches, so
   `x |> |v| f(a, v).method()` is `f(a, x).method()`.

A closure written directly as a step is lowered to the block
`{ let v = x; body }` rather than a closure the pipe invokes, so the step
carries no closure allocation and no capture boundary. A body whose control
flow leaves the closure - a `return`, a `?`, a `break` or `continue`
targeting an outer loop - keeps the closure it was written against, since
those target the closure rather than the enclosing function.

A step that writes its own arguments and is not a closure reports
`GP0041`: the slot the value fills would otherwise have to be assumed,
and the signatures where that assumption is wrong are frequently
homogeneous enough that type checking cannot detect it. A formatting
macro written as a step reports `GP0025` for the same reason.

**Retired form.** `$` spelled the slot in earlier releases and is no
longer part of the language. Any `$` reports `GP0027`: in a step
(`x |> f(a, $)` is `x |> |v| f(a, v)`), as a receiver (`x |> $.trim` is
`x.trim()`, since a method already chains and a method chain is an
ordinary operand that may feed a pipe step), or as a callback argument
(`xs.map($.abs)` is `xs.map(|v| v.abs())` or `xs.map(math::abs)`).

**Std functions in value position.** A stdlib free function named where
a value is expected is rewritten into the closure that calls it, using
the parameter count its signature declares: `xs.map(math::abs)` is
`xs.map(|v| math::abs(v))`. Every tier therefore lowers the same
closure. A function with no fixed parameter list (the formatting
family, `panic::panic`) has no such closure and is reported as
`GT0015`.

If the right operand is not a call form matching one of the above, the
compiler emits `E0601: right-hand side of '|>' must be a callable`.

Type-checking rule: the type of the piped value must unify with the type
of the parameter it fills in the right-hand callable. Method lookup,
trait resolution, auto-deref, and the `?` operator all apply to the
desugared call exactly as they would to a hand-written call.

Examples:

```
// The slot is named, so a step reads the same for any callee.
text |> |v| strings::shell_quote(v)
name |> |v| format("hello {}", v) |> println

// A bare callable needs no closure.
3 |> double |> negate
```

A sequence transformation is a method chain, not a pipe: methods chain
on their own, and `|>` is for free functions.

```
let total = (1..=100).filter(|n| n % 2 == 0).map(|n| n * n).sum()
```

**Argument-order convention.** Every stdlib free function takes the
value it transforms as its **first** positional parameter, so a free call
reads in the order a method would: `strings::shell_split(line)`,
`hash::crc32::checksum(bytes)`. A call written with the
data in the trailing slot reports `GR0021` and still means what it did,
so the rest of the body is diagnosed on its own terms.

Interaction with `?`:

```
read_file(path)? |> parse_json::<Config>()?
```

Here `?` binds tighter than `|>` (§4.7 precedence), so this parses as
`(read_file(path)?) |> (parse_json::<Config>()?)` - the inner `?`
unwraps the `Result<String, _>`, pipes the `String` into
`parse_json`, and the outer `?` unwraps that result.

### 4.7 Operators and precedence

From highest to lowest:

| Level | Operators | Associativity |
|---|---|---|
| 1 | `::` path | left |
| 2 | `.` method/field, `[]`, `()`, `?`, postfix | left |
| 3 | unary `-`, `!`, `&`, `&mut`, `*` (deref) | right |
| 4 | `as` / `as%` cast | left |
| 5 | `*`, `/`, `%`, `*%` | left |
| 6 | `+`, `-`, `+%`, `-%` | left |
| 7 | `<<`, `>>`, `<<%`, `>>%` | left |
| 8 | `&` bitand | left |
| 9 | `^` bitxor | left |
| 10 | `\|` bitor | left |
| 11 | `==` `!=` `<` `<=` `>` `>=` | none (non-associative) |
| 12 | `&&` | left |
| 13 | `\|\|` | left |
| 14 | `..` `..=` range | none |
| 15 | `\|>` pipe | left |
| 16 | `=`, `+=`, `-=`, etc. (statement-only) | right |

**Operator impls.** On a user type, `a + b` calls the `add` method of an
`impl Add` for the left operand's type, and likewise `Sub`, `Mul`, `Div`,
`Rem`, `BitAnd`, `BitOr`, `BitXor`, `Shl`, `Shr`, and the unary `Neg` and
`Not`; `a += b` writes back what the same method answers. The right operand
is the method's argument and is checked against its parameter. A type takes
one impl of an operator per right-hand type: `impl Mul for V2` answers
`v * w`, and `impl Mul<f64> for V2` answers `v * 2.0`, the right operand's type
choosing between them. An impl may write `type Output = T`, which must name
the type its method returns.

`value[i]` on a user type calls the `index` method of its `impl Index`
(`IndexMut` is the same contract under another name), and answers what the
method returns. The answer is a value, not a place, so `value[i] = v` on such
a type is GT0131: write the field `index` reads from, or give the type a
method that sets an element. Likewise a field or element of a call's result
(`make().x = 1`) is a temporary and cannot be assigned (GT0078);
`m.or_insert(k, d).field = v` is the one call that names a place, the map's
entry.

```gossamer
struct V2 { x: f64, y: f64 }

impl Mul<f64> for V2 {
    type Output = V2
    fn mul(self, k: f64) -> V2 { V2 { x: self.x * k, y: self.y * k } }
}
```

---

## 5. Patterns

```
Pattern = LiteralPattern
        | IdentPattern                      // binding
        | "_"                                // wildcard
        | "(" Pattern { "," Pattern } ")"   // tuple
        | Path ( "(" PatternList ")" | "{" FieldPatternList "}" )  // struct/enum
        | Pattern "|" Pattern                // or-pattern
        | Literal ".." Literal               // range, exclusive
        | Literal "..=" Literal              // range, inclusive
        | ".." Literal                       // open-start, exclusive
        | "..=" Literal                      // open-start, inclusive
        | Literal ".."                       // open-end, exclusive
        | "&" [ "mut" ] Pattern              // reference pattern
        | "mut" IdentPattern                 // mutable binding
        | ".." Pattern?                      // rest pattern
```

An open-ended range covers up to the type's maximum (inclusive). An
inclusive marker requires an upper bound, so bare `..=` and `lo..=` are
parse errors. Range patterns count toward exhaustiveness by the values
they cover (see `match` in §4.4).

A pattern that is a single name means what the name resolves to, as in
Rust, whatever its case. A name that resolves to a unit variant, a unit or
tuple struct, or a `const` matches that value: `Red =>`, `None =>`, and
`LIMIT =>` compare, and so do `red =>` and `limit =>` when a variant `red`
or a const `limit` is in scope. Any other name binds a fresh local, so
`let Width = 3` and `fn area(W: i64)` bind. `mut name` and `name @ p`
always bind. A `match` arm whose name resolves to nothing but is one or two
edits from a variant's name is `GR0022`, since as a binding it would match
every value; the naming lints (`gos lint`, `GL0057`-`GL0059`) report a
binding, const, or variant whose case departs from Rust's conventions.

A `let` binding (§4.1), a `for` binding, a function or closure parameter,
and a `let` clause in an `if` / `while` condition (§4.4) require an
irrefutable pattern (or an `else` branch that diverges, for
`let ... else`). A const, and a variant of an enum that declares another,
may fail to match, so `let Some(x) = opt`, `fn f(Shape::Circle(r): Shape)`,
and `let LIMIT = 5` are `GT0047`; a variant of a single-variant enum, a
struct, and a tuple are irrefutable. Struct, nested-struct, variant, and
or-pattern destructuring in irrefutable position bind identically across
all tiers.

`&p` and `&mut p` are reference patterns. They require a shared or mutable
reference respectively, remove that reference layer, and then match `p`
against a value copy of the referent. This rule applies at the top level and
inside tuples, structs, variants, slices, or other patterns. `mut name` is a
binding modifier and is independent of `&mut p`.

Exhaustiveness is checked via matrix decomposition (the Maranget
algorithm, same as Rust).

---

## 6. Projects, modules, and source files

Gossamer cleanly separates two concepts that other languages often
conflate:

- **Module** - how code is *organized* into namespaces. No version, no
  owner, no network identity.
- **Project** - how code is *distributed* and *versioned*. Carries a
  stable domain-based identifier, a semver, and dependency
  declarations.

A project contains one module or many. A module never spans projects.

### 6.1 Source files

A source file is plain Gossamer; it does not declare a package, does
not declare its module, and contains no boilerplate header.

```
SourceFile = { UseDecl } { Item | Statement }
```

A file's module is determined by its location on disk (§6.3). Its
owning project is determined by the nearest enclosing `project.toml`
walked upward from the file (§6.4).

Bare `Statement`s at file scope are accepted only in the entry file,
where they form the body of an implicit `fn main` (§6.10).

### 6.2 Paths

Two path separators, each with one meaning:

- `::` separates **module/name** components:
  `math::vector::Vec3`.
- `.` accesses a **field or method** on a value: `v.x`, `s.len()`.

There is no third separator. Project identifiers, despite containing
`.` and `/` characters, are always written as string literals in `use`
declarations (§6.6).

### 6.3 Modules (code organization)

Modules follow the files under `src/`. Given a project layout:

```
my-project/
  project.toml
  src/
    main.gos
    math.gos
    net/
      mod.gos
      http.gos
      tcp.gos
```

- The entry file (`src/main.gos`, or `src/lib.gos` for a library) is the
  project's root module.
- A package may declare programs beside its library, each in a `[[bin]]`
  table: `name`, and `path`, which defaults to `src/bin/<name>.gos`. Each
  program is a root of its own: it reaches the package's library by the
  library's name (`use kit`), and the other sources of its directory are its
  modules, except another program's entry. `gos build` builds every program
  into `target/{debug,release}/<name>`, `gos run --bin <name>` runs one (a
  package with one program needs no flag), and `gos check` and `gos test`
  cover each.
- Every other `.gos` file directly in `src/` is a module of its own,
  named after the file: `src/math.gos` is `math`. Its items are reached
  from the root and from other files through a path or a `use`, never by
  bare name.
- A subdirectory of `src/` that holds a `mod.gos` is a module named after
  the directory. `mod.gos` holds that module's own items, and every other
  `.gos` file in the directory is a module nested in it:
  `src/net/http.gos` is `net::http`. Subdirectories nest the same way. A
  directory without a `mod.gos` is not a module, and its files are not
  part of the package.
- A file whose name begins with `_` or ends in `_test`, or is not an
  identifier, is not a module.

Explicit inline modules are supported for cases where directory
splitting is overkill:

```
mod vector {
    struct Vec3 { x: f64, y: f64, z: f64 }
}
```

Items within the same module reference each other by bare name. Items
in a sibling or nested module use a path: `net::http::get`, or are
brought into scope with a `use` (§6.6). A module's items are never in
scope on their own; naming one without a path or import is `GR0011`. A
module name is not a value, so a module and one of its items may share a
name and a bare call still reports `GR0011` naming the import.

A module nested inside another is a **module descendant**:
`net::http` is a descendant of `net`. Descendancy runs one way and
is what §6.3a's default visibility is written against.

### 6.3a Visibility

Three visibilities, declared per item:

| Annotation | Reachable from |
|---|---|
| none | the declaring module and its descendants |
| `pub(package)` | every module of the declaring package |
| `pub` | anything that depends on the package |

Visibility flows inward: a descendant reaches its ancestors' private
items, and an ancestor does not reach its descendants'. A `pub` item
inside a private module stays unreachable from outside that module, and
the module is what the diagnostic names.

Every named item carries a visibility - `fn`, `struct`, `enum`, `trait`,
`const`, `static`, `type`, and `mod`. So do **methods**, declared inside
the `impl` block, and **struct fields**, declared on the field. A `pub`
type may keep private methods (`GT0063`) and private fields (`GT0065`);
the type is API while its representation need not be. A struct with a
private field cannot be constructed from outside the module that
declares it, because naming the field in a literal is a reference to it.

A reference to an item the current module may not reach is `GR0008`.
Importing does not widen anything: a `use` is a spelling convenience,
and visibility is decided by where the name is used, not by where the
`use` was written.

Rust's other restriction forms are rejected with `GP0038`:
`pub(crate)`, `pub(super)`, and `pub(in path)` all name `pub(package)`
instead. There is one restricted spelling, not four.

### 6.4 Projects (unit of distribution)

A **project** is defined by a `project.toml` manifest at its root. It
is the unit of distribution, versioning, and dependency declaration.

```toml
[project]
id      = "example.com/math"
version = "0.3.1"
authors = ["Jane Doe <jane@example.com>"]
license = "Apache-2.0"

[dependencies]
"example.org/linalg"   = "1.2"
"example.com/logging"  = { git = "https://git.example.com/logging.git", tag = "v0.8.0" }
"example.net/internal" = { path = "../internal" }

[registries]
"example.org" = "https://registry.example.org/v1"

# First-fetch trust roots for registry publishers. The key is the
# publisher's 32-byte Ed25519 public key in lowercase hexadecimal.
[trusted-publishers]
"example.org/linalg" = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
```

Required fields:

- `project.id` - the project identifier (see §6.5).
- `project.version` - SemVer 2.0.0 `MAJOR.MINOR.PATCH`, with optional
  `-PRERELEASE` and `+BUILD` suffixes.

Every other key is optional.

Optional keys include `project.output` (binary name override),
`project.entry` (path to the entry source, relative to the manifest
directory), which overrides convention-based entry resolution,
`project.ffi` (a boolean, default `true`), which with `false` refuses
native code reached through `unsafe extern` declarations (§12), and
`project.windows-subsystem` (`console`, the default, or `windows`), the
subsystem a Windows executable of the project declares (§11.2), and
`project.frame-pointers` (a boolean, default `false`), which with `true`
links the project's native programs against a runtime built with frame
pointers, as `gos build --frame-pointers` does, so `std::pprof` CPU and heap
profiles follow stacks through runtime code.

`[lib] kind = ["staticlib", "cdylib"]` builds the project as a C library
(§12.1), and `[native]` lists C sources the package compiles (§12.2).

Features select code at build time:

```toml
[features]
default = ["tls"]
tls = []
fast = ["simd-kernels/avx", "dep:simd-kernels"]

[dependencies]
"example.com/simd-kernels" = { path = "../kernels", optional = true }
"example.com/codec" = { version = "^1.0.0", features = ["zstd"], default-features = false }
```

Each entry under `[features]` names the features it turns on: another of
the project's own, `dep:<dependency>` for an optional dependency, or
`<dependency>/<feature>` for a dependency's feature, a dependency named by
its id or its module name. `<crate>/<feature>`, where `<crate>` is one of
the package's own `[rust-bindings]` and no dependency, turns on that Cargo
feature of the binding, beside the `features` its entry lists. `default` lists the features on unless
`--no-default-features` is given, and `--features a,b` turns more on; an
unknown feature is an error. Features are additive across the graph: a
dependency builds with every feature any dependent asks of it. An optional
dependency is part of the build only while a feature names it.

`#[cfg(feature = "name")]` on an item or a `use` is settled for each
package by that package's own features, so a dependency's `feature =
"tls"` reads the dependency's `tls`, not the project's. A `[native]` table
with `feature = "name"` compiles its sources only while that feature is
on.

### 6.5 Project identifiers

A project identifier is a stable, location-independent string of the
form:

```
ProjectId = DomainSegment { "/" PathSegment }
DomainSegment = Label { "." Label }        // must contain at least one "."
Label         = [a-z][a-z0-9-]*
PathSegment   = [a-z0-9][a-z0-9-_]*
```

Examples: `example.com/math`, `acme.dev/tools/codegen`,
`fooware.io/json`.

Properties:

- The identifier is **not** a URL. It names no server, no repository
  service, and no protocol. Resolution to a physical source is the
  toolchain's job.
- It is not tied to any hosting provider. `github.com/...` as an
  identifier is discouraged because it couples identity to a service;
  use a domain you control.
- Ownership is social, not technical. No global authority enforces who
  may publish under a prefix - disputes are resolved by consumers
  choosing which dependency to declare.
- Short identifiers (single-segment: `math`, `fmt`) are **reserved for
  the standard library**.

### 6.6 `use` declarations

```
UseDecl    = "use" ( UseEntry | UseGroup )
UseGroup   = "{" [ ( UseEntry | UseGroup ) { ( "," | LineBreak ) ( UseEntry | UseGroup ) } ] "}"
UseEntry   = UseTarget [ "as" Ident ] [ "{" UseList "}" | "::" "*" ]
UseTarget  = ProjectUse | ModulePath
ProjectUse = StringLit [ "::" ModulePath ]
ModulePath = Ident { "::" Ident }
UseList    = Ident [ "as" Ident ] { "," Ident [ "as" Ident ] } [ "," ]
```

A `use` target is either a string-literal project reference or an
identifier-based module path within the current project. A file's `use`
declarations come before its first item; a `use` after an item is GP0001.

```
// Bring another project into scope. Bound name defaults to the last
// segment of the project id.
use "example.com/math"                        // binds `math`
use "example.com/math" as m                   // binds `m`

// Reach into a specific module of another project.
use "example.com/math"::vector                // binds `vector`
use "example.com/math"::vector::{Vec3, Vec4}

// Same-project paths use ordinary module syntax - no string.
use vector::{Vec3, Vec4}
use net::http::Server

// Standard library uses a reserved single-segment identifier and needs
// no string literal.
use std::io
use std::sync::atomic::{AtomicU64, Ordering}
use std::fmt

// `self` in a list names the path itself: this binds `sync` and `channel`.
use std::sync::{self, channel}

// A group imports several paths in one declaration, as Rust's root
// `use { .. }` does; each entry means what it would on a line of its own.
use {bench::Bench, config::Config, std::{fs, strings}}
```

Standard library modules require an explicit `use`. Writing a qualified
path such as `fs::read(path)` without first importing `std::fs` is an
unresolved-name error. The prelude remains available without imports.
Importing a module binds its final segment, or its requested alias, but
does not import sibling modules or all module members as bare names.

The string-literal form is mandatory for any project whose identifier
contains `.` or `/`, which is every real-world external dependency.
Identifier-only paths never escape the current project.

A dependency requires its `use` on the same terms as the standard
library. Writing `math::add(1, 2)` without first importing
`"example.com/math"` is an error, even though the tool has already
resolved the package: the import is what records which package a
`math::` path comes from. Modules of the current project keep the weaker
rule - a full path such as `util::add(..)` names a sibling module
without an import, because the file layout already shows where it lives.

A `use` may name an enum's variants: `use shapes::Kind::Round`,
`use shapes::Kind::{Round, Square}`, or every variant with
`use shapes::Kind::*`. Each binds the variant's name (or its `as` alias)
in the module the `use` is written in, where it names that variant even
when another enum declares a variant of the same name. `::*` imports an
enum's variants only; a glob of a module is `GR0024`, and its items are
imported by name.

There is no side-effect-only `use`. A project's initialisation is
explicit through an optional `fn init()` per module, run in
dependency-topological order at program start.

### 6.7 Dependency resolution (tool-driven)

Dependency resolution is the job of the `gos` tool (§16). The compiler
itself never fetches code; it reads a resolved source tree the tool
prepared. The tool resolves each entry in `[dependencies]` by source
kind:

- **Registry**: the dependency's project-id prefix is matched against
  the `[registries]` table. A registry is a plain HTTP endpoint
  exposing signed tarballs. No central registry exists or is required;
  `[registries]` may be empty. Multiple registries coexist without
  conflict because each serves distinct domain prefixes.
- **Git**: `{ git = "...", tag = "..." | branch = "..." | rev = "..." }`.
  The tool clones the repository, expects a `project.toml` at its
  root, and verifies that the manifest's `project.id` matches the
  dependency entry's key.
- **Local path**: `{ path = "../other" }`. For developing related
  projects side by side; forbidden in published manifests.
- **URL tarball**: `{ url = "https://...", sha256 = "..." }`. Plain
  fetch of an archive with a required checksum.

A dependency's source is reached under a module name derived from the final
segment of its id, with each `-` replaced by `_`, so
`github.com/owner/pgsql-gos` is written `pgsql_gos`. Two dependencies whose
ids share that segment would reach source under one name; `module = "..."` in
the entry names one of them explicitly:

```toml
[dependencies]
"github.com/ownera/pgsql-gos" = { path = "../first", module = "pg_a" }
"github.com/ownerb/pgsql-gos" = { path = "../second" }
```

Either spelling reaches the package: the module name, or the package id
through `use "github.com/ownera/pgsql-gos" as ..`.

### 6.8 Reproducibility

On first resolution the tool writes `project.lock` recording, for
every transitive dependency:

- The resolved project identifier and version.
- The concrete source (git SHA, registry version, URL) it came from.
- A sha256 checksum of the source tree as fetched.

A checked-in lockfile yields byte-identical builds across machines.
For registry dependencies it also records the publisher key. A new registry
publisher must be authorized by a matching `[trusted-publishers]` entry in the
root manifest; a mutable registry index is not a trust root. On later fetches,
the lockfile key is authoritative and a different advertised key is rejected.

### 6.9 Decentralisation

The design assumes and protects decentralised distribution:

- No single registry is required. Offline and air-gapped builds work
  via path dependencies and a `[replace]` table.
- Registries are optional and federated by DNS prefix.
- Direct git and URL dependencies remain first-class; a project can
  live forever without ever being published to a registry.
- Identifiers carry no global authority. If two projects claim the
  same identifier, consumers pick the right one by declaring the
  source explicitly.

### 6.10 Entry point

An executable program's entry is `fn main`, returning either `()` or
`Result<(), E>`; any other return type is `GT0156`. A returned `Err` exits 1
and anything else exits 0; `process::exit(n)` sets any other status.

The entry file may omit the `fn main` wrapper and instead contain bare
statements at file scope: the entry file is then **implicitly wrapped in
`fn main()`**. The compiler collects the file's top-level statements, in
source order, as the body of a synthesized `fn main`; functions, structs,
and other items declared alongside them are hoisted to file scope as usual.
If any statement uses the `?` operator, the synthesized signature is
`fn main() -> Result<(), errors::Error>`; otherwise it returns `()`. Set a
process exit code explicitly with `std::process::exit(n)`.

A file may use exactly one entry form. Mixing bare top-level statements with
an explicit `fn main` is an error. Top-level statements are accepted only at
the entry file's top level, never inside a `mod { }` body.

The entry file is `src/main.gos` by convention, or whatever `[project] entry`
names (§6.4); a file passed directly to `gos` / `gos build` is the entry.

### 6.11 Rationale

Separating modules from projects matters because conflating them
(Go's "package == import unit == distribution unit") means every
rename, split, or move becomes a breaking change visible to every
caller. Domain-based identifiers matter because they give stable names
that survive hosting changes. A tool-driven resolver matters because
network fetching, checksums, and lockfiles are operational concerns
that do not belong in the language grammar. Decentralisation matters
because pinning a language to a single registry service hands control
of the ecosystem to whoever runs it.

---

## 7. Memory model

### 7.1 Allocation

All heap-allocated values are managed automatically by the runtime.
Values that do not escape their defining function may be
stack-allocated (escape analysis). The escape rules are:

1. Any value whose address is taken (`&x`) and passed across a call
   boundary escapes.
2. Any value assigned to a field of a heap-allocated struct escapes.
3. Any value sent on a channel escapes.
4. Any value captured by a closure that is stored or passed beyond the
   creating scope escapes.

### 7.2 Automatic memory management

Memory management is deterministic reference counting for recursive enums
and runtime containers, drop-pass reclamation for value aggregates,
weak references, an on-demand cycle collector
(`runtime::collect_cycles()`), and `arena { }` regions. Cycle collection is
Experimental: the compiled runtime collects thread-local RC graphs, while the
bytecode VM collects only cycles of values of types with `impl Drop`, so the
memory any other cycle holds differs by tier. No program observes the difference through a `Weak<T>`:
see the weak-reference rule below.
There is no tracing collector: no pacer, no write barrier, and no GC
pause.

Memory is reclaimed deterministically, without a tracing collector:

- **Enum layout.** A non-recursive enum is a value aggregate: its
  discriminant and its variants' fields, which share storage across
  variants, are stored inline, and so is an `Option` or `Result` over
  it. An enum that contains itself, directly or through other types,
  keeps one heap node per value.
- **Reference counting.** Recursive heap enums and runtime
  containers carry an intrusive header (`[RcHeader | payload]`).
  Codegen emits balanced retain/release pairs; when the strong
  count reaches zero the value's reference-counted children are
  released iteratively and the payload is freed. Semantics match
  the interpreter tier's shared-ownership model.
- **Weak references.** A weak reference does not contribute to the
  strong count; upgrading after the payload is destroyed yields
  `None` (Swift-ARC model). `x.downgrade()` pins its referent until the
  function that took the weak returns (an inner block's end or a later
  assignment to `x` does not release it), and storing an aggregate stores a
  copy, so no
  weak reference observes a member of a reference cycle: `upgrade()`
  answers the same on every tier, whenever and whether cycles are
  collected.
- **Cycle collection.** On the compiled tiers, thread-local reference cycles
  are reclaimed on demand by `runtime::collect_cycles()` (Bacon-Rajan trial
  deletion). Values shared across goroutines are excluded from this pass and
  their cycles must be broken with `Weak<T>`. The bytecode VM reclaims only
  cycles of values of types with `impl Drop`, and drops them as the compiled
  tiers do. This entire collection surface is
  Experimental; no background collector runs. A closure's captures are not
  traced by it either, so a closure stored in a value it captures is never
  freed on any tier: capture that value weakly (`[weak o] || ..`, §3.5).
- **Out of memory.** A buffer larger than the machine can back - physical
  memory plus swap on Linux, the commit limit on Windows - panics with
  `out of memory: cannot allocate N bytes` where it is asked for
  (`#[x; n]`, `Vec::with_capacity(n)`, `s.repeat(n)`, a growing `push`),
  on every tier, rather than being mapped lazily and killed once filled.
- **Value aggregates.** Structs, tuples, and arrays are
  heap-allocated at construction and freed by the compile-time drop
  pass at scope exit. An aggregate that escapes the drop pass's
  analysis (e.g. stored through an opaque chain) is leaked until
  process exit rather than unsoundly collected.
- **Arenas.** `arena { }` bump-allocates everything constructed
  inside the block and frees it wholesale at every exit path
  (§4.4). Nothing allocated inside may be referenced after the
  block.

Safe points, pacers, and collection-triggered pauses do not exist;
allocation cost is a pointer bump (arena) or one `malloc`/refcount
(heap values).

### 7.3 Zero values

Every type has a zero value:

- Numeric: `0`.
- `bool`: `false`.
- `char`: `'\0'`.
- `String`: empty string.
- `Vec<T>`, `Map<K, V>`, channel endpoints: `Empty`/`None`-like
  empty containers, not `None`.
- `Option<T>`: `None`.
- Enums: the first-declared variant, if it has no payload; otherwise
  the zero value for a type with no natural zero is a compile error if
  observable (types with no zero-default must be initialized).
- Structs: each field at its zero value.
- `fn` / closure types: **no zero value**. A field or variable of
  function type must be explicitly initialized. (Unlike Go's nil fn.)

### 7.4 Ordering and atomics

Gossamer adopts data-race-free sequential consistency (DRF-SC) and the
following implemented happens-before edges:

- Channel operations establish happens-before relationships.
- Mutex lock/unlock establish happens-before relationships.
- WaitGroup completion happens before a successful wait returns.
- `sync::Once::call` publishes its completed body to every caller that
  returns from the same `Once`.
- Sequentially consistent atomic operations publish and acquire a
  happens-before edge; explicit release stores pair with acquire loads.

Relaxed atomic operations provide atomicity only and deliberately create no
happens-before edge. Additional ordering modes must not be treated as Stable
until their operation-level contract and detector support are registered.

A runtime data-race detector ships behind `gos test --race`. When it
is enabled, the LLVM AOT codegen instruments heap loads and stores with
`gos_rt_race_access` calls and the runtime (`gossamer-runtime::race`)
maintains a per-goroutine vector-clock happens-before model, recording
synchronisation edges at channel handoff, mutex unlock, WaitGroup completion,
`Once::call`, and the supported atomic acquire/release operations. Any
access pair left unordered by a happens-before edge is
reported and fails the test run. It is a testing instrument rather than
an always-on runtime guard, and it sees the compiled-tier accesses the
codegen instruments.

### 7.5 References and aliasing (write-through references, lexical checks)

Gossamer has no ownership transfer, `move` keyword, explicit lifetime
annotations, or non-lexical lifetime inference. It uses implicit lexical
lifetimes instead: references are non-owning views and cannot escape the call
or block that proves their source remains live.

The checker enforces the full named-root rule for `&mut`, the one
reference form. A `&mut` view is exclusive: while it is active the source
cannot be read, mutated, or referenced again, and the view itself is the
permitted access path. A reference ends only at its lexical scope
boundary.

References cannot be stored in aggregates or containers, returned from user
functions, captured by closures, sent through channels, or spawned.
Inferred container and channel element types are checked after inference so an
omitted annotation cannot bypass the rule. A direct call-scoped borrow remains
valid, including array-to-slice and Vec-to-slice coercion.

#### 7.5.1 What this means in practice

- Use `&mut` to signal "I write through this." A value that is only read
  is passed as itself; there is no shared `&` (`GP0055`).
- Calls never infer mutable access from a parameter type. Pass a writable
  place as `&mut place`. A value already typed as `&mut T` can be forwarded
  directly to another `&mut T` parameter.
- `let reference = &mut value` permits writing through `reference` without
  making the reference binding itself mutable.
- References alias their source place on every tier. For example,
  `let mut xs = [1, 2]; let r = &mut xs; r[0] = 0` leaves both `xs` and
  `r` observing `[0, 2]`; it never creates a copy-on-write side value.
- An immutable binding cannot be the source of `&mut`. Otherwise `let x =
  value; let r = &mut x` would provide a write path to the value that `let
  x` declares immutable.
- `&mut Vec<T>` / `&mut [T]` parameters do carry write-through to the
  caller (§3.4), so the marker is load-bearing for that data flow. The
  scope-local exclusivity rules apply to these references too.
- A call to a `&mut self` method holds the one write path to its receiver.
  A `&mut` argument may not name the receiver or a field of it (`GT0043`),
  and a by-value argument that reads the receiver is read before the call
  writes it.
- Returning or storing a reference is rejected. Use an owned return value or
  keep the view at a direct call boundary.
- `spawn` and `Sender::send` reject reference payloads. Owned Vec values are
  cloned before publication so sender-side growth cannot invalidate receiver
  storage.

#### 7.5.2 What this deliberately omits

This design deliberately does *not* include:

- A lifetime borrow checker, region inference, or non-lexical borrows.
- Non-lexical last-use analysis. Views deliberately last to the closing brace.
- Explicit lifetime annotations (`'a`, `'static`, `for<'a>`). Lifetime
  syntax in a generic parameter list is parsed and then ignored.
- `Send`/`Sync` marker traits. References never cross concurrency boundaries;
  runtime synchronization handles have their own explicit contracts.

This is a conservative lexical borrow checker, not Rust's lifetime system. It
enforces a smaller lexical language shape and rejects escape forms that would
require non-lexical lifetime inference or arbitrary alias reasoning.

---

### 7.6 Cleanup at the last reference

A cleanup that must run when a value is no longer used is written two ways:

- `runtime::Guard::new(f)` answers a guard that calls `f` once, when the last
  reference to the guard goes (Go's `runtime.AddCleanup`, Python's
  `weakref.finalize`, but at a defined point rather than at a collection).
- A struct with `impl Drop` (or `struct T: Drop { .. fn drop(&mut self) .. }`)
  is a shared handle, as a Swift class or a CPython object is: `let b = a`
  shares one value, a write through either name is seen through both, and
  `fn drop(&mut self)` runs exactly once, when the last reference goes.
  `clone()` of one is GT0146, and `impl Drop` on a generic type or an enum is
  GT0145 (hold a `runtime::Guard` field there instead).

The timing is defined at statement granularity, the same on every tier:

- A binding whose type holds a guard or a drop type, directly or through a
  `Vec`, a `Map`, an `Option`, a tuple, or a field, lives to the end of the
  block that binds it, as in Rust, and is released there on every exit
  (the end, `return`, `break`, `?`, a panic), last bound first. A match
  arm's bindings end with the arm, and a parameter with the call.
- A cleanup runs when the statement that released the last reference ends.
  A value such a statement discards (`let _ = e`, or `e;`) is released at
  the end of that statement, and so is a temporary scrutinee once its
  `match` ends. When one statement releases several values, their cleanups
  run newest first, as Rust drops a statement's temporaries:
  `f(Res { id: 3 }, Res { id: 9 })` drops 9, then 3.
- A panic in a cleanup or in `drop` ends the program with its report
  (exit 101), and `process::exit` in one ends the process with its code.
  Values that only a reference cycle of their own holds run `drop` when
  `runtime::collect_cycles()` reclaims the cycle, on every tier: each in the
  order the values were made, before the statement that collects ends, and
  each `drop` still reads every field, other members of the cycle included.
  A value still alive when the process ends does not run `drop`.

```gossamer
use std::fs

struct LockFile: Drop {
    path: String

    fn drop(&mut self) {
        let _ = fs::remove_file(self.path)
    }
}
```

## 8. Concurrency

### 8.1 Goroutines

A goroutine is a stackful coroutine scheduled cooperatively by the
runtime. It yields at channel, `select`, lock, and `sleep` operations, and a
watchdog asks a goroutine that holds its worker too long to yield at its next
safepoint. Compiled code has a safepoint at the head of the outermost loop of
each loop nest; a nest that is counted all the way down and calls none of the
program's functions runs to completion first. The bytecode VM polls every 1,024
loop back edges. `spawn(|| expr)` starts one. `main` and every goroutine run on a stack that
grows on demand to the stack limit: 1 GiB, Go's limit for a goroutine, or
half the memory the program may use (its control group's limit, else the
host's) where that is less. `main`'s stack is reserved address space, committed
a page at a time as frames reach it. A goroutine of a compiled program starts
on a short stack beside the others and continues on a stack like `main`'s when
a function that can recurse finds it running low, so a waiting goroutine holds
a page or two and recursion is bounded by the memory its frames take rather
than by a frame count; the bytecode VM's heap frames take the same limit. Past
it a recursion reports `GX0008`; a frame larger than a page probes each page
it spans, so it reaches the guard page rather than stepping over it. A function
that calls C or a Rust binding runs on the large stack. A finished goroutine's
stack returns to a shared pool with all but its top pages handed back to the
system. `GOSSAMER_GOROUTINE_STACK` gives every goroutine one stack of that many
bytes instead, clamped to a 32 KiB minimum.

**Argument discipline.** After `spawn(|| f(x))` returns, the caller may continue to
use `x`; Gossamer has no source-level ownership transfer. Every value a
spawned closure captures or passes crosses as a value of its own: scalars,
strings, `Vec`, `Map`, `Set`, and the other collections, and structs, enums,
tuples, and fixed arrays holding any of them, nested to any depth. Every
managed child reachable from the value is marked shared before the goroutine
is published, and the spawning code's later writes never reach it. Runtime
synchronization handles (`Sender`, `Receiver`, `MutexCell`, `Mutex`, ...) keep
their documented shared-handle semantics.

A spawned call may not capture or pass a `&mut T`. The tracked `&mut`
access markers are lexical write-intent markers (§7.5) and cannot be
carried across goroutine boundaries. Pass the underlying value (managed
reference, or `Copy`) instead.

A spawned closure's captures are snapshots (§3.5), so a container it
captures is the goroutine's own value and the spawning code's later writes
do not reach it. Goroutines share mutable state only through a handle the
program names: a channel, a `sync::MutexCell`, a `sync::Map`, or an atomic.
Memory reached through an `ffi::Ptr` can still race; detect such races at
runtime with `gos test --race` (§7.4).

The scheduler is an M:N work-stealing scheduler:

- **M** = OS thread. Threads start as goroutines call for them: one at
  start, and another when a goroutine is placed while every started thread
  already runs one, up to one per core by default (configurable via
  `GOSSAMER_MAX_PROCS` or `runtime::set_max_procs(n)`, up to four per core).
  An idle program's
  threads sleep until a wake or their next timer.
- **P** = processor (logical context, fixed count = max-procs).
- **G** = goroutine.

The network poller (epoll on Linux, kqueue on macOS/BSD, IOCP on
Windows) parks goroutines blocked on I/O without holding the
underlying OS thread. Same path covers `time::sleep` (timer wheel),
`channel.recv` / `channel.send` on a full or empty channel,
`sync::Mutex` contention, and `sync::WaitGroup::wait`. Scheduler-aware network
and selected HTTP/filesystem/process operations use a shared blocking pool.
The remaining direct filesystem and process paths are Experimental until the
builtin effect audit confirms that they cannot pin a scheduler worker.

### 8.2 Channels

```
let tx, rx = channel::<T>()             // unbuffered
let tx, rx = channel::<T>(16)           // buffered, capacity 16
```

The turbofish names the element type; without one, the first send or
receive that fixes it does. A use of a received value before that point is
typed once the element type is known.

Channel operations (non-`select`):

- `tx.send(v)` - blocks until a receiver is ready (unbuffered) or
  buffer has capacity.
- `tx.try_send(v) -> bool` - hands `v` over only if the channel can take it
  now, and answers whether it did.
- `rx.recv() -> Option<T>` - blocks until a sender sends a value or
  the channel is closed; returns `None` when the channel is closed and
  drained.
- `rx.try_recv() -> Option<T>` - non-blocking.
- `tx.close()` - marks the channel closed. Subsequent sends panic.
  Receives drain buffered values then return `None`.

Channels are many-to-many. Close only once.

**A send with no receiver left completes.** Every copy of a channel's
`Receiver` counts, and the moment the last one is released no send on the
channel can ever be taken. From then a `send` completes at once and drops
its value, a sender already waiting is released the same way, and
`try_send` answers `false`. Without this, a goroutine whose value nobody
will ever take would wait, and hold that value, for the life of the program:

```gossamer
for i in 0..rounds {
    let tx, rx = channel()
    spawn(|| tx.send(work(i)))
    spawn(|| tx.send(work(i + 1)))
    let first = rx.recv()
}   // `rx` goes here, so the slower worker's send completes
```

**The last sender going closes the channel.** Every copy of a channel's
`Sender` counts the same way, and releasing the last one closes the channel
as `tx.close()` does: a receive drains what was sent and then answers
`None`, so `while let Some(v) = rx.recv()` ends once every producer is done
with its sender.

A binding is released when its block ends, or after its last use, on every
tier; a spawned closure's captures are its own copies, so the spawning
binding is free after the `spawn`. A channel end kept in a collection or a
struct stays alive for as long as that value lives.

**Deadlock is reported, not waited on.** When a channel operation would
block and **no goroutine is left running**, the caller is the whole program:
a channel that can hand nothing over will never be able to, however long it
waits. The runtime reports it and stops the program:

```text
error: runtime error: error[GX0005]: panic: all goroutines are asleep - deadlock! (send can never complete)
```

The exit code is 101, matching a panic. A deadlock is a property of the whole
program rather than of the goroutine that notices it, so the report ends the
program even when a spawned goroutine is the one that detects it - unlike an
ordinary panic, which ends only its own goroutine (§8.1).

The check is deliberately one-sided: it reports only what it can establish
without racing a goroutine that is still free to act. A program whose
goroutines are all blocked *on each other* is not reported and waits, as it
did before - the last goroutine to park is itself running at the moment it
would check, so "no goroutine left running" is never true then. Ending a
working program over a state still being written would be far worse than
missing a case, so the rule stays on the side that cannot do that.

A pending handoff is never a deadlock either: an unbuffered send has the
sender waiting for its value to be taken and the receiver waiting for a value
to arrive, and that pair is progress. Nor is a goroutine waiting on a timer,
a socket, or a blocking call - each waits on something outside the goroutine
graph.

`Sender::send` gives the receiver a value of its own, of any type a spawned
closure may capture, and marks all its managed children shared. No ownership
transfer is implied: the sender keeps its binding, and its later writes to it,
through a method or a field, never reach the value the receiver reads.
Sending a `&mut T` on a channel is a compile error because a lexical view
cannot cross a goroutine boundary.

### 8.3 Select

Each arm of `select` is a communication operation. The `rx.recv()`
call returns `Option<T>`, so matching `Some(v)` / `None` handles the
closed-channel case:

```
select {
  Some(v) = ch.recv() => process(v),
  None    = ch.recv() => { break }       // channel closed
  default              => do_other(),
}
```

A receive arm is ready for the outcomes its pattern takes: `Some(p)` when
a value waits on the channel, `None` once the channel is closed and
drained, and a name or `_` for either, binding the whole `Option`. An arm
never takes a value it cannot bind, so `Some(v)` alone on a closed channel
is never ready, and `None` waits out any buffered values. The pattern inside
`Some` must accept every element (GT0047): test the value in the arm body.
Under a cancelled cohort every receive answers `None`, so the select resolves
through its first arm that takes `None`, or its `default`.

### 8.4 `defer` and goroutines

Deferred expressions are **block-scoped** (see §`defer`): each runs when
control leaves its enclosing `{ }` block, not when the whole function or
goroutine unwinds. The exit edges are the ones the compiler can see - falling
off the end of the block, `return`, `break`, `continue`, and `?` - and each
runs that block's pending defers in LIFO order. `defer` therefore costs
nothing a hand-written statement at each of those edges would not.

A **panic unwinds through the same defers**. It cannot be caught (§8.5), but
as it leaves each frame on its way to the goroutine's end, it runs the
deferred expressions pending there, innermost block first and each block's
last registered first: the order the normal exits use. A lock released in a
`defer` is released when its goroutine panics, and a file closed in one is
closed. A panic raised by a deferred expression while another unwinds does
not stop the remaining defers; the goroutine ends with the first panic, whose
report names the later one in a `note:` line, and `join()` delivers that
text. On the main goroutine the defers run before the report and the exit
with status 101, and the panic hook (`runtime::set_panic_hook`) runs after
them. A stack overflow (`GX0008`) in any goroutine and `process::exit` end the
program without unwinding, so they run no defers. Cohort accounting does not ride on `defer`:
the spawn wrapper's unwind backstop retires every cohort the goroutine still
had open, so a panicking child is still counted, still reported, and never
leaves its cohort undrained.

### 8.5 Recovering from a panic

There is no `recover`, and no user-callable `catch_unwind`. A panic
marks a violated invariant, and the failures a caller is meant to handle
travel as `Result` (§9).

What a program can do with a panic is contain it and observe it.
`spawn(f)` is the containment boundary: a panic ends that goroutine
alone, and `handle.join() -> Result<T, String>` delivers the message to
the joiner. That holds for every fault the goroutine raises, whether its
own code raises it or the runtime does on its behalf (an index out of
bounds, a missing map key, a callback a library runs), on every tier. A
fault the runtime raises for itself rather than for the program (memory
exhausted, a broken internal invariant) ends the program as a fault on
`main` does; a standard-library function that fails an internal check of
its own reports `GX0015` and never answers a value. `runtime::set_panic_hook`
observes one before it unwinds.

A contained panic runs every `defer` of the frames it leaves, on every
tier, and then gives back the values those frames held (their `String`s,
`Vec`s, and other counted values), as a normal return would. A server
that answers a panicking request and goes on keeps its memory bounded.

### 8.6 Two concurrency primitives

The language has exactly two concurrency concepts: `cohort { }` and
`spawn`. Every other concurrency shape is a library function over them, a
cohort header setting, or a runtime capability - never a new construct.

A construct is considered only after both of these fail:

1. It is writable with `cohort` + `spawn` today, in which case it belongs in
   the standard library.
2. It is missing a cohort configuration key or a runtime capability, in
   which case that is what gets added. A header setting is a value and costs
   no grammar.

`sync::shield(f)` and `sync::with_timeout(f, ms)` are what the first answer
looks like: both are ordinary functions written with `cohort` + `spawn` over
the `cancellable:` and `timeout:` settings, and neither adds a word to the
grammar. `shield` answers `f`'s own value from a region cancellation does not
reach; `with_timeout` answers `Ok(value)` when `f` finished inside the bound
and an `Err` naming the bound when it did not. The shielded and bounded
regions are still counted, still drained, and still named if they never
finish.

Ownership is fixed at the spawn: a goroutine belongs to the cohort that was
current when `spawn` ran, and nothing moves a running goroutine between
cohorts. Detachment, if it ever exists, is a header setting rather than a
second spawn form.

No cohort header enum shares a name with a stdlib module or type, so a
setting can never read as the module it is not: the isolation setting is
`isolation: Isolation::Shared` / `Isolation::Thread` rather than `context:`,
because `context::Context` is the cancellation type a cohort may one day
inherit.

### 8.7 `unsafe`

```
unsafe { ... }
unsafe fn raw_thing() { ... }
```

An `unsafe { ... }` block evaluates like an ordinary block expression. It
permits what the compiler cannot check: calling a function declared in an
`unsafe extern "C"` block (§12), and reading or writing foreign memory
(`ffi::read`, `ffi::write`, `ffi::View::new`, the `ffi::atomic_*`
operations), and reading or writing a `static mut` (§4.1a). The call site
states that its author vouches for it. A foreign call outside an `unsafe`
block is `GT0097`, and a `static mut` named outside one is `GT0132`.

`unsafe` is only a block. `unsafe fn`, `unsafe impl`, and `unsafe trait`
withhold nothing and are rejected with `GP0046`, whose rewrite drops the
word. `unsafe` never disables automatic memory management or affects
memory reclamation.

The purity analysis classifies an `unsafe` block as foreign: a callback
passed to a parallel adapter (§8.8) may not contain one, directly or
through a function it calls (`GT0090`), and compile-time evaluation runs
one only at `--comptime-io=full`.

---

### 8.8 Parallel collection adapters

`par_map`, `par_filter`, `par_reduce`, `par_sum`, `par_min`, and `par_max`
are methods on `Vec<T>`, `[T; N]`, `[T]`, and an integer range (§10.7). They
are library surface, not constructs: no grammar names them, and each answers
exactly what its sequential twin answers - `map`, `filter`, a fold, `sum`,
`min`, `max` - with elements in input order.

**Admissible callbacks.** An adapter runs its callback on several workers at
once, so the callback of `par_map`, `par_filter`, and `par_reduce` must be a
closure literal or a path naming a function, and must be pure: it performs no
I/O, reads no mutable static, starts no goroutine and synchronises with none,
writes no storage its caller can observe - no `&mut` parameter it was handed,
no static, and no binding it captured - and calls only pure functions. Purity
is computed over the whole call graph; mutating the callback's own locals is
pure. `par_min` and `par_max` run the element type's `cmp` on every worker, so
a user ordering obeys the same rule. A callback reached through a binding, or
one that is not pure, reports `GT0090` naming the call path to the effect.
Termination is not required: a callback that never returns hangs as the same
call would sequentially.

**Reduction order.** A reduction cuts `[0, len)` into leaves of a fixed width
and combines them in index order. The tree's shape is a function of the input
length alone, never of the worker count, so a reduction answers the same
value, to the bit, on every tier and at every worker count. `par_reduce(identity,
combine)` answers `identity` for an empty input and otherwise every element
combined in index order; `combine` must be associative and need not be
commutative. A `combine` that is not associative answers a result that is the
same on every run.

**In-place chunks.** `seq.par_chunks_mut(size, f)` on a writable `Vec<T>`,
`[T; N]`, `&mut [T]`, or window hands each `size`-element chunk of `seq`, the
last possibly shorter, to `f(index, chunk)` as a `&mut [T]` window, on several
workers at once, and answers `()`. The chunks are disjoint, so `f` may write
its own chunk: writes through its `&mut` parameters are admitted, and every
other effect is refused as for the other adapters. `f` may not capture `seq`
(GT0043). A `size` that is not positive panics.

**Failure.** When callbacks panic on several workers, the panic raised is the
one at the lowest element index, or the lowest chunk index. An adapter owns no goroutine and publishes
nothing: it is not a cohort child, has no handle, and has nothing to cancel.
Work that performs effects belongs in a `cohort { }` with `spawn` (§8.6).

## 9. Error handling

Errors are values of types implementing the `Error` trait. Because
there is no `dyn Trait` (§3.11), the cause chain is walked through the
concrete `errors::Error` accessors rather than a `&dyn Error`:

```
pub trait Error: Display + Debug {
  fn message(&self) -> String          // this error's own message
  fn cause(&self) -> Option<Error>     // next link in the chain, if any
}
```

Use `Result<T, E>` to signal failure; `?` to propagate. `panic` is for
unrecoverable conditions only (array out-of-bounds, unwrap on `None`,
divide by zero on integers, explicit `panic` in code).

No exceptions, no `throw`, no `try/catch` in user code (the `?`
operator handles control flow).

**`Result` is `#[must_use]` by default.** A `Result<T, E>` expression
whose value is discarded is a compile error (`GT0007`). Dropping an
error on the floor must be an intentional act.

A value is discarded when it is used as a statement, and equally when
it is the value of a construct whose own value is discarded: the tail
expression of a block, either branch of an `if`, any arm of a `match`,
and the body of a `for`, `while`, or `loop`. An else-less `if` is
typed `()` while its branch keeps the branch's own type, so
`if ready() { flush() }` discards `flush()`'s `Result` and is
reported at the call. An `else if` chain with no final `else` is
else-less in the same way: it is typed `()` and each branch keeps its
own type.

Two forms discard deliberately and are accepted:

- `let _ = expr` - acknowledges the value at the call site.
- `#[allow(unused_result)]` on an item, or `#![allow(unused_result)]`
  on a source file, covering everything inside it.

Consuming the value is not discarding it: `?`, a `match` on the
`Result`, binding it with `let`, and passing it to another call all
satisfy the rule.

**`#[must_use]` on user declarations.** A `fn`, `struct`, or `enum`
may carry `#[must_use]`. Discarding the return of such a function, or
a value of such a type, is `GT0064` under the same rules and the same
two escape forms. This is how a type other than `Result` - a guard, a
builder, a handle whose whole point is the value - opts into the same
guarantee.

```gossamer
#[must_use]
struct Guard { held: bool }

fn acquire() -> Guard { Guard { held: true } }

fn main() {
    acquire()              // GT0064: unused value
    let _guard = acquire() // held for the scope
}
```

---

## 10. Standard library

This is an outline; full API docs ship with the first implementation.

### 10.1 `std::fmt`

- `println(args...)` - variadic print-with-newline. Each argument
  implements `Display`.
- `eprintln(args...)`.
- `format(fmt_str, args...)` - returns `String`. `fmt_str` is a
  compile-time-validated format string (`{}` placeholders).
- `f"..."` - an interpolated string whose placeholders hold any
  expression (§2, string literals).
- `print`, `eprint` without newline.
- `Display`, `Debug` traits with derive support.

### 10.2 `std::io`

- `Reader`, `Writer` traits.
- `BufReader`, `BufWriter`.
- `std::io::stdin()`, `stdout()`, `stderr()`.
- `copy<R: Reader, W: Writer>(r: &mut R, w: &mut W) -> Result<u64, Error>`
  (static dispatch via generic bounds; there is no `dyn`, §3.11).

### 10.3 Filesystem, paths, processes, environment

Four modules, each with one job. They are separate imports; importing
one does not bring in its siblings.

**`std::fs`** - files and directories. Types `File`, `DirInfo`,
`OpenOptions`. Reading and writing: `read`, `read_to_string`, `write`,
`open`, `create`, `copy`, `rename`. Directories: `read_dir`, `walk_dir`,
`create_dir`, `create_dir_all`, `remove_file`, `remove_dir`,
`remove_dir_all`. Interrogation: `exists`, `is_file`, `is_dir`,
`is_symlink`, `file_size`, `metadata`, `canonicalize`. Temporaries:
`temp_dir(prefix)`, `temp_file(prefix)` create one in `env::temp_dir()`,
the system directory; `temp_dir(prefix, parent: Some(dir))` creates the
folder inside `dir` instead, named `prefix-...`, so it can be renamed
within that filesystem. `File::from_raw(raw)` takes ownership of an open
descriptor (a handle on Windows) a foreign call answered as an integer:
the file closes it.

**`std::bufio`** - buffered files. `bufio::Writer::new(file)` (4096 bytes)
or `Writer::with_capacity(file, n)` holds writes until `flush`; the
buffered bytes reach the file before any other call on it, when the last
handle to the file goes, and when the program ends, `process::exit` and an
uncaught panic included, so no write is dropped unwritten. `write` and
`write_bytes` answer the bytes taken. `bufio::Reader::new(file)` reads a
chunk at a time: `read_line` answers `Ok(None)` at the end and leaves out
the line's `\n` and a `\r` before it; `lines` and `read_to_string` read the
rest. `bufio::Scanner::new(io::stdin())` splits standard input into lines.

An entry from `read_dir` / `walk_dir` already carries `is_file`,
`is_dir`, `is_symlink`, `size`, `path`, and `name`. Read those fields
rather than re-querying the path: the second lookup is slower and can
disagree with the first if the directory changed underneath.

**`std::path`** - path strings, without touching the filesystem.
`join`, `split`, `components`, `parent`, `file_name`, `file_stem`,
`extension`, `is_absolute`, `normalize`, `starts_with`, `prefixes`,
`unique_prefixes`, `matches`, `glob`, `walk`. Separator handling is
per-platform, so a path built with `join` is correct on every supported
target. `file_name`, `file_stem`, and `extension` return `Option<String>`
because not every path has one.

**`std::process`** - running other programs. `run(prog, args)` executes
directly with no shell and returns `Result<{stdout, stderr, code},
String>`. `Command::new(prog)` builds a child: `arg`, `args`, `env`,
`env_remove`, `env_clear`, `dir`, `stdin` / `stdout` / `stderr` (each
`Stdio::Inherit`, `Stdio::Null`, `Stdio::Piped`, or `Stdio::File(file)`),
`new_process_group`, and, on POSIX systems, `new_session` and
`controlling_terminal(fd)`; `spawn` answers a `Child`, `status` waits for
the exit code, and `output` collects both output streams.
`spawn_piped(prog, args)` is `Command` with every stream piped. A `Child`
writes and closes its standard input (`write_stdin`, `write_stdin_bytes`,
`close_stdin`), reads each output stream whole, by line, or by chunk
(`read_stdout`, `read_stdout_line`, `read_stdout_chunk`, the `stderr`
forms, and `read_line`), and `wait`s, `wait_timeout`s, `kill`s, and
`signal`s it or its group (`kill_group`). Each stream has its own lock, so
two goroutines drain stdout and stderr at once.
`run_inherit(prog, args) -> Result<i64, errors::Error>` runs the child on
this process's own standard streams, a terminal included, and answers its
exit code once it ends (an editor a terminal program hands the screen
to). `look_path(name) -> Option<String>` answers the file a program name
resolves to through `PATH` (and `PATHEXT` on Windows), as `exec.LookPath`
does in Go. Also `spawn`, `pipeline_run`, `wait_timeout`, `kill_group`,
`signal`, `id`, `exit`, and `abort`. Every wait for a child parks the
goroutine rather than holding a worker.

**`std::env`** - the process environment. `args`, `program_name`, `var`,
`set_var`, `unset_var`, `current_dir`, `set_current_dir`, `home_dir`,
`temp_dir`.

**`std::os`** holds only what is genuinely about the host and fits none
of the four: `family` and `arch`, plus the `std::os::signal`,
`std::os::fd`, and `std::os::user` submodules.

`std::os::signal` subscribes to any signal number with `on(sig)`; its
constants spell the numbers for the target (`SIGINT`, `SIGTERM`,
`SIGHUP`, `SIGQUIT`, `SIGUSR1`, `SIGUSR2`, `SIGWINCH`, `SIGTSTP`,
`SIGCONT`). Subscribing to `SIGTSTP` replaces the default stop.
`Notifier::wait()` parks the goroutine and answers `true` when the signal
arrives, `false` when its cohort is cancelled or the notifier is stopped;
`Notifier::stop()` ends the subscription, and a signal no notifier
subscribes to any longer takes its default disposition again.
`std::os::fd::wait_readable(fd, timeout_ms)` and `wait_writable` park the
goroutine until a descriptor (on Windows, a handle) is ready, and answer
`false` at the timeout or when the goroutine's cohort is cancelled. The
descriptor is any `fd::Descriptor`: an `fs::File`, a standard stream, or
`fd::Borrowed::from_raw(raw)`, a descriptor foreign code keeps open and
lends.

**`std::term`** is the terminal a program runs in, written in Gossamer
over §12: `is_terminal(fd)`, `size(fd)` (columns, rows), `enter_raw(fd)`
(byte-at-a-time input without echo; the original mode is restored by
`RawMode::restore` and, through `runtime::at_exit`, on every way the
program ends), `read_input(timeout_ms, fd)` (the bytes available, without
holding a worker, empty when the cohort is cancelled), and `resized(fd)`.
The descriptor defaults to the standard stream each call reads
(`term::STDIN` for input, `term::STDOUT` for size), and may be one the
program opened: `fs::File::fd()` of `/dev/tty`, or of `CONIN$` on
Windows, reaches the terminal when the standard streams are redirected.
Escape sequences, key decoding, and drawing belong to libraries.

**`std::ffi`** names the C types per target and converts strings for
foreign calls (§12): `c_char`, `c_int`, `c_long`, `size_t`, ...,
`cstring`, `from_cstr`, `last_errno`, and `last_os_error`.

Fallible operations return `Result` (§9), so a discarded call is a
compile error rather than a silently ignored failure.

### 10.4 `std::iter`

**One obvious way.** Transformations (`map`, `filter`, `fold`,
`sum`, `min`, `max`, `count`, `any`, `all`, `find`, `position`,
`take`, `step_by`, …) are **methods on sequences**, and ranges carry
them too: `(1..5).map(|i| i * i).sum()`, `xs.filter(p).count()`. No
import is needed. Mutating helpers (`xs.push`, `xs.pop`, `xs.sort`,
`xs.swap`, `m.inc`, `m.or_insert`) are methods for the same reason -
they operate by side-effect on the receiver.

`std::iter` still answers the same transformations as free functions
(`iter::map(xs, f)` is `xs.map(f)`), but a call of one that has a method
twin is `GL0071`, and `gos check --fix` rewrites it, pipe and all, to the
method chain: one vocabulary for every pipeline. `iter::once`,
`iter::empty`, `iter::repeat`, `iter::sort_by`, and `iter::sort_by_key`,
which have no method twin, stay.

Arrays and slices reach the eager combinators through `iter()` first;
`Vec` carries them directly. `%i` in the REPL reports each type's real
method surface.

The iterator protocol is one trait. User code declares it as
needed (or any name; the for-loop dispatch only checks for a
`.next() -> Option<T>` method on the receiver):

```
trait Iterator {
    fn next(&mut self) -> Option<i64>  // pick a concrete item type
}
```

The trait may declare `type Item` and answer `Option<Self::Item>`
(§3.8); a concrete item type works the same way.

Any type providing a `next(&mut self) -> Option<T>` method
ranges with `for`:

```
for x in iter { body }
```

The HIR desugars to

```
{
    let mut __for_iter = iter
    loop {
        match (&mut __for_iter).next() {
            Some(x) => body,
            None => break,
        }
    }
}
```

- binding the iter once outside the loop so each `.next()`
call advances the same state. `IntoIterator` is implicit:
`Vec<T>`, `Map<K,V>`, ranges, `Receiver<T>`, and any
user struct with `fn next(&mut self) -> Option<T>` are all
iterable directly. A range stored in a binding retains its iterator state:
`let a = 0..3` followed by `for i in a { body }` visits `0`, `1`, and `2`.

The public `std::iter` module is currently Experimental and eager. Its free
functions take their data first (§4.6), accept `Vec<T>` inputs, and
materialize `Vec` results for transformations such as `map`, `filter`, `take`,
`skip`, `zip`, `chain`, `flatten`, `flat_map`, `scan`, `windows`, and `chunks`.
Consumers including `fold`, `reduce`, `sum`, `count`, `any`, `all`, `find`, and
`position` traverse that materialized sequence.

Language `for` loops and range iteration remain single-pass. They do not imply
that `std::iter` adapter chains are lazy. The accepted staged protocol specifies
ownership, invalidation, closure state, early termination, typed MIR operations,
tier parity, and edition migration in
[Lazy iterators](https://gossamer-lang.org/docs/design/lazy_iterators/). The
current eager signatures remain Experimental until that protocol is implemented.

Current eager example:

```
let squares = [1, 2, 3, 4]
  |> |v| iter::filter(v, |n| n % 2 == 0)
  |> |v| iter::map(v, |n| n * n)
let total = squares |> iter::sum
```

### 10.4a `Option` and `Result` methods

`Option<T>` and `Result<T, E>` are chained through their methods:
`map`, `and_then`, `filter`, `unwrap_or`, `unwrap_or_else`, `or`,
`or_else`, `iter`, `is_some`, `is_none`, `is_some_and`, `is_none_or`,
`map_or`, `map_or_else`, `flatten`, and `zip` on an `Option`; `map`,
`map_err`, `and_then`, `or_else`, `unwrap_or`, `unwrap_or_else`, `ok`,
`err`, `is_ok`, `is_err`, `is_ok_and`, `is_err_and`, `map_or`, and
`map_or_else` on a `Result`. The `std::option` and `std::result` free
functions that restated these were removed: a call of one is `GL0079`, an
error `gos check --fix` rewrites into the method.

The `?` operator (§4.5) remains the right tool for short-circuit
propagation; the methods are for transformation when the chain does not
return from the enclosing function.

### 10.5 `std::strings`

Text is transformed through `String` methods: split, join, trim, contains,
replace, find, lines, chars, bytes, to_lowercase, to_uppercase,
starts_with, ends_with, repeat, and the rest. `std::strings` keeps the
functions with no method twin: `shell_split`, `shell_quote`, `shell_join`,
`byte_find`, `byte_rfind`, `byte_offset`, and `char_index`. A call of a
removed twin (`strings::trim(s)`) is `GL0079`, rewritten to `s.trim()` by
`gos check --fix`.

### 10.6 `std::strconv`

- `parse_i64(s: String) -> Result<i64, ParseError>`, and `parse_u64`,
  `parse_f64`, `parse_bool`, `parse_i64_radix`, whose error says why the
  text did not parse; `s.to_i64()` and the rest of the `to_<type>` family,
  one per integer and float width, answer an `Option`.
- `format_i64_radix`, `quote`, and `unquote`. A number is formatted with
  `n.to_string()` or `f"{n}"`.

### 10.7 `std::collections`

- `Vec<T>`, `Map<K, V>`, `BTreeMap<K, V>`, `Set<T>`, `Deque<T>`,
  `Queue<T>`, and `Stack<T>`. Sequence, heap, queue, stack, deque, and ordered-container
  modules remain Experimental unless promoted by the feature registry.
  Each container has exactly one name: `HashMap`, `HashSet`, `VecDeque`,
  `VecQueue`, `VecStack`, `BinaryHeap`, `MaxBinaryHeap`, and `MinBinaryHeap`
  are rejected with `GR0006`.
- Parallel adapters on `Vec<T>`, `[T; N]`, `[T]`, and an integer range:
  `par_map(f) -> Vec<U>`, `par_filter(f) -> Vec<T>`,
  `par_reduce(identity, combine) -> T`, `par_sum() -> T` over numbers,
  `par_min()` / `par_max() -> Option<T>`, and, on a writable sequence,
  `par_chunks_mut(size, f)`. The rules they obey are §8.8's.

### 10.8 `std::sync`

- `MutexCell<T>`, a value of any type that goroutines share and that must
  change together, every write taken under one exclusive lock:
  `MutexCell::new(v)`, `get()`, which answers a copy, `set(v)`, `with(f)`,
  which calls `f` with the value under a lock other `with` and `get`
  readers share and answers what `f` answers, and `update(f)`, which calls `f` on a copy, stores what `f`
  answers, answers it, and holds the lock across the read and the write; a
  panic in `f` stores nothing and releases the lock without poisoning it, so
  the value is the one the update began with. `x.set(x.get() + 1)` takes
  the lock twice, so a write another goroutine makes in between is lost
  (`GL0066`), and a `Mutex` held around a cell's calls adds a second lock
  the cell does not need (`GL0070`).
- `Mutex`: `Mutex::new()`, `lock()`, `unlock()`. It guards code, not a
  value; state that must change together belongs in a `MutexCell`. `let guard = m.lock()` holds it to the end of the block that binds
  `guard` and releases it at every exit of that block - its end, `return`,
  `break`, `?`, and a panic unwinding through it; `guard.unlock()`
  releases it sooner, and a release of a hold already given up does
  nothing. A guard is used for nothing but its `unlock()` (GT0144). A bare
  `m.lock()` statement holds the lock until `m.unlock()`, which panics in
  a goroutine that does not hold it. Two locks taken in opposite orders on
  two paths, where a goroutine on each can hold one and wait for the
  other, are `GL0082`; the orders are followed through calls to functions,
  with each parameter read as its argument, so `transfer(a, b)` beside
  `transfer(b, a)` is reported when `transfer` locks its first parameter
  and then its second. A lock released while a panic unwinds
  is poisoned: every later `lock()` panics with `Mutex poisoned: a
  goroutine panicked while holding it: <message>; keep values that change
  together in a sync::MutexCell, whose update never poisons`, since what it
  guards may be half written. A goroutine that finds the lock held parks until it
  is released, and a lock nothing left in the program can release is
  reported as a deadlock (`GX0005`).
- `RwLock`, guarding an `i64`: `RwLock::new(v)`, `read()`, `write(v)`,
  `with_read(f)`, `with_write(f)`, where `f` is `Fn(i64) -> i64`.
- `Once`: `Once::new()`, `call(f) -> bool`, true on the call that ran `f`.
- `WaitGroup`: `WaitGroup::new()`, `add(n)`, `done()`, `wait()`,
  `wait_ctx(ctx) -> bool`.
- `Barrier`: `Barrier::new(n)`, `wait()`.
- `AtomicI64`, `AtomicI32`, `AtomicU64`, and `AtomicBool`, each holding a
  value of its own type: `new(v)`, `load()`, `store(v)`,
  `compare_exchange(current, new) -> bool`, and on the integer atomics
  `fetch_add(n)` / `fetch_sub(n)`, which wrap at the type's width and
  answer the previous value. Every operation is sequentially consistent.
  Raw-pointer atomics are not exposed because the safe language has no
  raw-pointer surface.

Each is a handle: copying one shares the same lock or cell, and a method
outside its list is a type error (`GT0002`).

### 10.9 `std::time`

- `time::sleep(millis: u64)`.
- `Instant`, `Duration`.
- `SystemTime`.
- `time::now() -> SystemTime`.
- `time::Time`, a wall-clock instant with the location it is read in.
  `t + d` / `t - d` add elapsed time: across a daylight-saving change, a
  `Duration` of whole days lands an hour off the time of day (`GL0069`).
  `t.add_date(years, months, days)` moves the calendar date and keeps the
  time of day, and refuses a time the change of date skips or repeats.

### 10.10 `std::net` and `std::http`

- `net::TcpListener`, `TcpStream`, `UdpSocket`.
- `http::Server`, `http::Client`, `http::Request`, `http::Response`.
- `http::serve(addr: String, handler: impl Handler) -> Result<(), Error>`.
- `net::mail::parse_address(text) -> Result<Address, Error>` and
  `net::mail::parse_address_list(text) -> Result<Vec<Address>, Error>` read
  RFC 5322 addresses, decoding RFC 2047 encoded words in a display name;
  `{}` on a `mail::Address` writes the form a header field carries.

#### Namespace boundaries

`std::path` operates on lexical filesystem paths using the target platform's
path grammar. It performs neither URL parsing nor percent escaping; filesystem
I/O belongs to `std::fs`. `std::net::url` parses network URLs and escapes URL
components. It is not an HTTP router or a filesystem path API.

`std::process` is the API for the current process and child processes. It
remains Experimental until cancellation, blocking behavior, and platform
differences have a Stable contract.

### 10.11 `std::encoding::json`, `std::encoding::csv`

- Dynamic surface: `json::parse(text) -> Result<json::Value, Error>`,
  `json::is_valid(text) -> bool`, plus the `json::{get, at, len, is_null,
  as_str, as_i64, as_u64, as_f64, as_bool, as_array, keys}` queries (each
  also a method of `json::Value`). `json::get` answers `None` for a missing
  member and `Some(null)` for a `null` one; `json::at` answers `None` past
  the end and for a value that is not an array; `json::len` answers the
  count of an array or object, and `None` for any other value.
  `json::pointer(value, "/a/b/0")` reads the value an RFC 6901 JSON Pointer
  names, and `json::entries(value)` answers an object's members as
  `(key, value)` pairs in key order (`None` for a value that is not an
  object).
- A key an object repeats is an `Err` naming the key and its position, for
  `json::parse` and typed `json::decode::<T>` (and a repeated mapping key
  for `yaml::parse` and `yaml::decode::<T>`). A call's
  `duplicate_keys: json::DuplicateKeys` argument chooses instead: `Error`
  (the default), `UseFirst`, or `UseLast`. `json::is_valid` checks the
  grammar alone, under which a repeated key is well formed. `as_i64` and `as_u64` take an integral
  number inside the type's range; `as_f64` takes any number. A `json::Value`
  object holds its members by key, as `serde_json::Value` does.
- Limits: a document has no size cap by default, as in `serde_json` and Go;
  nesting deeper than 128 levels is refused, as `serde_json` refuses it.
  `json::set_max_size(bytes)` and `json::set_max_depth(levels)` set the caps
  for every later parse and decode in the process (0 or less removes one).
- Typed surface: `json::decode::<T>(text) -> Result<T, errors::Error>`
  (also `from_json::<T>`), `json::encode::<T>(value) -> Result<String,
  errors::Error>` (also `to_json::<T>`), and
  `json::from_value::<T>(value: json::Value) -> Result<T, errors::Error>`.
  `T` is any type with a JSON form: scalars, `String`, `char` (a
  one-character string), `json::Value`, `Vec<T>`, `[T; N]` (exactly `N`
  elements), tuples (exactly their arity), `Option<T>`, `Map<String, V>`, and
  structs and enums of those, generic ones included (`Page<Item>`). A type
  holding anything else is GT0124; a type parameter is GP0039, except in a
  free function whose generic parameters are all types, which is
  specialised per call site (below). A `let` that
  declares its type supplies the turbofish of `from_json` and
  `json::from_value` (`let w: Weather = json::from_value(v)?`).
- Decoding ignores members a struct does not declare. A missing `Option`
  member is `None`; any other missing member is an error unless the field
  carries `#[default]`. An `Option<Option<T>>` reads a missing member as
  `None` and `null` as `Some(None)`. A narrow integer outside its type's range
  is an error. A failure names the path to the value and what it found:
  `current.weather_descriptions[1]: expected string, found 3`.
- Every encoder answers `Result<String, errors::Error>`.
  `json::encode(value)` writes the text `json::encode::<T>` writes: a
  struct's members in declaration order under their keys, a float with its
  fraction (`1.0`), or with an exponent when it is below `1e-6` or at least
  `1e21` (`5e-324`, `1e21`), a `json::Value` object's and a map's keys sorted.
  `sort: true` on any encoder (`json::encode(v, sort: true)`,
  `json::encode::<T>`, `yaml::encode::<T>`, `toml::encode::<T>`) orders a
  struct's members by key. `json::encode_pretty` lays the same members out
  indented. An `Option<Option<T>>` member that is `None` is left out.
  `json::to_value(value)` answers the `json::Value` the text reads as.
  Each encoder writes through a walk generated for the value's concrete
  type, so an encode of a value whose type is, or holds, a type parameter of
  the enclosing function is GT0126; encode where the type is concrete, or
  name the parameter, `json::encode::<T>(v)`.
- A free function whose generic parameters are all types, and whose body
  codes one of them through a typed serde turbofish (`json::decode::<T>`,
  `json::encode::<T>`, `json::from_value::<T>`, and the YAML and TOML forms),
  or calls another such function with one, is specialised per call site:
  each call names its types in order (`decode::<User>(text)`,
  `convert::<Order, Receipt>(text, f)`, in any module or package), at least
  up to the last one the body codes, and runs a copy made for that list of
  types; the parameters after it stay generic in the copy and are inferred
  from the arguments (`one::<User>(&mut db)` for `fn one<T, D>(db: &mut
  Db<D>)`). A call without the turbofish is GR0023.
- YAML and TOML: `yaml::parse` / `toml::parse` answer a `json::Value`,
  `yaml::encode` / `toml::encode` write one, `yaml::parse_all` /
  `yaml::encode_all` read and write a multi-document stream, and
  `yaml::decode::<T>` / `yaml::encode::<T>` and `toml::decode::<T>` /
  `toml::encode::<T>` are the typed codecs (also spelled `from_yaml` /
  `to_yaml` and `from_toml` / `to_toml`). `to_json_text` / `from_json_text`
  convert text, each object's members by key. TOML has no null and no
  integer past `i64::MAX`, so encoding either is an `Err`. `yaml::` and
  `xml::` take `set_max_size` / `set_max_depth` as `json::` does.
- XML: `xml::parse` answers the element tree as a `json::Value`,
  `xml::encode` writes it back and answers an `Err` for a value of any other
  shape, and `xml::is_valid` checks a document.
- Attributes. On a field (of a struct or a struct variant):
  `#[rename("key")]` spells its key, `#[skip]` leaves it out when writing and
  reads it as its default, `#[default]` reads a missing member as the type's
  zero value (a user type's `default()`), and `#[default(value)]` as a
  literal, `None`, or a unit variant of the field's enum. On a struct or
  enum: `#[rename_all("camelCase")]` respells every field or variant without
  its own `#[rename]` (rules: `lowercase`, `UPPERCASE`, `camelCase`,
  `PascalCase`, `snake_case`, `SCREAMING_SNAKE_CASE`, `kebab-case`,
  `SCREAMING-KEBAB-CASE`). On a variant: `#[rename("name")]`. A malformed or
  misplaced attribute, and two fields or variants under one name, is GP0068.
  `#[derive(Serialize, Deserialize)]` is rejected (`GT0025`).
- An enum is externally tagged by default, the shape `{:?}` prints: a unit
  variant is its name as a string (`"Red"`), a one-field variant
  `{"Circle": 1.5}`, a several-field variant `{"Pair": [7, "x"]}`, and a
  struct variant `{"Rect": {"w": 2, "h": 3}}`. Under `#[tag("type")]` every
  variant is one object holding the tag member beside its fields:
  `{"type": "Rect", "w": 2, "h": 3}`, `{"type": "Red"}`, and a one-field
  variant holding a struct spells that struct's members there. An unknown
  variant is an error listing the names the enum has.
- The turbofish may spell its target through a type alias of either form
  (§3.12); an opaque alias serializes as its representation.

### 10.12 `std::thread`, `std::sync::channel`

- `thread::yield_now()` and `thread::num_cpus()` expose OS-thread scheduling
  hints and CPU availability only. There is no user-facing `thread::spawn`.
- `spawn(f)` creates a Gossamer goroutine; channels coordinate
  goroutines with `channel()` and `channel(cap)` from `std::sync`. There is
  no `std::channel` module path.
- Runtime workers, blocking pools, and protocol threads are implementation
  details, not a language-level thread API.

### 10.13 `std::panic`

- `panic(msg: String)`.
- A panic is goroutine-scoped: a spawned goroutine's panic ends that
  goroutine alone, and a main-goroutine panic is fatal (exit 101).
  `spawn(f)` reports it through `handle.join() -> Result<T, String>`.
- `runtime::set_panic_hook` observes a panic before it unwinds. There is
  no `catch_unwind`: a panic marks an invariant violation, and `Result`
  carries the failures a caller is meant to handle (§9).
- `runtime::at_exit(f)` runs `f` when the program ends: `main` returning,
  `process::exit`, or a fatal panic. Hooks run last registered first,
  before a fatal panic's report prints.

---

## 11. Build and runtime

### 11.1 Targets

The table below is the support contract mirrored by
`conformance/target_matrix.tsv`. Tier 1 runs VM, JIT, and AOT on native CI.
Tier 2 supports release AOT output with VM differential evidence. Artifact and
registered rows are not supported execution targets.

| Tier | Target triple | Evidence |
|---|---|---|
| Tier 1 | `x86_64-unknown-linux-gnu` | native VM/JIT/AOT |
| Tier 1 | `aarch64-unknown-linux-gnu` | native VM/JIT/AOT |
| Tier 1 | `aarch64-apple-darwin` | native VM/JIT/AOT |
| Tier 1 | `x86_64-pc-windows-msvc` | native VM/JIT/AOT |
| Tier 1 | `x86_64-unknown-freebsd` | native VM/JIT/AOT |
| Tier 2 | `x86_64-unknown-linux-musl` | release AOT with VM differential |
| Tier 2 | `aarch64-unknown-linux-musl` | release AOT under QEMU with VM differential |
| Artifact only | `x86_64-apple-darwin` | release artifact build only |
| Registered | `riscv64gc-unknown-linux-gnu` | compile check only |
| Registered | `wasm32-unknown-unknown` | platform-agnostic crate check only |
| Registered | `wasm32-wasip1` | platform-agnostic crate check only |

### 11.2 Linking

Static linking by default. The produced binary embeds the runtime. On
Linux, `musl` target produces a zero-libc static binary identical in
deployment experience to `CGO_ENABLED=0` Go.

A program links a native library of its own through `#[link]` on an
`unsafe extern "C"` block, and Rust code through `[rust-bindings]` (§12).

On Linux, `gos build --release` produces a fully-static musl binary by
default when the host-architecture musl rustup target
(`x86_64-unknown-linux-musl` or `aarch64-unknown-linux-musl`) is
installed; pass `--dynamic` to force the dynamic-glibc link path. The
`--target` flag selects a cross-compilation triple (see §11.4).

A Windows executable is a console program unless its project declares
`windows-subsystem = "windows"`. Windows opens a console window for a
console program started outside one, from a shortcut or Explorer; a
windowed program, such as a GUI application, never gets a console of its
own. Its `main` is the entry either way, and the standard streams it
is started with, a pipe or a file, work as before. A windowed program
started from a console prints there only once it attaches to that
console (`AttachConsole` in `kernel32`).

On a Raspberry Pi (any `aarch64` Linux), `gos` is fully
self-contained - the bytecode VM and its in-process Cranelift JIT need
no external tools. `gos build` shells out to the device's system LLVM
(`llc`/`opt`) and a C compiler (`cc`) for codegen and linking, so those
must be installed to compile natively on the Pi.

### 11.3 Compile modes

| Mode | Command | Backend | Pipeline | Speed | Output quality |
|---|---|---|---|---|---|
| Run | `gos run file.gos` | Bytecode VM | Direct dispatch; in-process Cranelift JIT tiers up hot bodies | Starts at once; no native toolchain needed | No native codegen |
| Native run | `gos run --native file.gos` | LLVM | The current release build, else a debug build made first; the release build follows in the background | An edit rebuilds only the modules it changed; dependency objects are shared between projects | The shipped binary's behavior |
| Debug build | `gos build` | LLVM | `opt -O1`, then `llc -O0` | Sub-second for small programs | Optimized enough for development, with panic frames |
| Release build | `gos build --release` | LLVM | `opt -O3 \| llc -O3 -mcpu=native -mattr=+prefer-256-bit` | Seconds for thousands of LoC | Vectorised, inlined |

LLVM is the canonical native backend; the Cranelift code path is
reserved for the in-process JIT inside `gossamer-interp` and is not
reachable from `gos build`. Any MIR shape the LLVM lowerer cannot
handle is a hard `gos build` failure rather than a silent per-function
Cranelift fallback. `gos run` runs a program on the register-based bytecode
VM; `gos run --native` runs its native executable, as `go run` does: a
current release build starts at once, otherwise a debug build is made first
(reusing every object an earlier build of any project left) and the release
build follows in the background for the next run. The VM also runs `gos -e`,
a `--native` run on a host without the LLVM tools (with a note), and is the
`gos test`, `gos repl`, and `comptime` engine. There
is no tree-walker interpreter. VM correctness is pinned by the tier-parity
suite and the VM-vs-LLVM-AOT differential.

A debug build compiles each dependency package whole, and every symbol it
emits is named by source paths rather than by numbers the program chose, so a
dependency's modules produce the same objects in every program that uses
them. Objects are kept in the user cache (`gos cache`), keyed by the exact IR
they were compiled from, so a second project using the same library links the
first project's objects and compiles only its own modules. A specialisation of
a generic is compiled into each module that uses it and folded to one copy
at link time.

### 11.4 Cross-compilation

```
gos build --target aarch64-unknown-linux-gnu  --release app.gos
gos build --target aarch64-unknown-linux-musl --release app.gos
```

All targets share the same frontend and MIR; only the backend pass and
the link differ. `gos build --target <triple>` produces a real native
binary when:

1. `<triple>` is a registered target;
2. a runtime archive for the target resolves - shipped in the
   toolchain's `lib/<triple>/`, set via
   `GOS_RUNTIME_LIB_<TRIPLE>`, or built with `cargo build --release
   --target <triple> -p gossamer-runtime` (no fallback to the host
   archive - a missing target archive is a hard error, never a
   foreign-architecture mislink); and
3. a linker for the target is available - the conventional
   `aarch64-linux-gnu-gcc` for a same-OS Linux cross, or `ld.lld` /
   `rust-lld` for an OS-crossing link (overridable via
   `CARGO_TARGET_<TRIPLE>_LINKER` / `GOS_CROSS_CC`).

The executable supported-target contract is
[`conformance/target_matrix.tsv`](conformance/target_matrix.tsv). Tier 1
executes the bytecode VM, forced-JIT VM, and LLVM AOT fixture suite natively
on Linux x86_64/aarch64, Apple Silicon macOS, Windows x86_64, and FreeBSD
x86_64. Tier 2 is the Linux-musl AOT path for x86_64/aarch64: CI executes its output natively or
under QEMU and compares it with the pure bytecode VM. The musl-static target
is host-agnostic when the required runtime archive and linker are installed.
Cross-host glibc links require `GOS_CROSS_SYSROOT` and are not part of the
supported target contract. Artifact-only and registered-but-unsupported
triples are deliberately listed in that matrix; a locally accepted triple is
not support.

Cross-compiling *to* macOS or Windows as a target is not yet supported;
it requires external SDKs (osxcross + the Apple SDK, mingw-w64) whose
licensing and availability sit outside the toolchain.

---

## 12. FFI

A Gossamer program calls the platform C library, and any other C
library, through functions declared in an `unsafe extern "C"` block at
module level:

```gossamer
use std::ffi

#[repr(C)]
struct Winsize {
    rows: u16
    cols: u16
    xpixel: u16
    ypixel: u16
}

#[cfg(unix)]
unsafe extern "C" {
    fn isatty(fd: ffi::c_int) -> ffi::c_int
    fn strlen(text: [u8]) -> ffi::size_t
    #[link_name = "gos_rt_ffi_ioctl"]
    fn ioctl_winsize(fd: ffi::c_int, request: u64, size: &mut Winsize) -> ffi::c_int
}

#[link(name = "z")]
unsafe extern "C" {
    fn zlibVersion() -> usize
}

fn main() {
    let text = ffi::cstring("hello").unwrap()
    println(unsafe { strlen(text) })
    if unsafe { isatty(1) } != 1 {
        println(f"not a terminal: errno {ffi::last_errno()}")
    }
}
```

Rules:

- **Refusal.** A program calls native code unless its project's
  `project.toml` refuses it:

  ```toml
  [project]
  ffi = false
  ```

  With `ffi = false`, every active foreign declaration the program
  reaches, in its own sources or in a dependency's, is `GT0102`, and
  `gos check`, `gos run`, `gos test`, and `gos build` all stop. Without
  the key, or with `ffi = true`, native code is allowed. The
  report has one error per library that declares any (the project, and
  each dependency by its id, transitive ones included), naming its foreign
  functions and pointing at each declaration in the file that holds it.
  The root project's manifest decides for its dependencies; a
  dependency's own `ffi` key does not. A source file
  outside any project is not governed. The standard library's own foreign
  declarations (`std::term`) are part of the toolchain and are never
  refused.
- **Declarations.** An `unsafe extern "C"` (or `"system"`) block holds
  body-less, non-generic `fn` declarations, `type Name` foreign types, and
  `static NAME: T` (or `static mut`) C globals.
  `#[link(name = "lib")]` names a library beyond the platform C library
  (and, on Windows, `kernel32`), and `#[link(name = "lib", search =
  "dir")]` adds a directory to search for it, relative to the root of the
  package that declares it; `#[link(name = "Cocoa", kind = "framework")]`
  names a macOS framework, linked with `-framework` and a link error for any
  other target, so its declarations carry `#[cfg(target_os = "macos")]`; `#[link_name = "symbol"]` names a C symbol
  that differs from the Gossamer name; `#[cfg(...)]` selects declarations
  per target; besides `target_os`, `target_arch`, `target_family`, `unix`,
  and `windows`, `#[cfg]` knows `target_env` (`gnu`, `musl`, `msvc`),
  `target_pointer_width`, and `target_endian`. Every other `extern` form is
  `GP0016`; for `#[no_mangle] extern "C" fn` it carries a `gos check --fix`
  rewrite to `#[export] fn` (below). On Linux, a release build of a program that links
  a library of its own links dynamically against the platform's C
  library, since a static musl binary cannot load glibc libraries.
- **Calls.** A foreign function is called only inside `unsafe { }`
  (`GT0097`, §8.7) and is never a value: it cannot be stored, passed, or
  returned (`GT0100`).
- **Parameter types.** A scalar (an integer up to 64 bits, `bool` as a C
  `_Bool`, `f32`, `f64`); an `ffi::Ptr<T>` (`T *`) or `Option<ffi::Ptr<T>>`
  (a `T *` that may be NULL); `&mut` a scalar, a `Ptr`, or an
  `Option<Ptr>` (an out-parameter: `int *`, `T **`), whose value C writes
  back; a C function pointer, written `Fn(A..) -> R`; a slice `[T]` of
  scalars, which crosses as a pointer to its first element, and
  `&mut [T]`, whose writes come back, windows (`&mut buf[2..6]`) and fixed
  arrays included; a `#[repr(C)]` struct of plain data or an `ffi::Union`,
  which crosses by value under the target's C calling convention (System V
  x86-64, Win64, AAPCS64, RISC-V LP64D: in registers, on the stack, or
  through a pointer to a copy, as C passes it); `&mut` such a struct, a
  `T *` whose writes come back; and a slice `[S]` or `&mut [S]` of such
  structs, which crosses as a pointer to their C-layout elements, with
  `&mut` writes copied back. Any other type is `GT0098`; a foreign type by
  value is `GT0104`; a pointee without a C layout is `GT0105`. In a project
  whose `gossamer-version` predates 0.67, a by-value struct parameter is
  `GT0112`, since such a parameter once crossed as a pointer; `gos check
  --fix` writes `&mut` at the declaration and every call.
- **Return types.** A scalar, `()`, `ffi::Ptr<T>`, `Option<ffi::Ptr<T>>`, or
  a `#[repr(C)]` struct, returned as the convention says. A bare `Ptr`
  result that is NULL raises `GX0013`.
- **Foreign types.** `type Name` in an extern block declares a C type
  whose layout stays in the library. It has no Gossamer value: it is
  never constructed, read, or passed by value (`GT0104`), only reached as
  `Ptr<Name>`. `ffi::c_void` is the pointee of a `void *`.
- **Pointers.** `ffi::Ptr<T>` is a non-null address of a `T` in memory
  Gossamer does not manage. Its pointee is a scalar, a `Ptr`, a foreign
  type, `ffi::c_void`, or a `#[repr(C)]` plain-data struct (`GT0105`
  otherwise); a `Ptr` field makes such a struct carry a C pointer.
  Holding, copying, comparing, storing in any field or collection, and
  sending a `Ptr` through a channel or into another goroutine or cohort
  are safe: it is an address. Everything that reaches memory through it
  is `unsafe` (`GT0103`). `p.cast::<U>()` and `p.address()` are safe;
  `unsafe { Ptr::from_address(n) }` answers `None` for zero. A `Ptr`
  copied out of foreign memory carries whatever address C stored there,
  NULL included; `address() == 0` tests for it. A `Ptr` or `Handle` may not
  be a `comptime` result or be serialized (`GT0106`): an address means
  nothing after compilation or in another process.
- **Unions.** `ffi::Union<(A, B, ..)>` is a C union of the listed member
  types, sized and aligned for the largest, usable as a `#[repr(C)]`
  field, a pointee, and a parameter. `Union::new(v)` and
  `Union::zeroed()` build one; `u.get::<T>()` reads and `u.set(v)` writes
  the leading bytes as a listed member type. A type the union does not
  list, a member without a C layout, or a member listed twice is `GT0110`.
- **Layout.** `ffi::size_of::<T>()`, `align_of::<T>()`, and
  `offset_of::<T>("field.path")` answer a type's C size and alignment and a
  field's byte offset, settled while compiling; a type without a C layout
  is `GT0105`, and a path that names no field is `GT0109`.
- **Globals.** A `static NAME: T` declared in an extern block is reached
  only through `ffi::addr_of(NAME) -> Ptr<T>`, then read and written with
  `ffi::read` and `ffi::write`; naming it any other way is `GT0111`.
- **Foreign memory.** Inside `unsafe { }`: `ffi::read::<T>(p)` and
  `read_at(p, i)` copy a `T` out; `write(p, v)` and `write_at(p, i, v)`
  copy one in; `read_bytes(p, n)` and `read_cstr(p)` copy bytes or a
  NUL-terminated string into a `Vec<u8>` or `String`; `write_bytes(p, b)`
  copies bytes out; `alloc::<T>(n)` takes zeroed memory from the platform
  C allocator and `free(p)` gives memory back to it; `to_c_bytes(b)` is an
  allocated copy. `size_of::<T>()` is a `T`'s C size. Every read copies,
  so a later free or a reused buffer never reaches a Gossamer value.
  Gossamer memory is never addressable beyond the call it is passed to;
  memory C keeps comes from `alloc` or the library. Nothing is freed
  automatically: the program frees what it owns, with the library's own
  function or `ffi::free`, and `defer` scopes it. `unsafe { View::new(p,
  len) }` reads and writes `len` values in place instead of copying:
  `v.get(i)` and `v[i]`, `v.set(i, value)`, `v.slice(lo, hi)`,
  `v.fill(value)`, `v.copy_from(values)`, and `v.to_vec()`, each access
  bounds-checked with the same panic on every tier; `Simd::load(v, offset)`
  reads a window of lanes after one such check. `ffi::atomic_load`,
  `atomic_store`, `atomic_swap`, `atomic_compare_exchange`, and
  `atomic_fetch_add` / `sub` / `and` / `or` / `xor` change a 32- or 64-bit
  integer in foreign memory atomically (sequentially consistent); an
  address not aligned to the integer's width panics.
- **Callbacks.** A parameter of type `Fn(A..) -> R`, whose parameters and
  result are scalars, `Ptr`, `Option<Ptr>`, or `#[repr(C)]` structs by
  value (`GT0107` otherwise), takes
  a top-level function of exactly that signature, by name (`GT0108` for a
  closure or another signature). Native code reaches it through a C-ABI
  entry generated for it. A callback runs on whatever thread invokes it:
  the thread of the foreign call that runs it, or a thread the library
  started (an audio or event thread, a worker pool), during a call or
  after the call that registered it. On a library's thread, blocking calls
  block that thread, and a panic ends the program with its report. A panic
  inside a callback run by a Gossamer goroutine's foreign call is held,
  the callback answers zero, and the panic resumes when that foreign call
  returns, so it never unwinds through C. A
  callback may allocate, call foreign functions, and block like any
  foreign call; it spawns only inside a `cohort` (`GT0086`). State a
  callback needs travels through its `void *` argument as an
  `ffi::Handle`.
- **Handles.** `ffi::Handle::new(value)` keeps `value` alive under an
  integer native code can hold: `h.as_ptr()` is the `void *` to hand
  over, `unsafe { Handle::<T>::from_ptr(p) }` the handle back, and
  `get`, `set`, `update(|v: &mut T| ..)`, `take`, and `release` read,
  replace, change, and drop the value. A released or unknown handle
  raises `GX0014` instead of reading freed memory. A handle does not
  synchronize: values several goroutines change guard themselves with
  `std::sync`.
- **Function pointers.** `unsafe { ffi::fn_from_ptr::<Fn(A..) -> R>(p) }`
  is a callable for the native function at `p` (a `dlsym` or
  `GetProcAddress` result) with that C signature. `ffi::fn_addr(f)` answers
  the C entry of the named top-level function `f` as a `Ptr<c_void>`, for
  the function-pointer fields of an ops table or a registration array;
  `Ptr::null()` and `p.is_null()` spell the NULL such a field may hold.
- **Borrowing.** A slice or struct argument is valid for the call only;
  native code may not keep the pointer.
- **Effects.** Every foreign call is unsafe and foreign, whatever the
  native function does. No attribute relaxes that: `#[pure]`,
  `#[readonly]`, `#[effect]`, `#[blocking]`, and `#[nonblocking]` on a
  foreign declaration are `GT0099`.
- **`errno`.** Each call clears `errno` (on Windows, the thread's last
  error too) as the last step before the native function runs, and
  captures both before any other code runs, into the calling goroutine's
  own slot. `std::ffi::last_errno()` reads the C `errno`, so a call that
  succeeds without setting it answers 0; `std::ffi::last_os_error()`
  reads the operating system's code: `GetLastError` on Windows, `errno`
  elsewhere.
- **Blocking.** Each call marks its scheduler worker as inside a system
  call. A call that outlasts a millisecond while goroutines wait starts a
  worker to run every goroutine that has not yet started. A goroutine
  that has already run on the blocked worker resumes when the call
  returns.
- **Variadic functions** (`ioctl`, `fcntl`, `open`) are not declarable;
  the runtime exports fixed-arity forms (`gos_rt_ffi_ioctl`,
  `gos_rt_ffi_fcntl`, `gos_rt_ffi_open`) to declare with `#[link_name]`.
- **Tiers.** Every tier calls the same native function: the bytecode VM
  through a call stub generated per signature, the JIT and LLVM AOT
  directly with the target's C calling convention. On Linux the runtime
  links its own C math functions, and a foreign `sin` or `cbrt` reaches
  those on every tier.
- **wasm32** has no native library; a foreign declaration active there
  is `GT0101`.

`std::ffi` names the C types per target (`c_int`, `c_long`, `size_t`,
...), converts strings (`cstring`, `from_cstr`), and holds `Ptr`,
`c_void`, `Handle`, and the memory operations above. `std::term` (§10) is
written in Gossamer over this surface.

Not supported, by design: pointer arithmetic (`read_at`, `write_at`, and
`View` index arrays), a `const T *` type of its own (C does not enforce
it, and `[T]` already expresses read-only Gossamer memory), the address of
a Gossamer value beyond a call, closures as C function pointers, ownership
annotations, bitfields (an integer field with shifts models them),
variadic functions (a fixed-arity C shim calls them), and C++.

### 12.1 Exporting functions

`#[export]` on a free function makes it a C function under its own name,
and `#[export("symbol")]` under another:

```gossamer
#[repr(C)]
struct Point {
    x: f64
    y: f64
}

#[export("geo_distance")]
fn distance(a: Point, b: Point) -> f64 {
    ((a.x - b.x) * (a.x - b.x) + (a.y - b.y) * (a.y - b.y)).sqrt()
}
```

An exported function's parameters and result follow the callback rules: a
type with no C form, a method, a generic or `comptime` function, `main`, a
symbol that is not a C identifier, or two exports of one symbol is
`GT0113`. C may call an export from any thread, the host's main thread or
threads of its own, concurrently; each call runs on the calling thread.
The library's static initialisers run once, before its first call
completes, and standard output is flushed after every call.

A project whose manifest says

```toml
[lib]
kind = ["staticlib", "cdylib"]
```

builds as a library: `gos build` writes the static archive
(`lib<name>.a`, or `<name>.lib` with MSVC) holding the program and the
runtime it needs, the shared library (`lib<name>.so`, `lib<name>.dylib`,
or `<name>.dll`) with only the exports visible, and `include/<name>.h`
with a prototype for every export and a definition of every `#[repr(C)]`
struct and union they reach. The header also declares
`void <name>_shutdown(void)`, which runs what `runtime::at_exit`
registered; a host that registers exit hooks calls it before it exits.
An export that panics ends the host process with the panic's report.

### 12.2 Native sources

A package carries C of its own in a `[native]` table:

```toml
[native]
sources = ["csrc/shim.c"]
include = ["csrc/include"]
defines = { LEVEL = "2" }
flags = ["-O2"]
```

The sources compile with the target's C compiler: `GOS_CC`, then `CC`,
then the platform's default (MSVC `cl` from an installed Visual Studio on
Windows); `gos env` prints the one it found. Their functions are reached
by `unsafe extern` declarations without `#[link]`, from native builds and
from `gos run` alike, and a dependency's `[native]` sources come with it.
Objects are cached under `.gos-cache/native/` and recompiled when a
source, any header it includes, the compiler, its arguments, or the target
changes; `gos clean --native` removes them. A source that does not compile
stops the build with the compiler's output.

A package builds a C library that comes with a CMake project of its own
through `[native.cmake]`:

```toml
[features]
default = ["vendored-sdl"]
vendored-sdl = []

[native.cmake]
source = "vendor/SDL"
provides = ["SDL3"]
options = { SDL_AUDIO = "OFF" }
feature = "vendored-sdl"
```

`provides` lists the library names the project builds, and a
`#[link(name = ..)]` naming one of them resolves to the package's own build:
a native build links its static archive (the project configured with
`BUILD_SHARED_LIBS=OFF`), and `gos run` loads its shared library
(`BUILD_SHARED_LIBS=ON`). `options` become `-DNAME=VALUE` cache entries, and
`feature` builds the project only when that package feature is enabled, so
`default-features = false` falls back to the library the system provides
under the same name. A static archive links what the project's installed
pkg-config file for it (`lib/pkgconfig/<name>.pc`) lists in `Libs` and
`Libs.private`, after the archive: `-l` libraries, `-L` directories,
`-pthread`, and macOS frameworks; its `Requires.private` packages resolve
through the system's `pkg-config`, and any other option stops the build.
Each linkage is configured once under
`.gos-cache/native/` and rebuilt by CMake on every use; `cmake` must be on
`PATH`, Ninja is used when present, and a cross build reads its target from
`CMAKE_TOOLCHAIN_FILE`.

### 12.3 Generating declarations

`gos bindgen --c header.h` reads a C header through `clang` and writes the
Gossamer declarations for it: functions in an `unsafe extern "C"` block,
`#[repr(C)]` structs, unions as `ffi::Union<(..)>` aliases, opaque types,
globals as `static`, enums and number and string macros as constants, and callback typedefs as
`Fn(..)` parameters; a variadic function is left as a comment. A parameter pointing at scalars becomes a slice
(`[T]` for `const T *`, `&mut [T]` otherwise, `[u8]` for `char`), and any
other pointer `Option<ffi::Ptr<T>>`. Declarations from the header's own
directory tree are kept, with every type they reach; `--allow 'git_*'`
keeps others by name. `-I` and `-D` pass include directories and
definitions, `--link` names the library for `#[link]`, and `--target`,
repeated, reads the header for each target and writes `#[cfg]` where the
declarations differ.

The `[rust-bindings]` section of `project.toml` remains the way to call
Rust code. A Rust crate registers its entry points with
`gossamer_binding::register_module!`; `gos run` builds the crate once as a
shared library and loads it, and `gos build` links it into the binary. Types crossing that boundary use the `gossamer-binding` ABI
(`Unit`, `Bool`, `I64`, `F64`, `Char`, `String`, `Tuple`, `Vec`,
`Option`, `Result`, `Opaque`, `Any`, `Bytes`, `Map`, `Variant`,
`Callback`); see [Writing libraries](https://gossamer-lang.org/docs/libraries/) and
`crates/gossamer-binding/ABI.md`.

---

## 13. Attributes

```
#[derive(Debug, Default, PartialEq)]
#[inline]
#[repr(C)]
#[cfg(target_os = "linux")]
#[link(name = "z")]
#[link_name = "symbol"]
#[export("symbol")]
#[test]
```

`#[cfg(...)]` is resolved for the target a build produces: `gos build
--target` and `gos check --target` name it, and the host is the default;
`feature = "name"` reads the declaring package's features (§6.4).
`#[export]` makes a free function a C symbol (§12.1).
`#[inline]` lets the JIT and native builds inline a larger function than they
otherwise would, `#[inline(always)]` asks for it at every call, and
`#[inline(never)]` keeps every call a call. None changes what a program does.

Only a curated set is recognized (unknown attributes warn rather than
error for forward-compatibility).

---

## 14. Compiler-known calls

Gossamer has a small fixed set of compiler-known calls, expanded at parse
time; there is no runtime macro engine and no user-defined macros. Six are
format-shaped (below); plus the desugar calls `matches(e, pat)`,
`todo(...)` / `unimplemented(...)` / `unreachable(...)`, and `dbg(e)`, and
the build-time `regex::compile(...)` / `sql::statement(...)` /
`codegen(...)`.

Every one is written as an ordinary call. The set is closed and
recognised at the `(`, so nothing a sigil would disambiguate remains: a
`!` after one of these names is `GP0049`, and `regex!` / `sql!` - which
now live in their modules - are `GP0051`.

| Call | Returns | Destination |
|---|---|---|
| `format("…", …)` | `String` | - |
| `println("…", …)` | `()` | stdout + newline |
| `print("…", …)` | `()` | stdout, no newline |
| `eprintln("…", …)` | `()` | stderr + newline |
| `eprint("…", …)` | `()` | stderr, no newline |
| `panic("…", …)` | `!` | unwinds with the rendered message |

Stdout is buffered so that the several writes a formatted line arrives as cost
one syscall, and the buffer drains on the newline that ends a write - the same
guarantee on a terminal, a pipe, and a file, and identical on every tier. A
`print` with no terminator stays buffered until a later newline, an explicit
`io::stdout().flush()`, or exit. The stderr calls are unbuffered and flush
stdout first, so interleaved output keeps its order.

Beyond the six format calls and the desugar / build-time calls listed
above, **every `name!(...)` is a parse error** (`GP0001`), with a
diagnostic steering the user to the plain-function form. This includes
the Rust macros a newcomer reaches for: there is no `vec!`, `map!`,
`set!`, `write!`, `writeln!`, `assert!`, `assert_eq!`, `debug_assert!`,
`include_str!`, `include_bytes!`, or `env!`.

- Collection literals use `#[a, b]` for `Vec` values. Use `[a, b]` /
  `[v; N]` for fixed arrays, `{}` or `{k: v}` for `Map`, and `#{a, b}` for set
  values; there is no `vec!`, `map!`, or `set!`. A repeat literal follows its
  container's spelling: `[v; N]` is a fixed array and `#[v; N]` is a `Vec`.
  An empty `{}` is a map wherever a value is expected - a `let` initialiser,
  a field, the right of an assignment, an argument, a `return` or `break`
  value - and an empty block where a block is: a function, closure, loop, or
  `if` body, a statement on its own, or a block's tail.
- `assert(cond[, msg])` and `assert_eq(a, b[, msg])` are prelude
  *functions* called without a `!`; `std::testing` provides the
  non-panicking `check*` variants.

User-defined macros do not exist. Compile-time metaprogramming is
instead **Zig-style `comptime`** - ordinary Gossamer functions and
blocks evaluated at compile time, rather than a `macro_rules!`-style
macro language, with no separate macro grammar, no hygiene model, and no
token-tree DSL.

`comptime` is contextual (§2.4): the word opens a block directly before
`{`, declares a function directly before `fn`, and marks a parameter
when a pattern rather than its own `:` follows, so a binding or field
may still be called `comptime`.

A `comptime { ... }` block, every call to a `comptime fn`, and every
argument to a `comptime` parameter are evaluated on the bytecode VM
during compilation and folded to a literal, so the bytecode VM, the
Cranelift JIT, and the LLVM AOT backend all compile the identical
constant. A region must read only compile-time-known values (literals,
consts, other `comptime fn` results) and evaluate to a scalar or string;
otherwise it is a compile error. `typeInfo::<T>()` reflects a type's shape
at compile time as `[(String, String)]` - a named struct's fields, a tuple
struct's positions, or an enum's variants and payloads, with the arguments
substituted in for a generic instantiation - so a `comptime fn` can
generate per-type code. A type with nothing to reflect is `GR0012`. A free
function whose generic parameters are all types and that reflects one of them
is specialised per call site, each call naming in a turbofish its type
parameters up to the last one the body reflects, the rest staying generic in
the copy and inferred from the arguments. The copy reads the named types
wherever the body names the parameter: in types, in static calls
(`T::default()`), and in struct literals (`T { .. }`). A
`comptime` region inside it folds
into the function's one source text, so a region whose result differs between
its instantiations is an error, while a `for` over `typeInfo::<T>()` unrolls
per instantiation. The
`regex::compile` / `sql::statement` calls check a literal argument while
the program is parsed, failing the build on a pattern that does not compile
(`GP0057`) or a malformed statement (`GP0058`), and answer the checked value:
a `regex::Pattern` or the statement `String`. Either one handed anything but
a literal is `GP0052`; `regex::new(pattern)` compiles a pattern built at run
time and answers `Result<regex::Pattern, errors::Error>`. See the
[`comptime` language page](https://gossamer-lang.org/docs/language/comptime/).

Gossamer does not provide runtime reflection. Programs that require dynamic
type inspection must use an explicit generated schema, tagged representation,
or a `comptime`-generated adapter.

The toolchain implements the six format-shaped calls (`println`,
`print`, `eprintln`, `eprint`, `format`, `panic`), the desugar calls
(`matches`, `todo`, `unimplemented`, `unreachable`, `dbg`), and the
build-time `regex::compile` / `sql::statement` / `codegen`. Every
`name!(...)` form - including `vec!`, `write!`, `writeln!`, `map!`,
`set!`, `assert!`, `assert_eq!`, `debug_assert!`, `include_str!`,
`include_bytes!`, and `env!` - is rejected at parse time (`GP0001`), and
a `!` after a compiler-known name is `GP0049`. User-defined macros are
out of scope.

---

## 15. Grammar summary

A condensed top-level grammar:

```
SourceFile   = { UseDecl } { Item }
UseDecl      = "use" ( UseEntry | UseGroup )
UseGroup     = "{" [ ( UseEntry | UseGroup ) { ( "," | LineBreak ) ( UseEntry | UseGroup ) } ] "}"
UseEntry     = UseTarget [ "as" Ident ] [ "{" UseSpec "}" ]
UseTarget    = ProjectUse | ModulePath
ProjectUse   = StringLit [ "::" ModulePath ]
ModulePath   = Ident { "::" Ident }
Item         = FnDecl | StructDecl | EnumDecl | TraitDecl | ImplDecl
             | TypeAlias | ConstDecl | StaticDecl
             | ModDecl | AttrItem

FnDecl       = [Attrs] [ "pub" ] "fn" Ident [ Generics ]
               "(" [ ParamList ] ")" [ "->" Type ] [ WhereClause ] Block
               // `-> Type` is omitted only when the body answers a unit;
               // a body whose tail expression yields a value without it
               // is the GL0055 warning
ParamList    = SingleLineParams | MultiLineParams
SingleLineParams = Param { "," Param }
MultiLineParams  = newline Param { [ "," ] newline Param } [ "," ] newline
Param        = ( "self" | "&" "self" | "&" "mut" "self" | Pattern ":" Type )

Block        = "{" { Stmt } [ Expr ] "}"
Stmt         = LetStmt | Item | ExprStmt | DeferStmt
ExprStmt     = Expr

Expr         = LiteralExpr | PathExpr | CallExpr | MethodCall | FieldAccess
             | IndexExpr | UnaryExpr | BinaryExpr | AssignExpr | CastExpr
             | IfExpr | MatchExpr | LoopExpr | WhileExpr | ForExpr
             | BlockExpr | ClosureExpr | ReturnExpr | BreakExpr | ContinueExpr
             | TupleExpr | StructExpr | ArrayExpr | RangeExpr | UnsafeExpr
             | TryExpr | RefExpr | SelectExpr | MacroCall | PipeExpr

CastExpr     = Expr ( "as" | "as" "%" ) Type
PipeExpr     = Expr "|>" PipeRhs
PipeRhs      = PathExpr                                  // x |> f
             | PathExpr "(" [ ArgList ] ")"              // x |> |v| f(a, b, v)
             | Expr "." Ident                            // x |> obj.m
             | Expr "." Ident "(" [ ArgList ] ")"        // x |> obj.m(a)
             | "(" Expr ")"                              // x |> (closure)

Pattern      = (see §5)
Type         = (see §3)
```

Full grammar lives in `grammar/grammar.bnf` in the implementation
repository.

---

## 16. Project tool

The `gos` tool reads `project.toml` to resolve dependencies, fetch
sources, and drive the compiler. Resolution is tool-driven; the
language grammar knows nothing about networks, tarballs, or version
numbers.

### 16.1 Manifest

See §6.4. The only required keys are `project.id` and
`project.version`. Everything else is optional.

### 16.2 Sources

Four dependency source kinds (§6.7), in order of typical preference:

- **Registry** - HTTP endpoint serving signed tarballs, matched by DNS
  prefix via `[registries]`.
- **Git** - clone and check out a tag, branch, or rev.
- **Local path** - for side-by-side development of related projects.
- **URL tarball** - plain archive with mandatory sha256.

No source kind is privileged; all four interoperate.

### 16.3 Lockfile

`project.lock` is a TOML file capturing the exact resolution of every
transitive dependency: project identifier, concrete source, and source
tree sha256. Checked into version control for reproducible builds.

### 16.4 Version selection

A dependency declares a version **requirement** in one of two spellings, and
there is no third:

| Spelling | Meaning |
|---|---|
| `x.y.z`, or `=x.y.z` | Exactly that version |
| `^x.y.z` | That version or any later one |

A bare literal pins, because a manifest that names a version and gets a
different one is a surprise nobody asked for. `^` opts into anything newer,
with no upper bound: a ceiling would be a guess about code that has not been
written yet, and `project.lock` is where a reproducible graph is recorded.

The resolver picks the highest available version that satisfies every
consumer's requirement, so a pin and a floor on the same dependency resolve
only when the pinned version also clears the floor. The selected graph is
pinned by `project.lock`; `--locked` rejects drift instead of selecting a newer
version.

Prerelease versions participate in SemVer precedence but are selected only by a
requirement that itself names a prerelease of the same `x.y.z`: `^1.2.0` never
resolves to `1.3.0-rc.1`, and neither does `^1.2.0-rc.1`. Build metadata is
retained in published versions and lockfiles but does not change resolution
precedence.
### 16.5 Caches

Package source trees are content-addressed under
`~/.gossamer/cache/pkg/<sha256>/source/`, overridden by `GOS_CACHE_DIR`.
Frontend caches follow `GOSSAMER_CACHE_DIR`, then the platform XDG/user cache
location. Native objects live in the user cache's `ir-cache/`, shared by
every project and keyed by the IR each was compiled from; the builds
`gos run` starts live in a project's `.gos-cache/run/`, or the user cache's
`run/` for a file outside any project. These cache
locations are performance details and may be removed with `gos clean`. Use
`gos cache` to inspect every active root and `gos cache --prune` to remove
entries unused for 30 days (`GOS_CACHE_MAX_AGE_DAYS`) or beyond the
`GOS_CACHE_MAX_BYTES` total budget (20 GiB by default) and the per-class
`GOS_CACHE_<CLASS>_MAX_BYTES` caps, least recently used first. Build commands
apply the same policy to the shared roots on their own, in the background at
idle CPU and disk priority and at most once a day, recording the last trim in the user cache's `trim.txt`;
`GOS_CACHE_TRIM` sets how often (`never`, `always`, or an interval such as
`30m`, `12h`, or `7d`), and `gos cache --trim` trims at once. A trim leaves
package sources to `gos clean`. Neither a trim nor a prune removes a
directory a running `gos` builds in or reads from. Objects compiled from `[native]` sources live under
`.gos-cache/native/`, and `gos clean --native` removes only those.
`gos clean --all` also clears Rust-binding builds (`--bindings` alone),
package sources, and legacy build artifacts.

### 16.6 Subcommands

- `gos init` - create `project.toml` in the current directory.
- `gos new NAME` - scaffold a new project directory.
- `gos add ID[@VERSION]` - add a dependency entry.
- `gos remove ID` - remove a dependency entry.
- `gos build` - compile the current project.
- `gos run` - run the current project on the VM; `--native` builds and runs its native executable.
- `gos test` - run the project's tests on the VM; `--native` builds each unit's
  tests and doc tests into one native executable and runs them from it, each
  test in a goroutine of its own, with the same report.
- `gos fetch` - resolve and download (but do not build) all deps.
- `gos update` - update deps within their declared ranges.
- `gos tidy` - parse project sources, remove direct project dependencies not
  referenced by a string-quoted project import, and canonicalize manifest
  ordering. Rust bindings are retained independently.
- `gos cache` - show cache classes and roots; `--path` prints paths only and
  `--prune` applies retention policy (`--dry-run` reports without deletion).
- `gos bindgen --c HEADER` - write Gossamer declarations for a C header
  (§12.3).
- `gos vendor` - copy deps into `./vendor/`.
- `gos doc` - generate HTML documentation.

Every subcommand takes `--features a,b` and `--no-default-features`
(§6.4).

### 16.7 Reproducibility

`gos build --reproducible` produces a bit-identical artifact across clean
builds when all of the following inputs are fixed:

- Toolchain version.
- Target triple.
- Source file contents (current project plus all lockfile entries).
- Build flags (release/debug, features).
- Linker and external tool versions.
- The reproducibility environment, including `SOURCE_DATE_EPOCH`.

Default builds prioritize host optimization and fast incremental reuse and are
not a universal bit-identity contract. Cranelift JIT code is an in-process
execution detail, not a reproducible artifact.

### 16.8 Registries (optional)

A registry is a plain HTTP service that maps `/v1/<project-id>/<version>`
to a signed tarball plus metadata. Any party may run one. Projects
opt in by listing the registry's DNS prefix in `[registries]`:

```toml
[registries]
"acme.dev" = "https://registry.acme.dev/v1"
```

No central registry is shipped with the toolchain and none is required
to use Gossamer. A project whose dependencies are all git or path
sources is a fully supported, registry-free setup.

The index supplies availability metadata only. A registry tarball must carry a
valid Ed25519 signature, and its advertised publisher key must match either an
existing `project.lock` pin or a root-manifest `[trusted-publishers]` binding.
The first index response alone must never establish publisher identity.

---

## 17. Versioning and compatibility

### 17.1 Language version and compatibility

- `gossamer-version` in the manifest states which toolchain a project is
  written against, spelled the way the release tag is. A bare version - or an
  explicit `=` - names that toolchain and no other; a `^` version names it as a
  floor and accepts every later one. `gossamer-version = "v0.55.0"` pins;
  `gossamer-version = "^v0.55.0"` does not. The leading `v` is optional on both.
  `edition` is Rust's spelling and is rejected by name.
- The field is optional. A toolchain the requirement does not accept is
  rejected by name, so a missing surface is reported against the manifest
  rather than the source that uses it. `gos new` scaffolds a `^` floor,
  because a project should not stop building at the next release unless its
  author asked for that.
- One toolchain has one source language: there is no edition selector, and no
  two projects built by the same `gos` see different semantics.
- Experimental syntax may change between versions, but it must be reported as
  Experimental by `gos feature-status` before it is accepted.

`iter::range`, `range_inclusive`, `map`, `filter`, `take`, `skip`,
`enumerate`, `chain`, and `zip` produce linear `Iterator<T>` state. `fold`,
`any`, `all`, `find`, `count`, `sum`, and `collect` consume that state once.
Adapters pull only on terminal demand, and `any`, `all`, `find`, `take`, and
`zip` stop as soon as their result is decided. A program that needs to
materialize an iterator uses `iter::collect`; a collection that already
holds its values traverses through its own methods (`xs.map(f)`, `xs.sum()`).

### 17.2 Standard library compatibility

- Stable entries retain their canonical module path, callable signature,
  observable error/result shape, and documented resource limits throughout a
  compatible toolchain line.
- Adding an optional field, method, error variant, or capability to an
  Experimental entry is not a Stable compatibility guarantee.
- Removing, renaming, or weakening a Stable entry requires a new major
  version. A Stable entry being replaced is first Deprecated: it keeps
  working, and a lint names the replacement, which `gos check --fix` applies.
- A Stable module's every manifest item is called by a fixture that runs on
  every tier, and at least one fixture asserts one of its error paths.
- A module's status is not inherited by undocumented implementation helpers;
  only manifest-listed paths are public contracts.

### 17.3 Project formats and generated artifacts

- `project.toml` and `project.lock` are versioned public formats. A compatible
  toolchain must either read an older supported version losslessly or reject
  it with an actionable migration diagnostic; it must not silently reinterpret
  a pin, registry identity, or build setting.
- Lockfile source pins, checksums, and publisher keys are integrity data. A
  compatible toolchain must preserve them byte-for-byte unless an explicit
  update operation changes them.
- Bindings, generated ABI declarations, diagnostics codes, and target triples
  are versioned outputs. Stable consumers may depend on documented names and
  machine-readable shapes, not on incidental formatting or allocation layout.

### 17.4 Toolchain and target policy

- Patch releases fix defects without changing Stable language or library
  semantics. Minor releases may add Stable surface but cannot break existing
  Stable programs in a supported edition/target pair.
- The supported-target matrix is published with each release. A target absent
  from that matrix is Experimental even when it happens to compile.
- `gos build --release` must fail when Stable code cannot be lowered by the
  selected release backend; it must not silently substitute an interpreter or
  alternate execution tier.

### 17.5 Declined features

The features below are **permanently declined**, not planned or deferred.
They are recorded here so their absence reads as a decision rather than a
gap, and so a proposal to add one starts from the stated reason. Each is
rejected where it is written with a diagnostic naming the alternative:
`GP0061` for a declined spelling, `GT0095` for a blanket impl, and a
`GR0001` whose help names `Option` for `nil`.

Power, but not complexity: a feature earns its place by making correct
code the shortest code, without adding a second spelling of an existing
idiom, a new type-system theory, or machinery the reader cannot see.

**Concurrency and control flow**

- **`async` / `await`.** Function coloring, `Send`/`'static`/`Pin`
  obligations, and runtime fragmentation are the most-documented regret
  surface in both Rust and Python. Goroutines and channels (§8) cover the
  same ground with no colored functions.
- **Detached goroutines (`go expr`).** A goroutine nothing joins can outlive
  the code that started it and lose its failure. `spawn(|| expr)` inside a
  `cohort { }` (or `main`) is the one way to start one, and `GP0061` carries
  that rewrite for `gos check --fix`.
- **`panic` / `recover` at function level.** A panic is a violated
  invariant; recoverable failure is `Result` (§9). Containment is the
  goroutine boundary (§8.5).
- **Exceptions, `throw` / `try` / `catch`.** Same reason, plus invisible
  control flow at every call site.

**Types and the type system**

- **Lifetimes, a borrow checker, and the `move` keyword.** The most-cited
  Rust learning obstacle. Deterministic reference counting plus `arena { }`
  is the memory model (§7); the lexical `&mut` check (§7.5) is the
  intended ceiling.
- **`dyn Trait` and trait objects.** Object-safety rules, vtable variance,
  and years of repair work on return-position trait methods. Enums cover
  the heterogeneous cases (§3.11); the `Fn` callable stays the one carved-out
  fat pointer, because callbacks genuinely need it.
- **GATs, higher-kinded types, specialization, blanket impls.** This is the
  machinery behind "the language is getting too complex". Associated types
  without GATs (§3.8) is the stopping point.
- **General union types.** Full unions wreck inference; `Result<T, E>` plus
  exhaustive `match` is the shape that pays.
- **Full units of measure.** Admired for over a decade and copied by no
  one. The opaque-alias subset captures the real-world wins.
- **Nil, zero-value initialization, untyped error interfaces, inheritance.**
  These are the recurring complaints about the languages Gossamer replaces.

**Metaprogramming**

- **User macros, procedural or declarative.** `comptime` plus `codegen`
  (§14, `lang::comptime`) is the metaprogramming bet: no
  hygiene problem, no separate codegen language. The macro set is fixed
  (§14).
- **Type providers.** Compile-time network dependencies break hermetic
  builds. `comptime` over checked-in files is the deterministic subset.

**Syntax**

- **Comprehensions.** A second spelling of `filter().map()`.
- **Computation expressions / generic monad syntax.** `?`, goroutines, and
  `|>` cover the concrete cases without the abstraction.
- **Scope functions (`let` / `run` / `with` / `apply` / `also`).** Five
  interchangeable spellings with documented team confusion. A method chain
  is one mechanism with an explicit receiver (§4.6).
- **Context parameters and implicit receivers.** Implicitness is the cost
  center.
- **Push-style function iterators.** Pull-style `next()` is strictly
  easier to reason about and to stop early (§10.4).

---

## Appendix A - Differences from Go

1. No `nil`. All absence goes through `Option`.
2. No implicit zero-value for function types.
3. No interfaces in Go's sense - traits with explicit `impl`.
4. No `iota` - use `const` or an enum with explicit discriminants.
5. No type switch `x.(type)` - use `match` on an enum whose variants carry
   the alternatives.
6. No labeled `goto`.
7. Semicolons are allowed only as same-line statement separators; trailing
   semicolons are invalid.
8. Visibility by `pub`, not by capitalization.
9. Generics syntax is `<T>`, not `[T]`.

## Appendix B - Differences from Rust

1. No lifetimes (automatic memory management removes the need).
2. No borrow checker (automatic memory management removes the need).
3. `impl Drop` makes a type a shared handle: `let b = a` shares one value,
   and `drop` runs once, when the last reference goes (§7.6). Rust moves a
   `Drop` value and drops it at its owner's scope end.
4. No `Box<T>` / `Rc<T>` / `Arc<T>` - values are reference counted by the
   runtime; a `&mut T` is a lexical view that cannot cross a goroutine
   boundary (§3.4).
5. No shared `&T`: a parameter is `T` or `&mut T`, and a binding holds a
   value of its own (§3.4).
6. No `async`/`await` - goroutines replace the entire async story.
7. No user macros. The built-in call names are ordinary calls, spelled
   without a `!`.
8. `select`, `defer`, `cohort`, `arena`, and `comptime` added, each as
   a contextual word rather than a reserved keyword (§2.4). `spawn` is a
   prelude call name and, being the one way to start a goroutine, is one
   nothing may declare (GR0020).
9. **Forward pipe `|>`** (left-associative). A bare step takes the piped
   value as its only argument; a step that writes arguments is a closure
   whose parameter is the slot the value fills. See §4.6. Rust has no
   pipe operator; Gossamer adds it as a first-class part of the grammar.
10. **Free-function combinator surface in stdlib.** `std::iter`,
    `std::option`, and `std::result` ship free-function chaining APIs
    (see §10.4-§10.4b) alongside the method surface that every
    collection and iterator carries, so the same operation reads the
    same way whether it is chained from a receiver or piped.

## Appendix C - Go features not ported

- `iota` (use `enum` discriminants).
- Embedded structs with method promotion (use explicit delegation or
  traits with default methods).
- `panic`/`recover` at function level. A panic is contained by the
  goroutine that raised it, and `spawn(f).join()` reports it as an
  `Err` (§8.5); recoverable failure is `Result` (§9).
- Init functions run by import order - a program calls whatever setup it
  needs from `main`; a `fn init` is an ordinary function.
- Untyped constants with arbitrary precision - literal constants have
  a default type and are coerced at use sites; infinite-precision
  compile-time arithmetic is not performed beyond what LLVM/Cranelift
  offer.
- `goto` - omitted.

---

*End of Gossamer specification (draft).*
