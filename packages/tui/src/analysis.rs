//! Breakdowns of a directory by file type and by age, computed from the tree.
//!
//! Every file under the directory is counted by its extension (and the extension's family:
//! video, archives, build output, …) and, per child of the directory, by how long ago it was
//! modified. Summarized directories (whose files were never listed, like a pruned `target/`)
//! cannot be split by type; they are counted apart, and by their newest modification for age.
//!
//! Large directories are analyzed on a worker thread (the result arrives as
//! [`crate::BackendEvent::Analysis`]); small ones synchronously.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use bclean_tree::{EntryKind, NodeFlags, NodeId, SizeMode, Tree};

/// Largest files kept per type, family, and age cell.
pub const LARGEST: usize = 40;
/// Children of the directory shown as rows of the age breakdown.
pub const AGE_ROWS: usize = 40;
/// Entries above which the analysis runs on a worker thread.
pub const BACKGROUND_ENTRIES: u64 = 150_000;

/// Age buckets: modified within the bound (seconds), the last one without a bound.
pub const AGE_BUCKETS: [(&str, Option<u64>); 6] = [
    ("< 1 day", Some(86_400)),
    ("< 1 week", Some(7 * 86_400)),
    ("< 1 month", Some(30 * 86_400)),
    ("< 3 months", Some(91 * 86_400)),
    ("< 1 year", Some(365 * 86_400)),
    ("older", None),
];

/// What an analysis was computed for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalysisKey {
    /// Tree generation.
    pub tree_gen: u64,
    /// The directory analyzed.
    pub dir: PathBuf,
    /// Apparent sizes instead of allocated.
    pub apparent: bool,
}

/// A file family: a broad kind of content.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Family {
    /// Movies and screen recordings.
    Video,
    /// Music and sound.
    Audio,
    /// Pictures and design files.
    Images,
    /// Compressed archives.
    Archives,
    /// Disk and virtual machine images.
    DiskImages,
    /// Documents, spreadsheets, text.
    Documents,
    /// Source code and configuration.
    Code,
    /// Compiler output, libraries, executables.
    Binaries,
    /// Databases and their journals.
    Databases,
    /// Logs.
    Logs,
    /// Fonts.
    Fonts,
    /// Anything else.
    Other,
    /// Directories whose files were never listed.
    Summarized,
}

impl Family {
    /// Every family, in display order.
    pub const ALL: [Self; 13] = [
        Self::Video,
        Self::Audio,
        Self::Images,
        Self::Archives,
        Self::DiskImages,
        Self::Documents,
        Self::Code,
        Self::Binaries,
        Self::Databases,
        Self::Logs,
        Self::Fonts,
        Self::Other,
        Self::Summarized,
    ];

    /// Display name.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Images => "images",
            Self::Archives => "archives",
            Self::DiskImages => "disk images",
            Self::Documents => "documents",
            Self::Code => "code & config",
            Self::Binaries => "build output & binaries",
            Self::Databases => "databases",
            Self::Logs => "logs",
            Self::Fonts => "fonts",
            Self::Other => "other",
            Self::Summarized => "folders not listed by file",
        }
    }

    /// The family of a lowercase extension.
    #[must_use]
    pub fn of(ext: &str) -> Self {
        match ext {
            "mp4" | "mov" | "mkv" | "avi" | "webm" | "m4v" | "wmv" | "flv" | "mpg" | "mpeg"
            | "3gp" | "mts" | "prores" => Self::Video,
            "mp3" | "wav" | "flac" | "aac" | "m4a" | "ogg" | "opus" | "aiff" | "aif" | "alac"
            | "caf" | "mid" | "logicx" => Self::Audio,
            "png" | "jpg" | "jpeg" | "gif" | "heic" | "heif" | "webp" | "tif" | "tiff" | "bmp"
            | "ico" | "icns" | "svg" | "psd" | "raw" | "cr2" | "cr3" | "nef" | "arw" | "dng"
            | "sketch" | "fig" | "ai" | "xcf" | "exr" | "avif" => Self::Images,
            "zip" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "7z" | "rar" | "zst" | "lz4" | "lzma"
            | "cab" | "jar" | "war" | "whl" | "crate" | "gem" | "nupkg" | "apk" | "ipa" | "xip"
            | "pkg" | "deb" | "rpm" => Self::Archives,
            "dmg" | "iso" | "img" | "vmdk" | "vdi" | "qcow2" | "vhd" | "vhdx" | "sparseimage"
            | "sparsebundle" | "hdd" | "raw-img" | "ova" | "ovf" | "box" => Self::DiskImages,
            "pdf" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "key" | "pages"
            | "numbers" | "txt" | "md" | "rtf" | "csv" | "tsv" | "odt" | "ods" | "epub" | "tex"
            | "parquet" | "ipynb" => Self::Documents,
            "rs" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "py" | "go" | "c" | "h" | "cc"
            | "cpp" | "hpp" | "java" | "kt" | "swift" | "m" | "mm" | "rb" | "php" | "cs"
            | "scala" | "ex" | "exs" | "erl" | "hs" | "lua" | "sh" | "zsh" | "fish" | "json"
            | "yaml" | "yml" | "toml" | "xml" | "html" | "css" | "scss" | "sql" | "nix"
            | "lock" | "vue" | "svelte" | "dart" | "zig" | "proto" | "graphql" | "map" => {
                Self::Code
            }
            "o" | "a" | "so" | "dylib" | "rlib" | "rmeta" | "d" | "dll" | "exe" | "class"
            | "wasm" | "pdb" | "bin" | "node" | "pyc" | "obj" | "lib" | "dSYM" | "dsym" | "pch"
            | "pcm" | "gch" | "bc" | "ll" | "incremental" | "dex" | "hmap" | "swiftmodule"
            | "swiftdoc" | "tbd" | "framework" | "app" => Self::Binaries,
            "db" | "sqlite" | "sqlite3" | "ldb" | "wal" | "shm" | "realm" | "mdb" | "kdbx"
            | "leveldb" | "rocksdb" | "sst" => Self::Databases,
            "log" | "trace" | "crash" | "ips" | "diag" | "out" => Self::Logs,
            "ttf" | "otf" | "woff" | "woff2" | "ttc" | "dfont" => Self::Fonts,
            _ => Self::Other,
        }
    }
}

