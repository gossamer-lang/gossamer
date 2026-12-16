//! What a linked binary carries: a release build keeps no exception table of
//! a function the link dropped, and a `-g` build's line table names the
//! Gossamer source it was built from, each function at the file and line it
//! was written at.
#![cfg(target_os = "linux")]

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

fn gos_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_gos"))
}

/// Section flag: the section's bytes are an `Elf64_Chdr` and a zlib stream.
const SHF_COMPRESSED: u64 = 0x800;

/// The named sections of an ELF64 little-endian file: name, flags, bytes.
fn sections(file: &[u8]) -> Vec<(String, u64, Vec<u8>)> {
    let u16_at = |at: usize| u16::from_le_bytes(file[at..at + 2].try_into().unwrap());
    let u32_at = |at: usize| u32::from_le_bytes(file[at..at + 4].try_into().unwrap());
    let u64_at = |at: usize| u64::from_le_bytes(file[at..at + 8].try_into().unwrap());
    assert_eq!(&file[..4], b"\x7fELF", "not an ELF file");
    let table = u64_at(0x28) as usize;
    let count = u16_at(0x3c) as usize;
    let names = u16_at(0x3e) as usize;
    let header = |index: usize| table + index * 64;
    let data = |index: usize| {
        let at = u64_at(header(index) + 24) as usize;
        let size = u64_at(header(index) + 32) as usize;
        // `SHT_NOBITS` occupies no file bytes.
        if u32_at(header(index) + 4) == 8 {
            Vec::new()
        } else {
            file[at..at + size].to_vec()
        }
    };
    let strings = data(names);
    (0..count)
        .map(|index| {
            let start = u32_at(header(index)) as usize;
            let end = strings[start..].iter().position(|b| *b == 0).unwrap() + start;
            let name = String::from_utf8_lossy(&strings[start..end]).into_owned();
            (name, u64_at(header(index) + 8), data(index))
        })
        .collect()
}

fn section(file: &[u8], wanted: &str) -> Option<Vec<u8>> {
    let (_, flags, bytes) = sections(file)
        .into_iter()
        .find(|(name, ..)| name == wanted)?;
    if flags & SHF_COMPRESSED == 0 {
        return Some(bytes);
    }
    let mut out = Vec::new();
    flate2::read::ZlibDecoder::new(&bytes[24..])
        .read_to_end(&mut out)
        .expect("inflate a compressed section");
    Some(out)
}

fn build(dir: &Path, name: &str, source: &str, flags: &[&str]) -> Vec<u8> {
    std::fs::write(dir.join(format!("{name}.gos")), source).expect("write program");
    let out_dir = format!("out-{name}");
    let file = format!("{name}.gos");
    let mut args = vec!["build"];
    args.extend_from_slice(flags);
    args.extend([file.as_str(), "--out-dir", out_dir.as_str()]);
    let output = Command::new(gos_bin())
        .current_dir(dir)
        .env("GOSSAMER_CACHE_DIR", dir.join("cache"))
        .args(&args)
        .output()
        .expect("spawn gos build");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::read(dir.join(out_dir).join(name)).expect("read the artifact")
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("gos-layout-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create scratch dir");
    dir
}

