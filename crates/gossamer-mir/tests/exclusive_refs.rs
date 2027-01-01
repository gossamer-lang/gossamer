#![allow(missing_docs)]

// `&mut` parameters are exclusive unless the function, or one it calls, can use
// a closure, a shared handle, or a `static mut`.

mod common;

use common::lower;
use gossamer_mir::exclusive_refs::bodies_with_exclusive_refs;

fn holds(source: &str, func: &str) -> bool {
    let (bodies, tcx) = lower(source);
    assert!(
        bodies.iter().any(|body| body.name == func),
        "no body named {func}: {:?}",
        bodies.iter().map(|body| &body.name).collect::<Vec<_>>()
    );
    bodies_with_exclusive_refs(&bodies, &tcx).contains(func)
}

const PLAIN: &str = r"
struct Grid {
    cells: Vec<i64>
    width: i64
}

fn bump(grid: &mut Grid, at: i64) {
    grid.cells[at] += grid.width
}

fn sweep(grid: &mut Grid) {
    for i in 0..grid.cells.len() { bump(grid, i) }
}

fn depth(grid: &mut Grid, n: i64) -> i64 {
    if n == 0 { return grid.width }
    grid.width += 1
    depth(grid, n - 1)
}

fn main() {
    let mut grid = Grid { cells: #[1, 2, 3], width: 3 }
    sweep(&mut grid)
    println(depth(&mut grid, 2))
}
";

#[test]
fn a_function_of_plain_data_has_exclusive_references() {
    assert!(holds(PLAIN, "bump"));
    assert!(holds(PLAIN, "sweep"));
}

#[test]
fn a_recursive_function_of_plain_data_has_exclusive_references() {
    assert!(holds(PLAIN, "depth"));
}

const CLOSURES: &str = r"
fn apply(xs: &mut Vec<i64>, f: Fn(i64) -> i64) {
    xs[0] = f(xs[0])
}

fn through(xs: &mut Vec<i64>) {
    apply(xs, |x| x + 1)
}

fn quiet(xs: &mut Vec<i64>) {
    xs[0] += 1
}

fn main() {
    let mut xs = #[1, 2]
    through(&mut xs)
    quiet(&mut xs)
    println(xs[0])
}
";

#[test]
fn a_function_that_can_run_a_closure_has_none() {
    assert!(!holds(CLOSURES, "apply"));
    assert!(!holds(CLOSURES, "through"));
    assert!(holds(CLOSURES, "quiet"));
}

const HANDLES: &str = r"
struct Log {
    lines: Vec<String>
}

impl Drop for Log {
    fn drop(&mut self) {}
}

fn note(count: &mut i64, log: Log) {
    *count += log.lines.len()
}

fn main() {
    let log = Log { lines: #[] }
    let mut count = 0
    note(&mut count, log)
    println(count)
}
";

#[test]
fn a_function_holding_a_shared_handle_has_none() {
    assert!(!holds(HANDLES, "note"));
}

const STATICS: &str = r"
static mut TOTAL: i64 = 0

fn add(n: &mut i64) {
    *n += unsafe { TOTAL }
}

fn plain(n: &mut i64) {
    *n += 1
}

fn main() {
    let mut n = 1
    add(&mut n)
    plain(&mut n)
    println(n)
}
";

#[test]
fn a_program_with_a_mutable_static_has_none() {
    assert!(!holds(STATICS, "add"));
    assert!(!holds(STATICS, "plain"));
    assert!(!holds(LENT_STATIC, "grow"));
}

const LENT_STATIC: &str = r"
static mut ITEMS: Vec<i64> = #[]

fn grow(xs: &mut Vec<i64>) {
    xs.push(1)
}

fn main() {
    unsafe { grow(&mut ITEMS) }
    println(unsafe { ITEMS.len() })
}
";

const MUTUAL_TYPES: &str = r"
struct Node {
    step: Fn(i64) -> i64
    links: Vec<Link>
}

struct Link {
    weight: i64
    nodes: Vec<Node>
}

fn count_nodes(total: &mut i64, node: Node) {
    *total += node.links.len()
}

fn count_links(total: &mut i64, link: Link) {
    *total += link.weight
}

fn main() {
    let node = Node { step: |x| x + 1, links: #[] }
    let link = Link { weight: 2, nodes: #[node] }
    let mut total = 0
    count_nodes(&mut total, node)
    count_links(&mut total, link)
    println(total)
}
";

#[test]
fn types_that_contain_each_other_are_not_plain_when_one_has_a_closure() {
    assert!(!holds(MUTUAL_TYPES, "count_nodes"));
    assert!(!holds(MUTUAL_TYPES, "count_links"));
}