/// Bytes and files of one type or family, with its largest files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TypeStat {
    /// `.ext`, `(no extension)`, or a family label.
    pub label: String,
    /// The extension's family (for extensions), or the family itself.
    pub family: Option<Family>,
    /// Bytes.
    pub bytes: u64,
    /// Files (or summarized directories).
    pub files: u64,
    /// Largest files (or summarized directories), largest first.
    pub largest: Vec<(u64, PathBuf)>,
}

/// One child of the directory, split by age.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgeRow {
    /// Path of the child.
    pub path: PathBuf,
    /// Name shown.
    pub name: String,
    /// Whether it is a directory.
    pub dir: bool,
    /// Bytes.
    pub total: u64,
    /// Bytes per [`AGE_BUCKETS`] entry.
    pub cells: [u64; 6],
    /// Largest files per bucket, largest first.
    pub largest: [Vec<(u64, PathBuf)>; 6],
}

/// A directory broken down by type and age.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Analysis {
    /// What it was computed for (`None` only for the default value).
    pub key: Option<AnalysisKey>,
    /// Total bytes.
    pub total: u64,
    /// Files counted (summarized directories count as one).
    pub files: u64,
    /// Bytes in summarized directories (not split by type).
    pub summarized: u64,
    /// By extension, largest first.
    pub types: Vec<TypeStat>,
    /// By family, largest first.
    pub families: Vec<TypeStat>,
    /// The directory's children by age, largest first (at most [`AGE_ROWS`], the rest in
    /// [`Self::age_rest`]).
    pub age_rows: Vec<AgeRow>,
    /// Children beyond [`AGE_ROWS`], together.
    pub age_rest: Option<AgeRow>,
    /// Bytes per age bucket.
    pub age_total: [u64; 6],
    /// Compute time.
    pub elapsed: Duration,
}

/// Keeps the `LARGEST` biggest entries.
#[derive(Debug, Default)]
struct TopN {
    heap: BinaryHeap<Reverse<(u64, NodeId)>>,
}

impl TopN {
    fn push(&mut self, size: u64, id: NodeId) {
        if self.heap.len() < LARGEST {
            self.heap.push(Reverse((size, id)));
        } else if self.heap.peek().is_some_and(|Reverse((s, _))| *s < size) {
            self.heap.pop();
            self.heap.push(Reverse((size, id)));
        }
    }

    fn into_paths(self, tree: &Tree) -> Vec<(u64, PathBuf)> {
        let mut out: Vec<(u64, PathBuf)> = self
            .heap
            .into_iter()
            .map(|Reverse((s, id))| (s, tree.path(id)))
            .collect();
        out.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        out
    }
}

#[derive(Debug, Default)]
struct Acc {
    bytes: u64,
    files: u64,
    top: TopN,
}

