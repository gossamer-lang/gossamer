# Gossamer

[![CI](https://github.com/gossamer-lang/gossamer/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/gossamer-lang/gossamer/actions/workflows/ci.yml)

**A fast, expressive, statically typed language built for correctness, performance, and developer velocity.**

Rust-inspired correctness and expressive types. Go-style concurrency. Automatic memory management. Python-like iteration speed.

Gossamer combines native compilation, an interactive REPL, and interpreted execution in one language — without sacrificing consistency between them.

[Documentation](https://gossamer-lang.org) · [Try it online](https://gossamer-lang.org/playground/) · [Take the tour](https://gossamer-lang.org/tour/)
 
## Trustworthy (Stable, Secure, Correct)

* Strong static typing, exhaustive pattern matching, Rust like error handling

* Conservative borrow checking, checked references, automatic deterministic memory management.

* Structured concurrency: spawned work cannot silently outlive owning scope.

* Bit-identical semantics across VM, JIT, and native compilation.

* Backed against in-house [correctness benchmarking](https://danpozmanter.github.io/BreakBench/).

## Performant (Speed, Efficient, Scalable)

* Compiles to optmizied native code.

* In-process JIT compilation for interpreted code where beneficial.

* Efficient runtime and data structures, no tracing garbage collector.

* Automatic deterministic memory management with checked regions.

* Small and portable native binaries.

* Backed against third party [performance benchmarking](https://github.com/kostya/LangArena).

## Ergonomic (Concise, Expressive, Understandable, Fast Iteration)

* Run code immediately.

* Interactive REPL.

* Tools like `gos serve` and `gos watch` for fast local development.

* Algebraic data types, exhaustive pattern matching, traits, and generics.

* Concise syntax, closures, forward pipes, and keyword arguments.

* Compile time evaluation and reflection.

* Function and imperative programming styles together.

* Broad standard library and first class language org supported library ecosystem.

## Quick Look

```gossamer
fn double(x: i64) -> i64 { x * 2 }
fn add(a: i64, b: i64) -> i64 { a + b }

let result = 3 |> double |> |v| add(10, v)
println(f"answer: {result}")
```

Structured concurrency:

```gossamer
use std::errors

fn fetch(name: String) -> Result<String, errors::Error> { Ok(name) }

fn gather() -> Result<(), errors::Error> {
    cohort {
        let a = spawn(|| fetch("one"))
        let b = spawn(|| fetch("two"))
        println("{} {}", a.join()??, b.join()??)
    }
}

fn main() {
    println("{:?}", gather())
}
```
## Example Project

Real and usable today:

[Waftty](https://github.com/danpozmanter/waftty) — a low-resource, high-performance terminal application built with Gossamer.

## Get Started

```sh
gos run hello.gos             # Run immediately
gos                              # Interactive REPL
gos test .                       # Run tests
gos build --release hello.gos # Optimized native binary
```

See the [installation guide](https://gossamer-lang.org/docs/install/).

## Contributing

See [`CONTRIBUTING.md`](CONTRIBUTING.md) for details on Github Issues, 
PRs, and the LLM policy.

## Explore

- [Language Tour](https://gossamer-lang.org/tour/)
- [Playground](https://gossamer-lang.org/playground/)
- [Documentation](https://gossamer-lang.org/docs/)
- [Language Specification](SPEC.md)
- [Standard Library](https://gossamer-lang.org/docs/stdlib/)
- [Supported Platforms](https://gossamer-lang.org/docs/supported_targets/)
- [Editor Support](https://github.com/gossamer-lang/gossamer-editor-support)

## Status

Pre-1.0 - under active development but stabilizing.

## License

Licensed under Apache-2.0. See [`LICENSE`](LICENSE).