#[test]
fn a_release_build_drops_the_exception_tables_of_dropped_functions() {
    let dir = scratch("lsda");
    let binary = build(
        &dir,
        "hello",
        "fn main() {\n    println(\"hello\")\n}\n",
        &["--release"],
    );
    let tables = section(&binary, ".gcc_except_table").map_or(0, |bytes| bytes.len());
    // The runtime carries thousands of tables; a hello world reaches a few
    // dozen functions that have one.
    assert!(tables < 128 * 1024, ".gcc_except_table is {tables} bytes");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_debug_info_build_has_a_line_table_for_the_gossamer_source() {
    let dir = scratch("dwarf");
    let source =
        "fn inner() -> i64 {\n    40 + 2\n}\n\nfn main() {\n    println(\"{}\", inner())\n}\n";
    for flags in [&["-g"][..], &["-g", "--release"][..]] {
        let binary = build(&dir, "lines", source, flags);
        let lines = section(&binary, ".debug_line").expect("a .debug_line section");
        assert!(
            lines
                .windows(b"lines.gos\0".len())
                .any(|w| w == b"lines.gos\0"),
            "{flags:?}: the line table names no Gossamer file"
        );
        let _ = std::fs::remove_dir_all(dir.join("out-lines"));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every function a binary's debug info declares, as `(name, file, line)`
/// with `file` the full path, and every `(file, line)` its line table names.
type DebugLines = (
    Vec<(String, String, u64)>,
    std::collections::BTreeSet<(String, u64)>,
);

fn debug_lines(binary: &[u8]) -> DebugLines {
    use gimli::{EndianSlice, RunTimeEndian};
    let load = |id: gimli::SectionId| -> Result<std::borrow::Cow<'_, [u8]>, gimli::Error> {
        Ok(section(binary, id.name())
            .map_or(std::borrow::Cow::Borrowed(&[][..]), std::borrow::Cow::Owned))
    };
    let owned = gimli::DwarfSections::load(load).expect("load debug sections");
    let dwarf = owned.borrow(|bytes| EndianSlice::new(bytes, RunTimeEndian::Little));
    let text = |value: gimli::AttributeValue<EndianSlice<'_, RunTimeEndian>>,
                unit: &gimli::Unit<EndianSlice<'_, RunTimeEndian>>| {
        dwarf
            .attr_string(unit, value)
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let mut functions = Vec::new();
    let mut rows = std::collections::BTreeSet::new();
    let mut units = dwarf.units();
    while let Some(header) = units.next().expect("read a unit header") {
        let unit = dwarf.unit(header).expect("read a unit");
        let Some(program) = unit.line_program.clone() else {
            continue;
        };
        let file_path = |index: u64| -> String {
            let header = program.header();
            let Some(file) = header.file(index) else {
                return String::new();
            };
            let name = text(file.path_name(), &unit);
            if name.starts_with('/') {
                return name;
            }
            let dir = file
                .directory(header)
                .map(|dir| text(dir, &unit))
                .unwrap_or_default();
            // A relative directory is relative to the unit's build folder.
            if dir.starts_with('/') {
                format!("{dir}/{name}")
            } else {
                let base = unit
                    .comp_dir
                    .map(|dir| dir.to_string_lossy().into_owned())
                    .unwrap_or_default();
                format!("{base}/{dir}/{name}")
            }
        };
        let mut entries = unit.entries();
        while let Some((_, entry)) = entries.next_dfs().expect("walk the entries") {
            if entry.tag() != gimli::DW_TAG_subprogram {
                continue;
            }
            let attr = |at| entry.attr_value(at).ok().flatten();
            let (Some(name), Some(gimli::AttributeValue::FileIndex(file)), Some(line)) = (
                attr(gimli::DW_AT_name),
                attr(gimli::DW_AT_decl_file),
                attr(gimli::DW_AT_decl_line).and_then(|v| v.udata_value()),
            ) else {
                continue;
            };
            functions.push((text(name, &unit), file_path(file), line));
        }
        let mut walk = program.clone().rows();
        while let Some((_, row)) = walk.next_row().expect("read a line row") {
            if let Some(line) = row.line() {
                rows.insert((file_path(row.file_index()), line.get()));
            }
        }
    }
    (functions, rows)
}

/// The one-based line of the first line of `source` that contains `text`.
fn line_of(source: &str, text: &str) -> u64 {
    source
        .lines()
        .position(|line| line.contains(text))
        .map_or_else(
            || panic!("`{text}` is not in the source"),
            |index| index as u64 + 1,
        )
}

#[test]
fn a_debug_info_build_places_each_function_in_the_file_and_at_the_line_it_was_written() {
    let dir = scratch("dwarf-files");
    // Two packages each hold a `src/lib.gos`; a compile-time constant ahead
    // of the dependency's methods changes the length of the text it folds.
    let dep = r"/// Ten, counted while compiling.
pub const SCALE: i64 = comptime {
    let mut s = 0
    for _ in 0..10 {
        s += 1
    }
    s
}

pub struct Acc {
    total: i64
}

impl Acc {
    pub fn new() -> Acc { Acc { total: 0 } }

    pub fn add(&mut self, n: i64) -> i64 {
        self.total += n * SCALE
        self.total
    }
}
";
    let lib = "/// Twice `n`.\npub fn twice(n: i64) -> i64 {\n    n * 2\n}\n";
    let main = "use {dep, lib}\n\nfn main() {\n    let mut acc = dep::Acc::new()\n    println(f\"{acc.add(lib::twice(2))}\")\n}\n";
    let write = |path: &str, text: &str| {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).expect("create a folder");
        std::fs::write(path, text).expect("write a file");
    };
    write(
        "dep/project.toml",
        "[project]\nid = \"example.com/dep\"\nversion = \"0.1.0\"\n",
    );
    write("dep/src/lib.gos", dep);
    write(
        "app/project.toml",
        "[project]\nid = \"example.com/app\"\nversion = \"0.1.0\"\n\n[dependencies]\n\"example.com/dep\" = { path = \"../dep\" }\n",
    );
    write("app/src/lib.gos", lib);
    write("app/src/main.gos", main);
    let output = Command::new(gos_bin())
        .current_dir(dir.join("app"))
        .env("GOSSAMER_CACHE_DIR", dir.join("cache"))
        .args(["build", "-g", "--out-dir", "out"])
        .output()
        .expect("spawn gos build");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let binary = std::fs::read(dir.join("app/out/app")).expect("read the artifact");
    let (functions, rows) = debug_lines(&binary);
    let declared = |suffix: &str| {
        functions
            .iter()
            .find(|(name, ..)| name.ends_with(suffix))
            .map_or_else(
                || panic!("no function `{suffix}` in {functions:?}"),
                |(_, file, line)| (file.clone(), *line),
            )
    };
    let (file, line) = declared("Acc::add");
    assert!(
        file.ends_with("dep/src/lib.gos"),
        "Acc::add is filed under {file}"
    );
    assert_eq!(line, line_of(dep, "pub fn add"));
    let (file, line) = declared("twice");
    assert!(
        file.ends_with("app/src/lib.gos"),
        "twice is filed under {file}"
    );
    assert_eq!(line, line_of(lib, "pub fn twice"));
    let (file, line) = declared("main");
    assert!(
        file.ends_with("app/src/main.gos"),
        "main is filed under {file}"
    );
    assert_eq!(line, line_of(main, "fn main"));
    let added = line_of(dep, "self.total += n * SCALE");
    assert!(
        rows.iter()
            .any(|(file, line)| file.ends_with("dep/src/lib.gos") && *line == added),
        "no line row at dep/src/lib.gos:{added}: {rows:?}"
    );
    let main_lines = main.lines().count() as u64;
    let stray: Vec<_> = rows
        .iter()
        .filter(|(file, line)| file.ends_with("app/src/main.gos") && *line > main_lines)
        .collect();
    assert!(stray.is_empty(), "rows past the end of main.gos: {stray:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