impl Acc {
    fn add(&mut self, size: u64, id: NodeId) {
        self.bytes += size;
        self.files += 1;
        self.top.push(size, id);
    }

    fn finish(self, label: String, family: Option<Family>, tree: &Tree) -> TypeStat {
        TypeStat {
            label,
            family,
            bytes: self.bytes,
            files: self.files,
            largest: self.top.into_paths(tree),
        }
    }
}

/// The lowercase extension of a file name (`None` for none, or a dotfile without one).
#[must_use]
pub fn extension(name: &str) -> Option<String> {
    let (stem, ext) = name.rsplit_once('.')?;
    if stem.is_empty() || ext.is_empty() || ext.len() > 16 {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

/// The age bucket of something modified at `mtime`, at `now`.
#[must_use]
pub fn age_bucket(mtime: i64, now: i64) -> usize {
    let age = u64::try_from(now.saturating_sub(mtime)).unwrap_or(0);
    AGE_BUCKETS
        .iter()
        .position(|(_, bound)| bound.is_some_and(|b| age < b))
        .unwrap_or(AGE_BUCKETS.len() - 1)
}

/// Analyzes the directory `dir` of `tree` (see the module docs).
#[must_use]
#[allow(clippy::too_many_lines)] // one pass over the subtree
pub fn analyze(tree: &Tree, dir: NodeId, key: AnalysisKey, now: i64) -> Analysis {
    let started = Instant::now();
    let mode = if key.apparent {
        SizeMode::Apparent
    } else {
        SizeMode::Allocated
    };
    let mut types: BTreeMap<String, Acc> = BTreeMap::new();
    let mut families: BTreeMap<Family, Acc> = BTreeMap::new();
    let mut no_ext = Acc::default();
    let mut summarized = Acc::default();

    let mut children: Vec<NodeId> = tree.children(dir).collect();
    children.sort_by_key(|id| Reverse(tree.size(*id, mode)));
    let mut age_rows: Vec<(AgeRow, [TopN; 6])> = Vec::new();
    let mut rest = (
        AgeRow {
            name: String::new(),
            ..AgeRow::default()
        },
        <[TopN; 6]>::default(),
        0_usize,
    );
    let mut age_total = [0_u64; 6];
    let mut files = 0_u64;

    for (index, &child) in children.iter().enumerate() {
        let mut row = AgeRow {
            path: tree.path(child),
            name: tree.name(child).to_string_lossy().into_owned(),
            dir: tree.kind(child) == EntryKind::Dir,
            total: tree.size(child, mode),
            ..AgeRow::default()
        };
        let mut row_top: [TopN; 6] = Default::default();
        let mut stack = vec![child];
        while let Some(id) = stack.pop() {
            let info = tree.info(id);
            let is_summarized =
                info.flags.contains(NodeFlags::SUMMARIZED) && !tree.has_children(id);
            if is_summarized {
                let size = tree.size(id, mode);
                summarized.add(size, id);
                families
                    .entry(Family::Summarized)
                    .or_default()
                    .add(size, id);
                let bucket = age_bucket(info.max_mtime, now);
                row.cells[bucket] += size;
                row_top[bucket].push(size, id);
                files += 1;
                continue;
            }
            let own = match mode {
                SizeMode::Apparent => info.own_apparent,
                SizeMode::Allocated => info.own_allocated,
            };
            let bucket = age_bucket(info.mtime, now);
            if info.kind == EntryKind::Dir {
                // A directory's own blocks are part of its total; they count as "other".
                if own > 0 {
                    row.cells[bucket] += own;
                    families.entry(Family::Other).or_default().bytes += own;
                }
                stack.extend(tree.children(id));
                continue;
            }
            files += 1;
            let name = tree.name(id).to_string_lossy();
            let family = extension(&name).map_or_else(
                || {
                    no_ext.add(own, id);
                    Family::Other
                },
                |ext| {
                    let family = Family::of(&ext);
                    types.entry(ext).or_default().add(own, id);
                    family
                },
            );
            families.entry(family).or_default().add(own, id);
            row.cells[bucket] += own;
            row_top[bucket].push(own, id);
        }
        for (total, cell) in age_total.iter_mut().zip(row.cells) {
            *total += cell;
        }
        if index < AGE_ROWS {
            age_rows.push((row, row_top));
        } else {
            let (acc, tops, count) = &mut rest;
            acc.total += row.total;
            for (sum, cell) in acc.cells.iter_mut().zip(row.cells) {
                *sum += cell;
            }
            for (top, mut theirs) in tops.iter_mut().zip(row_top) {
                for Reverse((size, id)) in theirs.heap.drain() {
                    top.push(size, id);
                }
            }
            *count += 1;
        }
    }

    let mut type_stats: Vec<TypeStat> = types
        .into_iter()
        .map(|(ext, acc)| {
            let family = Family::of(&ext);
            acc.finish(format!(".{ext}"), Some(family), tree)
        })
        .collect();
    if no_ext.files > 0 {
        type_stats.push(no_ext.finish("(no extension)".to_owned(), Some(Family::Other), tree));
    }
    if summarized.files > 0 {
        type_stats.push(summarized.finish(
            "(folders not listed by file)".to_owned(),
            Some(Family::Summarized),
            tree,
        ));
    }
    type_stats.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.label.cmp(&b.label)));
    let mut family_stats: Vec<TypeStat> = families
        .into_iter()
        .map(|(family, acc)| acc.finish(family.label().to_owned(), Some(family), tree))
        .filter(|s| s.bytes > 0)
        .collect();
    family_stats.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.label.cmp(&b.label)));

    let finish_row = |(mut row, tops): (AgeRow, [TopN; 6])| {
        row.largest = tops.map(|t| t.into_paths(tree));
        row
    };
    let age_rest = (rest.2 > 0).then(|| {
        let (mut row, tops, count) = rest;
        row.name = format!("{count} more");
        finish_row((row, tops))
    });
    Analysis {
        total: tree.size(dir, mode),
        files,
        summarized: type_stats
            .iter()
            .find(|t| t.family == Some(Family::Summarized))
            .map_or(0, |t| t.bytes),
        types: type_stats,
        families: family_stats,
        age_rows: age_rows.into_iter().map(finish_row).collect(),
        age_rest,
        age_total,
        elapsed: started.elapsed(),
        key: Some(key),
    }
}

