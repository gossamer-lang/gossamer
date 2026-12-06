# Gossamer examples

Starter programs first: each covers one topic a new user reaches for in
their first hour. Every file passes `gos check`, and the CLI integration
tests run them on the VM, the JIT, and the native build.

| File | Topic | Status |
|------|-------|--------|
| `hello_world.gos` | First program; `println` | runs |
| `input.gos` | Basic interactive input with `std::io` | runs |
| `web_server.gos` | HTTP/1.1 routed server over `std::http` | runs |
| `cli_args.gos` | Command-line argument parsing (`std::flag`) | runs |
| `file_io.gos` | File read / write - text + JSON | runs |
| `json_structs.gos` | Typed JSON: `json::decode::<T>` / `json::encode`, serde attributes, `sort: true` | runs |
| `json_dynamic.gos` | Untyped JSON: `json::parse`, `get` / `at` / `pointer` / `entries`, `to_value` | runs |
| `toml_demo.gos` | TOML: typed `toml::decode::<T>` / `toml::encode`, `toml::parse`, text converters | runs |
| `yaml_demo.gos` | YAML: typed `yaml::decode::<T>` / `yaml::encode`, multi-document streams | runs |
| `http_client.gos` | HTTP client / REST call | runs (pair with `web_server.gos`) |
| `data_structures.gos` | Lists, maps, sets from `std::collections` | runs |
| `control_flow.gos` | Loops + conditionals + match (pure syntax) | runs |
| `errors.gos` | `Result<T, E>` + `?` + `std::errors::wrap` | runs |
| `concurrency.gos` | Goroutines + channels - producer / consumer | runs (`gos` and `gos build`) |
| `go_spawn.gos` | Goroutines without channels - fan-out sketch | runs and builds natively |
| `function_piping.gos` | `|>` forward-pipe: composing free functions | runs |
| `semicolon_separators.gos` | Optional same-line statement separators | runs |
| `grep.gos` | Simple Unix-style CLI tool | runs (reads stdin) |
| `testing.gos` | `#[test]` harness + `std::testing` | runs via `gos test` |
| `projects/web_service/` | Full project layout (`project.toml` + `src/`) - multi-endpoint HTTP service with unit tests | `cd` in and run `gos test` |

## More examples

| File | Topic |
|------|-------|
| `archive_zip.gos` | In-memory zip round trip (`std::archive::zip`) |
| `archive_zip_folders.gos` | One zip file per folder (`std::archive::zip`) |
| `big_numbers.gos` | Arbitrary-precision integers (`std::math::big`) |
| `binary_search.gos` | Binary search over a sorted array |
| `bubble_sort.gos` | Bubble sort |
| `caesar_cipher.gos` | Caesar cipher over code points |
| `cat.gos` | Concatenate files to stdout, reporting each failure |
| `collection_patterns.gos` | `Queue`, `Stack`, and `Deque` patterns |
| `compress_demo.gos` | Compression round trips (`std::compress`) |
| `const_generics.gos` | Const generics |
| `crypto_hashing.gos` | Cryptographic hashing (`std::crypto`) |
| `defer_cleanup.gos` | Block-scoped `defer` |
| `derive.gos` | `#[derive(...)]` and the derivable traits |
| `digit_sum.gos` | Digit sum and digital root |
| `edge_double_close.gos` | Closing a channel twice panics with a clear message |
| `edge_nan_propagation.gos` | NaN propagation in float arithmetic |
| `edge_stack_overflow.gos` | Runaway recursion reports `GX0008` |
| `encoding_codecs.gos` | Base64, hex, and other codecs (`std::encoding`) |
| `environment.gos` | Environment variables, arguments, working directory |
| `factorial.gos` | Factorial, recursive and iterative |
| `fibonacci.gos` | Fibonacci, recursive and iterative |
| `fizz_buzz.gos` | FizzBuzz |
| `fnv_hash.gos` | FNV-1a hashing with wrapping arithmetic |
| `gcd.gos` | Greatest common divisor |
| `generic_struct.gos` | Generic structs |
| `html_escape.gos` | HTML escaping and XML helpers |
| `http2_server.gos` | HTTP/2 cleartext (h2c) server |
| `http_diagnostics_transport.gos` | A readiness check over a loopback transport |
| `image_png_jpeg.gos` | PNG and JPEG encoding and decoding (`std::image`) |
| `json_derive_test.gos` | Typed JSON with no derive to write |
| `line_count.gos` | Count lines in text |
| `linked_list.gos` | A singly linked list as a recursive enum |
| `list_dir.gos` | List a directory as an aligned table |
| `map_hashable_keys.gos` | Map and Set keys: scalars, strings, tuples, structs |
| `mime_demo.gos` | Media types (`std::mime`) |
| `netip_demo.gos` | IP addresses and CIDR prefixes (`std::net::netip`) |
| `os_user_demo.gos` | User and group lookup (`std::os::user`) |
| `par_map_mandelbrot.gos` | Mandelbrot rows in parallel with `par_map` |
| `par_reduce_stats.gos` | Parallel reductions with `par_reduce` and `par_sum` |
| `prime_check.gos` | Primality by trial division |
| `range_sum.gos` | Sums, products, and maxima over ranges |
| `record_update.gos` | Copying fields from an existing struct |
| `regex.gos` | Regular expressions (`std::regex`) |
| `reverse_string.gos` | Reversing a string by scalar and by grapheme |
| `shapes.gos` | Traits: three shapes, one interface |
| `simd_lanes.gos` | Lane vectors (`Simd<T, N>`) |
| `simple_cli_args.gos` | Reading command-line arguments |
| `sleep_demo.gos` | Time and sleep (`std::time`) |
| `structured_concurrency.gos` | Cohorts and structured concurrency |
| `temperature.gos` | Small structs with methods |
| `top_level_statements.gos` | An entry file without `fn main` |
| `trait_bounds.gos` | Generic functions with trait bounds |
| `tuples.gos` | Tuples |
| `url_escape_demo.gos` | URL percent-encoding (`std::net::url`) |
| `uuid_demo.gos` | UUIDs (`std::uuid`) |
| `vec_literals.gos` | `#[...]` vectors and `[...]` arrays |
| `vowel_count.gos` | Count vowels and consonants |
| `word_count.gos` | Count words in a sentence |
| `wrapping_hash.gos` | Wrapping arithmetic (`+%`, `*%`) |
| `x509_private_ca_peer_verify.gos` | Verifying a peer against a private CA |

## Running

```sh
gos run examples/hello_world.gos
gos run examples/input.gos
gos run examples/web_server.gos &
curl 'http://localhost:8080/echo?msg=hi'
gos test examples/testing.gos

cd examples/projects/web_service
gos test           # no args - walks up to project.toml, scans src/
gos run src/main.gos
```

## Conventions

- File-level docstrings use `/* ... */` block comments. Block
  comments do not nest - the first `*/` closes the comment.
- Inline comments use `//`.
- Values go into text with `f"..."` (`f"{name}: {total:.2}"`). A template
  filled from several places uses `format` or `println` with `{}`
  placeholders. Neither builds text with `+` chains.
- No user-defined macros. Every `name!(...)` is a parse error, and a
  `!` after a compiler-known name is `GP0049`.
- Ordinary double-quoted string literals span multi-line
  without extra syntax.
