/// Unit name and line-start offsets registered by [`set_source_positions`].
static SOURCE_POSITIONS: std::sync::RwLock<Option<SourcePositions>> = std::sync::RwLock::new(None);

/// Where each line of a compiled unit begins, and which file each region of
/// the unit was read from.
///
/// A project is compiled as one assembled unit, but a panic report names the
/// file a function was written in and the line within that file. Resolving
/// through the region's own file also keeps a module's generated code - and
/// so its cached object - independent of edits to the files assembled around
/// it.
#[derive(Debug, Clone, Default)]
pub struct SourcePositions {
    /// Every file the unit was assembled from; the unit itself is the first.
    files: Vec<SourceFile>,
    regions: Vec<SourceRegion>,
}

/// One file a unit was assembled from. Two packages may each hold a file
/// reported by the same name (`src/lib.gos`), so a file is told apart by its
/// directory and name together.
#[derive(Debug, Clone, Default)]
struct SourceFile {
    name: String,
    directory: String,
    text: SourceText,
}

/// The file, line, and column a unit offset was written at. `file` indexes
/// the table [`source_file`] reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceLocation {
    /// Index of the file in the registered table.
    pub file: usize,
    /// One-based line, or `0` in generated text.
    pub line: u32,
    /// One-based column in characters, or `0` in generated text.
    pub column: u32,
}

/// A file's text with the byte offset each of its lines begins at.
#[derive(Debug, Clone, Default)]
struct SourceText {
    text: String,
    line_starts: Vec<u32>,
}

impl SourceText {
    fn new(text: &str) -> Self {
        Self {
            text: text.to_string(),
            line_starts: line_starts(text),
        }
    }

    /// The one-based line and column of `offset`, the column counted in
    /// characters as the source map counts it.
    fn line_column(&self, offset: u32) -> (u32, u32) {
        // `partition_point` gives the count of line starts at or before the
        // offset, which is exactly the one-based line number.
        let line = self
            .line_starts
            .partition_point(|start| *start <= offset)
            .max(1);
        let start = self.line_starts[line - 1] as usize;
        let end = (offset as usize).clamp(start, self.text.len());
        let column = self
            .text
            .get(start..end)
            .map_or(end - start, |prefix| prefix.chars().count());
        (
            u32::try_from(line).unwrap_or(u32::MAX),
            u32::try_from(column + 1).unwrap_or(u32::MAX),
        )
    }
}

#[derive(Debug, Clone, Copy)]
struct SourceRegion {
    start: u32,
    end: u32,
    origin_start: u32,
    file: usize,
    /// False for text the toolchain generated, whose lines name no place a
    /// reader wrote.
    located: bool,
}

/// The byte offset each line of `text` begins at.
fn line_starts(text: &str) -> Vec<u32> {
    std::iter::once(0)
        .chain(
            text.bytes()
                .enumerate()
                .filter(|&(_, byte)| byte == b'\n')
                .map(|(offset, _)| u32::try_from(offset + 1).unwrap_or(u32::MAX)),
        )
        .collect()
}

impl SourcePositions {
    /// A table for the unit named `unit`, whose assembled text is `source`.
    #[must_use]
    pub fn new(unit: impl Into<String>, source: &str) -> Self {
        Self {
            files: vec![SourceFile {
                name: unit.into(),
                directory: String::new(),
                text: SourceText::new(source),
            }],
            regions: Vec::new(),
        }
    }

    /// Records that the unit was read from `path`, so its reported name
    /// resolves against the folder it is relative to.
    pub fn set_unit_path(&mut self, path: &str) {
        let unit = &mut self.files[0];
        unit.directory = name_root(path, &unit.name);
    }

    /// Records that the unit's bytes `start..end` were read from `file`,
    /// whose text is `file_source`, beginning at `origin_start`. A later
    /// region covering the same position wins, as a more deeply embedded
    /// file does in the source map. `file` is the name a report gives it and
    /// `path` where it was read from.
    pub fn add_region(
        &mut self,
        start: u32,
        end: u32,
        origin_start: u32,
        file: &str,
        path: &str,
        file_source: &str,
    ) {
        let directory = name_root(path, file);
        let index = self.file_index(file, &directory, file_source);
        self.push_region(start, end, origin_start, index, true);
    }