/// Unix time now.
#[must_use]
pub fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bclean_tree::EntryMeta;

    #[test]
    fn extensions_and_buckets() {
        assert_eq!(extension("movie.MP4").as_deref(), Some("mp4"));
        assert_eq!(extension(".zshrc"), None);
        assert_eq!(extension("Makefile"), None);
        assert_eq!(Family::of("mov"), Family::Video);
        assert_eq!(Family::of("rlib"), Family::Binaries);
        assert_eq!(age_bucket(1_000, 1_000 + 3_600), 0);
        assert_eq!(age_bucket(0, 400 * 86_400), 5);
    }

    #[test]
    fn analysis_splits_by_type_family_and_age() {
        let now = 1_000 * 86_400;
        let mut tree = Tree::new("/r", EntryMeta::dir());
        let a = tree.add_child(NodeId::ROOT, "a".as_ref(), EntryMeta::dir());
        tree.add_child(
            a,
            "x.mov".as_ref(),
            EntryMeta::new(EntryKind::File, 500, 500, now - 10),
        );
        tree.add_child(
            a,
            "y.MOV".as_ref(),
            EntryMeta::new(EntryKind::File, 100, 100, now - 400 * 86_400),
        );
        tree.add_child(
            NodeId::ROOT,
            "notes".as_ref(),
            EntryMeta::new(EntryKind::File, 50, 50, now - 20 * 86_400),
        );
        tree.add_child(
            NodeId::ROOT,
            "target".as_ref(),
            EntryMeta {
                items: 9,
                ..EntryMeta::new(EntryKind::Dir, 300, 300, now - 2 * 86_400)
            }
            .with_flags(NodeFlags::SUMMARIZED),
        );
        tree.recompute_aggregates();
        let key = AnalysisKey {
            tree_gen: 1,
            dir: "/r".into(),
            apparent: false,
        };
        let analysis = analyze(&tree, NodeId::ROOT, key, now);
        assert_eq!(analysis.total, 950);
        assert_eq!(analysis.types[0].label, ".mov");
        assert_eq!(analysis.types[0].bytes, 600);
        assert_eq!(analysis.types[0].largest[0].1, PathBuf::from("/r/a/x.mov"));
        assert_eq!(analysis.summarized, 300);
        assert_eq!(analysis.families[0].family, Some(Family::Video));
        let a_row = &analysis.age_rows[0];
        assert_eq!(a_row.name, "a");
        assert_eq!(a_row.cells[0], 500);
        assert_eq!(a_row.cells[5], 100);
        assert_eq!(analysis.age_total.iter().sum::<u64>(), 950);
    }
}