    /// Records that the unit's bytes `start..end` hold text the toolchain
    /// generated, reported as `file` with no line. Generated text differs
    /// from program to program, so a line within it would make a library's
    /// code, and its cached object, depend on the program it is built into.
    pub fn add_generated_region(&mut self, start: u32, end: u32, file: &str) {
        let index = self.file_index(file, "", "");
        self.push_region(start, end, 0, index, false);
    }

    /// The index of the file `name` in `directory`, added with the text
    /// `source` the first time it is named.
    fn file_index(&mut self, name: &str, directory: &str, source: &str) -> usize {
        if let Some(index) = self
            .files
            .iter()
            .skip(1)
            .position(|known| known.name == name && known.directory == directory)
        {
            return index + 1;
        }
        self.files.push(SourceFile {
            name: name.to_string(),
            directory: directory.to_string(),
            text: SourceText::new(source),
        });
        self.files.len() - 1
    }

    fn push_region(&mut self, start: u32, end: u32, origin_start: u32, file: usize, located: bool) {
        self.regions.push(SourceRegion {
            start,
            end,
            origin_start,
            file,
            located,
        });
    }

    /// The file and the one-based line and column a unit offset was written
    /// at.
    fn location(&self, offset: u32) -> SourceLocation {
        let (file, line, column) = if let Some(region) = self
            .regions
            .iter()
            .rev()
            .find(|region| offset >= region.start && offset < region.end)
        {
            if region.located {
                let text = &self.files[region.file].text;
                let (line, column) =
                    text.line_column(region.origin_start + (offset - region.start));
                (region.file, line, column)
            } else {
                (region.file, 0, 0)
            }
        } else {
            let (line, column) = self.files[0].text.line_column(offset);
            (0, line, column)
        };
        SourceLocation { file, line, column }
    }
}

/// The folder `name` is reported relative to, for a file read from `path`:
/// `path` with `name`'s parts taken off its end, made absolute. A name that
/// is not a suffix of the path is relative to the file's own folder.
fn name_root(path: &str, name: &str) -> String {
    let given = std::path::Path::new(path);
    let full = if given.is_absolute() {
        given.to_path_buf()
    } else {
        std::env::current_dir().map_or_else(|_| given.to_path_buf(), |cwd| cwd.join(given))
    };
    let root = if full.ends_with(name) {
        name.split('/')
            .try_fold(full.as_path(), |dir, _| dir.parent())
    } else {
        full.parent()
    };
    root.map_or_else(String::new, |dir| dir.to_string_lossy().into_owned())
}

/// Registers the position table codegen resolves MIR spans through. The
/// source map does not survive the frontend, so the driver hands over this
/// compact form before codegen runs.
pub fn set_source_positions(positions: SourcePositions) {
    let mut slot = SOURCE_POSITIONS
        .write()
        .expect("source-position table lock poisoned");
    *slot = Some(positions);
}

/// The file name and the one-based line and column for `offset`, or `None`
/// when no table has been registered for this build.
pub fn source_position(offset: u32) -> Option<(String, u32, u32)> {
    let slot = SOURCE_POSITIONS
        .read()
        .expect("source-position table lock poisoned");
    let positions = slot.as_ref()?;
    let at = positions.location(offset);
    Some((positions.files[at.file].name.clone(), at.line, at.column))
}

/// The file, line, and column for `offset`, or `None` when no table has been
/// registered for this build.
pub fn source_location(offset: u32) -> Option<SourceLocation> {
    let slot = SOURCE_POSITIONS
        .read()
        .expect("source-position table lock poisoned");
    Some(slot.as_ref()?.location(offset))
}

/// The reported name of file `index` of the registered table and the folder
/// that name is relative to (empty for generated text).
pub fn source_file(index: usize) -> Option<(String, String)> {
    let slot = SOURCE_POSITIONS
        .read()
        .expect("source-position table lock poisoned");
    let file = slot.as_ref()?.files.get(index)?;
    Some((file.name.clone(), file.directory.clone()))
}
