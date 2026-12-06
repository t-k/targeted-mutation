//! Which lines of which files to analyse (`--since`, `--lines`).

use std::collections::BTreeMap;

use anyhow::{Result, bail};

/// Line ranges per file. Paths are relative to the workspace root, with `/` separators.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Scope {
    files: BTreeMap<String, Vec<(usize, usize)>>,
}

/// Parses one `--lines` specification: `FILE`, `FILE:LINE`, or `FILE:FROM-TO` (1-based, inclusive).
pub fn parse_line_spec(spec: &str) -> Result<(String, (usize, usize))> {
    if spec.starts_with(':') {
        bail!("not a line range: `{spec}` (expected FILE:FROM-TO)");
    }
    let (file, range) = match spec.rsplit_once(':') {
        Some((file, lines))
            // `file` is not empty: a spec that starts with `:` was refused above.
            if lines.starts_with(|c: char| c.is_ascii_digit()) =>
        {
            let (from, to) = lines.split_once('-').unwrap_or((lines, lines));
            let parse = |text: &str| text.parse::<usize>().ok().filter(|n| *n > 0);
            match (parse(from), parse(to)) {
                (Some(from), Some(to)) if from <= to => (file, (from, to)),
                _ => bail!("not a line range: `{spec}` (expected FILE:FROM-TO)"),
            }
        }
        _ => (spec, (1, usize::MAX)),
    };
    if file.is_empty() {
        bail!("not a line range: `{spec}` (expected FILE:FROM-TO)");
    }
    Ok((separators(file).into_owned(), range))
}

/// Number of lines in `source` (0 for an empty file).
pub fn line_count(source: &str) -> usize {
    if source.is_empty() {
        0
    } else {
        source.lines().count()
    }
}

impl Scope {
    /// Parses `FILE`, `FILE:LINE` or `FILE:FROM-TO` (1-based, inclusive).
    pub fn parse_lines(specs: &[String]) -> Result<Scope> {
        let mut scope = Scope::default();
        for spec in specs {
            let (file, range) = parse_line_spec(spec)?;
            scope.add(&file, range);
        }
        Ok(scope)
    }

    /// Reads the output of `git diff -U0`: the lines each hunk adds or changes. A hunk that
    /// only deletes marks the lines on either side of the deletion, because the code that
    /// is left there now behaves differently.
    pub fn from_diff(diff: &str) -> Scope {
        Scope::from_hunks(&hunks(diff))
    }

    /// The same, of hunks already read.
    pub fn from_hunks(hunks: &[Hunk]) -> Scope {
        let mut scope = Scope::default();
        for hunk in hunks {
            let range = if hunk.count == 0 {
                // `+N,0`: lines were removed after line N.
                (hunk.start.max(1), hunk.start + 1)
            } else {
                (hunk.start, hunk.start + hunk.count - 1)
            };
            scope.add(&hunk.file, range);
        }
        scope
    }

    pub fn add(&mut self, file: &str, range: (usize, usize)) {
        self.files
            .entry(separators(file).into_owned())
            .or_default()
            .push(range);
    }

    pub fn add_whole_file(&mut self, file: &str) {
        self.add(file, (1, usize::MAX));
    }

    pub fn merge(&mut self, other: Scope) {
        for (file, ranges) in other.files {
            self.files.entry(file).or_default().extend(ranges);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn files(&self) -> impl Iterator<Item = &str> {
        self.files.keys().map(String::as_str)
    }

    /// Whether lines `first..=last` of `file` touch the scope.
    pub fn touches(&self, file: &str, first: usize, last: usize) -> bool {
        let ranges = self.files.get(separators(file).as_ref());
        ranges.is_some_and(|ranges| {
            ranges
                .iter()
                .any(|(from, to)| first <= *to && *from <= last)
        })
    }

    /// Whether the entire `file` (`1..=usize::MAX`) is covered by the scope.
    pub fn covers_whole_file(&self, file: &str) -> bool {
        let ranges = self.files.get(separators(file).as_ref());
        ranges.is_some_and(|ranges| {
            ranges
                .iter()
                .any(|&(from, to)| from <= 1 && to == usize::MAX)
        })
    }
}

/// One hunk of `git diff -U0`: where the new lines are, and the lines that were there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    /// Path relative to the workspace root, with `/` separators.
    pub file: String,
    /// The first new line (1-based); with no new lines, the line the old ones came after.
    pub start: usize,
    /// How many new lines there are.
    pub count: usize,
    /// The old lines, each with its line end (the last one without, if the old file
    /// ended without one there).
    pub old: String,
    /// The new lines, the same way: what the text the hunk was computed from has there.
    pub new: String,
}

/// The hunks of the files that are still there. The lines of a hunk are counted as its
/// header says, so a removed line that starts with `--` is not taken for a file header.
pub fn hunks(diff: &str) -> Vec<Hunk> {
    let mut found = Vec::new();
    let mut file: Option<String> = None;
    let mut lines = diff.split_inclusive('\n').peekable();
    while let Some(line) = lines.next() {
        let line = line.strip_suffix('\n').unwrap_or(line);
        if let Some(path) = line.strip_prefix("+++ ") {
            file = new_path(path);
            continue;
        }
        let Some((old_count, start, count)) = hunk_header(line) else {
            continue;
        };
        let mut old = String::new();
        let mut new = String::new();
        let (mut old_left, mut new_left) = (old_count, count);
        while old_left + new_left > 0 {
            let Some(body) = lines.next() else { break };
            match body.as_bytes().first() {
                Some(b'-') if old_left > 0 => {
                    old.push_str(&body[1..]);
                    old_left -= 1;
                }
                Some(b'+') if new_left > 0 => {
                    new.push_str(&body[1..]);
                    new_left -= 1;
                }
                Some(b' ') if old_left > 0 && new_left > 0 => {
                    old.push_str(&body[1..]);
                    new.push_str(&body[1..]);
                    old_left -= 1;
                    new_left -= 1;
                }
                // `diff.suppressBlankEmpty=true` emits empty context lines without a leading space.
                Some(b'\n' | b'\r') if old_left > 0 && new_left > 0 => {
                    old.push_str(body);
                    new.push_str(body);
                    old_left -= 1;
                    new_left -= 1;
                }
                _ => break,
            }
            if lines.peek().is_some_and(|next| next.starts_with('\\')) {
                // `\ No newline at end of file`, about the line just read.
                lines.next();
                if body.starts_with('-') || body.starts_with(' ') {
                    old.truncate(old.trim_end_matches(['\n', '\r']).len());
                }
                if body.starts_with('+') || body.starts_with(' ') {
                    new.truncate(new.trim_end_matches(['\n', '\r']).len());
                }
            }
        }
        if let Some(file) = &file {
            found.push(Hunk {
                file: separators(file).into_owned(),
                start,
                count,
                old,
                new,
            });
        }
    }
    found
}

/// Whether `text` is the text the hunks were computed from, as far as they can tell: each
/// has its new lines where it says they are. A file that was edited after the diff was
/// taken, or is another file altogether, does not fit; undoing the hunks in it would put
/// old lines where they never were.
///
/// Line ends are compared as git compares them where it converts them: a carriage return
/// before a line feed is not part of the line.
pub fn fits(text: &str, hunks: &[Hunk]) -> bool {
    let plain = |lines: &str| lines.replace("\r\n", "\n");
    let line_count = line_count(text);
    hunks.iter().all(|hunk| {
        if hunk.count == 0 {
            // Old lines came after line `start`: the text has to reach that far.
            return hunk.start <= line_count;
        }
        let (from, to) = range_of(text, hunk);
        hunk.start + hunk.count - 1 <= line_count && plain(&text[from..to]) == plain(&hunk.new)
    })
}

/// Whether `text` is exactly the text the hunks (all of a file's, none for a file the diff
/// left alone) were taken of, `old` being the text they were taken against: each hunk has
/// its new lines where it says (`fits`), and undone they give `old` back. Unlike `fits`,
/// this tells every edit made after the diff: a line put above a hunk that has no new
/// lines, or an edit of a file that had no hunks at all.
///
/// The text the hunks were taken of is the only one with both: the lines between the
/// hunks are those of `old`, at places the hunks fix, and the lines of the hunks are
/// their new lines. Line ends are compared as in `fits`.
pub fn is_diffed_text(text: &str, hunks: &[&Hunk], old: &str) -> bool {
    let plain = |lines: &str| lines.replace("\r\n", "\n");
    let owned: Vec<Hunk> = hunks.iter().map(|hunk| (*hunk).clone()).collect();
    fits(text, &owned) && undo(text, hunks).is_some_and(|undone| plain(&undone) == plain(old))
}

/// `@@ -a,b +c,d @@`: the count of old lines, the first new line and the count of new ones.
fn hunk_header(line: &str) -> Option<(usize, usize, usize)> {
    let mut parts = line.strip_prefix("@@ -")?.split(' ');
    let pair = |text: &str| -> Option<(usize, usize)> {
        let (start, count) = text.split_once(',').unwrap_or((text, "1"));
        Some((start.parse().ok()?, count.parse().ok()?))
    };
    let (_, old_count) = pair(parts.next()?)?;
    let (start, count) = pair(parts.next()?.strip_prefix('+')?)?;
    Some((old_count, start, count))
}

/// The path of a `+++ ` line: `None` for `/dev/null`.
fn new_path(path: &str) -> Option<String> {
    // Git quotes a path with bytes outside printable ASCII, and puts a tab after one
    // with a space.
    // The tab also comes after the closing quote of a quoted path.
    let path = path.strip_suffix('\t').unwrap_or(path);
    let path = unquote(path).unwrap_or_else(|| path.to_string());
    path.strip_prefix("b/").map(str::to_string)
}

/// Where the new lines of a hunk are in `text`, as a byte range: empty, at the place
/// the old lines were, when the hunk has no new lines.
pub fn range_of(text: &str, hunk: &Hunk) -> (usize, usize) {
    // The offset where line `n` (1-based) starts; past the last line, the end.
    let start_of = |line: usize| {
        if line <= 1 {
            return 0;
        }
        text.match_indices('\n')
            .nth(line - 2)
            .map_or(text.len(), |(at, _)| at + 1)
    };
    if hunk.count == 0 {
        let at = start_of(hunk.start + 1);
        (at, at)
    } else {
        (start_of(hunk.start), start_of(hunk.start + hunk.count))
    }
}

/// `text` with the hunks undone: the old lines where the new ones are. The hunks are of
/// this text and do not overlap. `None` when one of them does not fit the text.
pub fn undo(text: &str, hunks: &[&Hunk]) -> Option<String> {
    let mut ordered: Vec<&Hunk> = hunks.to_vec();
    ordered.sort_by_key(|hunk| (hunk.start, hunk.count));
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    for hunk in ordered {
        let (from, to) = range_of(text, hunk);
        if from < done || to > text.len() || (hunk.count > 0 && from == to) {
            return None;
        }
        out.push_str(&text[done..from]);
        // Old lines put after a last line that has no line end need one before them.
        if from == to && from == text.len() && !text.is_empty() && !text.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&hunk.old);
        done = to;
    }
    out.push_str(&text[done..]);
    Some(out)
}

/// The path git wrote between double quotes (`"b/src/\344\276\241.rs"`): C escapes, and
/// three octal digits for each byte that is not printable ASCII. `None` for text that is
/// not quoted that way.
fn unquote(text: &str) -> Option<String> {
    let inner = text.strip_prefix('"')?.strip_suffix('"')?;
    let mut bytes = Vec::with_capacity(inner.len());
    let mut rest = inner.bytes();
    while let Some(byte) = rest.next() {
        if byte == b'"' {
            return None;
        }
        if byte != b'\\' {
            bytes.push(byte);
            continue;
        }
        bytes.push(match rest.next()? {
            b'a' => 7,
            b'b' => 8,
            b't' => b'\t',
            b'n' => b'\n',
            b'v' => 11,
            b'f' => 12,
            b'r' => b'\r',
            b'"' => b'"',
            b'\\' => b'\\',
            first @ b'0'..=b'3' => {
                let mut value = u32::from(first - b'0');
                for _ in 0..2 {
                    let digit = rest.next().filter(|digit| (b'0'..=b'7').contains(digit))?;
                    value = value * 8 + u32::from(digit - b'0');
                }
                u8::try_from(value).ok()?
            }
            _ => return None,
        });
    }
    String::from_utf8(bytes).ok()
}

/// Byte offsets of the line starts in one source file.
pub(crate) struct LineIndex(Vec<usize>);

impl LineIndex {
    pub(crate) fn new(source: &str) -> Self {
        let bytes = source.as_bytes();
        let mut starts = Vec::with_capacity(bytes.len() / 32 + 2);
        starts.push(0);
        push_newline_starts(bytes, &mut starts);
        Self(starts)
    }

    pub(crate) fn line_of(&self, offset: usize) -> usize {
        self.0.partition_point(|&start| start <= offset)
    }

    pub(crate) fn position(&self, source: &str, offset: usize) -> (usize, usize) {
        let offset = if source.is_char_boundary(offset) {
            offset
        } else {
            source.len()
        };
        let line = self.line_of(offset);
        let column = source[self.0[line - 1]..offset].chars().count() + 1;
        (line, column)
    }

    pub(crate) fn offset_of(&self, source: &str, line: usize, column: usize) -> Option<usize> {
        // As in the unindexed lookup, out-of-range lines and columns clamp to EOF.
        let start = self
            .0
            .get(line.checked_sub(1)?)
            .copied()
            .unwrap_or(source.len());
        let column = column.checked_sub(1)?;
        if column == 0 {
            return Some(start);
        }
        let rest = &source[start..];
        let capped = column.min(rest.len());
        let within = if rest.as_bytes()[..capped].is_ascii() {
            capped
        } else {
            rest.char_indices()
                .nth(column)
                .map_or(rest.len(), |(offset, _)| offset)
        };
        Some(start + within)
    }
}

/// 1-based line of the byte at `offset`.
pub fn line_of(source: &str, offset: usize) -> usize {
    source.as_bytes()[..offset.min(source.len())]
        .iter()
        .filter(|b| **b == b'\n')
        .count()
        + 1
}

/// A path as a scope key: `/` between its directories (`separators`).
pub(crate) trait Separators {
    fn with_separators(&self) -> String;
}

impl Separators for str {
    fn with_separators(&self) -> String {
        separators(self).into_owned()
    }
}

/// `path` with `/` between its directories. A backslash separates directories only on
/// Windows: elsewhere it is a character of a file name (`src/a\b.rs` beside `src/a/b.rs`).
fn separators(path: &str) -> std::borrow::Cow<'_, str> {
    if cfg!(windows) && path.contains('\\') {
        std::borrow::Cow::Owned(path.replace('\\', "/"))
    } else {
        std::borrow::Cow::Borrowed(path)
    }
}

/// Normalizes a package-relative path or glob pattern without leading `./`.
/// Backslashes are treated as path separators only on Windows (`separators`).
fn normalize_glob_path(input: &str) -> String {
    let replaced = separators(input);
    let mut s = replaced.as_ref();
    while let Some(rest) = s.strip_prefix("./") {
        s = rest;
    }
    s.to_string()
}

/// Matches a package-relative path against a simple glob pattern supporting `*` (any chars
/// except `/`), `?` (one char except `/`), and `**` (zero or more path segments/chars).
/// Runs in `O(pattern.len() * path.len())` time and `O(path.len())` memory.
pub fn matches_glob(pattern: &str, path: &str) -> bool {
    let pat_str = normalize_glob_path(pattern);
    let path_str = normalize_glob_path(path);
    if pat_str.is_empty() {
        return false;
    }
    let pat: Vec<char> = pat_str.chars().collect();
    let txt: Vec<char> = path_str.chars().collect();
    let m = pat.len();
    let n = txt.len();
    let mut prev = vec![false; n + 1];
    let mut curr = vec![false; n + 1];
    // Carry-over states from `**/` that skipped the trailing `/` to match zero segments.
    let mut carry = vec![false; n + 1];
    let mut has_carry = false;
    prev[0] = true;

    let mut i = 0;
    while i < m {
        curr.fill(false);
        if pat[i] == '*' && i + 1 < m && pat[i + 1] == '*' {
            // Consume any run of consecutive `*` as a single `**`.
            let mut next_i = i + 2;
            while next_i < m && pat[next_i] == '*' {
                next_i += 1;
            }
            let mut active = false;
            for j in 0..=n {
                if prev[j] {
                    active = true;
                }
                if active {
                    curr[j] = true;
                }
            }
            if next_i < m && pat[next_i] == '/' {
                // `**/` may match zero directory segments (bypassing the `/`).
                carry.copy_from_slice(&prev);
                has_carry = true;
            }
            std::mem::swap(&mut prev, &mut curr);
            i = next_i;
        } else if pat[i] == '*' {
            let mut active = false;
            for j in 0..=n {
                if prev[j] {
                    active = true;
                }
                if active {
                    curr[j] = true;
                }
                if j < n && txt[j] == '/' {
                    active = false;
                }
            }
            std::mem::swap(&mut prev, &mut curr);
            i += 1;
        } else if pat[i] == '?' {
            for j in 0..n {
                if prev[j] && txt[j] != '/' {
                    curr[j + 1] = true;
                }
            }
            std::mem::swap(&mut prev, &mut curr);
            i += 1;
        } else {
            for j in 0..n {
                if prev[j] && txt[j] == pat[i] {
                    curr[j + 1] = true;
                }
            }
            if has_carry && pat[i] == '/' {
                for j in 0..=n {
                    curr[j] |= carry[j];
                }
                has_carry = false;
            }
            std::mem::swap(&mut prev, &mut curr);
            i += 1;
        }
    }
    prev[n]
}

/// Matches `path` against `pattern`, treating `pattern` as a literal path when
/// that exact relative path exists under `base_dir` (so Unix filenames containing
/// glob metacharacters such as `?` or `*` do not accidentally exclude sibling files).
/// Relative patterns containing `..` (such as workspace-shared `../shared/rule?.rs`)
/// are resolved literally only when their canonical path remains inside `allowed_root`.
pub fn matches_exclude_pattern(
    pattern: &str,
    path: &str,
    base_dir: Option<&std::path::Path>,
    allowed_root: Option<&std::path::Path>,
) -> bool {
    let pat_norm = normalize_glob_path(pattern);
    if pat_norm.is_empty() {
        return false;
    }
    if let Some(dir) = base_dir
        && !std::path::Path::new(&pat_norm).is_absolute()
    {
        let has_parent_ref = pat_norm.split('/').any(|seg| seg == "..");
        let literal_canonical = if !has_parent_ref {
            std::fs::symlink_metadata(dir.join(&pat_norm))
                .ok()
                .map(|_| std::fs::canonicalize(dir.join(&pat_norm)).ok())
        } else if let Some(root) = allowed_root {
            std::fs::canonicalize(dir.join(&pat_norm))
                .ok()
                .zip(std::fs::canonicalize(root).ok())
                .filter(|(target, root)| target.starts_with(root))
                .map(|(target, _)| Some(target))
        } else {
            None
        };
        if let Some(target_canon) = literal_canonical {
            let path_norm = normalize_glob_path(path);
            if path_norm == pat_norm {
                return true;
            }
            if let (Some(pat_canon), Ok(cand_canon)) =
                (target_canon, std::fs::canonicalize(dir.join(&path_norm)))
            {
                return cand_canon == pat_canon;
            }
            return false;
        }
    }
    matches_glob(pattern, path)
}

/// Returns `true` if `path` matches any exclusion pattern in `patterns`,
/// treating patterns that name an existing literal path under `base_dir`
/// (bounded by `allowed_root` when `..` is present) as literal matches.
pub fn matches_any_exclude(
    patterns: &[String],
    path: &str,
    base_dir: Option<&std::path::Path>,
    allowed_root: Option<&std::path::Path>,
) -> bool {
    patterns
        .iter()
        .any(|pattern| matches_exclude_pattern(pattern, path, base_dir, allowed_root))
}

/// Returns `true` if `path` matches any glob pattern in `patterns`.
pub fn matches_any_glob(patterns: &[String], path: &str) -> bool {
    patterns.iter().any(|pattern| matches_glob(pattern, path))
}

/// Appends `offset + 1` for every `b'\n'` byte in `bytes`, using NEON on `aarch64`
/// and SSE2 on `x86_64` with a portable scalar tail/fallback.
fn push_newline_starts(bytes: &[u8], out: &mut Vec<usize>) {
    let mut i = 0usize;
    let len = bytes.len();
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::*;
        // SAFETY: NEON is mandatory on all aarch64 targets, and every load stays within `bytes[..len]`.
        unsafe {
            let nl = vdupq_n_u8(b'\n');
            let bit_mask: uint8x16_t =
                vld1q_u8([1u8, 2, 4, 8, 16, 32, 64, 128, 1, 2, 4, 8, 16, 32, 64, 128].as_ptr());
            while i + 16 <= len {
                let chunk = vld1q_u8(bytes.as_ptr().add(i));
                let eq = vceqq_u8(chunk, nl);
                if vmaxvq_u8(eq) != 0 {
                    let masked = vandq_u8(eq, bit_mask);
                    let lo = vaddv_u8(vget_low_u8(masked)) as u32;
                    let hi = vaddv_u8(vget_high_u8(masked)) as u32;
                    let mut bits = lo | (hi << 8);
                    while bits != 0 {
                        let tz = bits.trailing_zeros() as usize;
                        out.push(i + tz + 1);
                        bits &= bits - 1;
                    }
                }
                i += 16;
            }
        }
    }
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::*;
        // SAFETY: SSE2 is mandatory on all x86_64 targets, and every load stays within `bytes[..len]`.
        unsafe {
            let nl = _mm_set1_epi8(b'\n' as i8);
            while i + 16 <= len {
                let chunk = _mm_loadu_si128(bytes.as_ptr().add(i).cast());
                let eq = _mm_cmpeq_epi8(chunk, nl);
                let mut bits = _mm_movemask_epi8(eq) as u32;
                while bits != 0 {
                    let tz = bits.trailing_zeros() as usize;
                    out.push(i + tz + 1);
                    bits &= bits - 1;
                }
                i += 16;
            }
        }
    }
    while i < len {
        if bytes[i] == b'\n' {
            out.push(i + 1);
        }
        i += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn specs(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn line_specs() {
        let scope =
            Scope::parse_lines(&specs(&["src/a.rs:10-20", "src/a.rs:30", "src/b.rs"])).unwrap();
        // Inside, on both boundaries, overlapping, and outside.
        assert!(scope.touches("src/a.rs", 12, 13));
        assert!(scope.touches("src/a.rs", 1, 10));
        assert!(scope.touches("src/a.rs", 20, 25));
        assert!(scope.touches("src/a.rs", 5, 40));
        assert!(scope.touches("src/a.rs", 30, 30));
        assert!(!scope.touches("src/a.rs", 1, 9));
        assert!(!scope.touches("src/a.rs", 21, 29));
        assert!(!scope.touches("src/a.rs", 31, 99));
        assert!(scope.touches("src/b.rs", 7, 7));
        assert!(!scope.touches("src/c.rs", 7, 7));
        // A backslash separates directories on Windows only.
        assert_eq!(scope.touches("src\\b.rs", 1, 1), cfg!(windows));
        assert_eq!(scope.files().collect::<Vec<_>>(), ["src/a.rs", "src/b.rs"]);
        assert!(!scope.is_empty());
        assert!(Scope::default().is_empty());

        for bad in [
            "src/a.rs:0",
            "src/a.rs:5-3",
            "src/a.rs:4-3",
            "src/a.rs:1-x",
            ":3",
            "src/a.rs:3-",
        ] {
            assert!(Scope::parse_lines(&specs(&[bad])).is_err(), "{bad}");
        }
        // A Windows drive letter or a name with a colon is a file, not a range.
        let odd = Scope::parse_lines(&specs(&["dir:name/a.rs"])).unwrap();
        assert!(odd.touches("dir:name/a.rs", 1, 1));
    }

    #[test]
    fn a_backslash_is_a_separator_only_where_the_system_says_so() {
        // `src/a\b.rs` is a file of its own on Unix (`#[path]` can name it), beside
        // `src/a/b.rs`: the scope of one is not the scope of the other.
        let scope = Scope::parse_lines(&specs(&["src/a\\b.rs:3"])).unwrap();
        assert_eq!(scope.touches("src/a/b.rs", 3, 3), cfg!(windows));
        assert!(!scope.covers_whole_file("src/a/b.rs"));
        assert!(scope.touches("src/a\\b.rs", 3, 3));
        let mut added = Scope::default();
        added.add_whole_file("src/a\\b.rs");
        assert_eq!(added.covers_whole_file("src/a/b.rs"), cfg!(windows));
        assert!(added.covers_whole_file("src/a\\b.rs"));
        let expected: &[&str] = if cfg!(windows) {
            &["src/a/b.rs"]
        } else {
            &["src/a\\b.rs"]
        };
        assert_eq!(added.files().collect::<Vec<_>>(), expected);
        let (file, _) = parse_line_spec("src\\c.rs:1").unwrap();
        assert_eq!(
            file,
            if cfg!(windows) {
                "src/c.rs"
            } else {
                "src\\c.rs"
            }
        );
        let diff = "diff --git a/x b/x\n--- a/x\n+++ \"b/src/a\\\\b.rs\"\n@@ -1,0 +2,1 @@\n+new\n";
        let found = hunks(diff);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            found[0].file,
            if cfg!(windows) {
                "src/a/b.rs"
            } else {
                "src/a\\b.rs"
            }
        );
    }

    #[test]
    fn diff_hunks() {
        let diff = "\
diff --git a/src/a.rs b/src/a.rs
index 111..222 100644
--- a/src/a.rs
+++ b/src/a.rs
@@ -10,2 +10,3 @@ fn changed() {
-old
-old
+new
+new
+new
@@ -30 +31 @@
-x
+y
@@ -40,3 +40,0 @@ fn deleted_lines() {
-gone
-gone
-gone
@@ -0,0 +1,2 @@
+top
+top
diff --git a/src/gone.rs b/src/gone.rs
deleted file mode 100644
--- a/src/gone.rs
+++ /dev/null
@@ -1,5 +0,0 @@
-all 1
-all 2
-all 3
-all 4
-all 5
diff --git a/src/new.rs b/src/new.rs
new file mode 100644
--- /dev/null
+++ b/src/new.rs
@@ -0,0 +1,4 @@
+fresh 1
+fresh 2
+fresh 3
+fresh 4
";
        let scope = Scope::from_diff(diff);
        // Changed: 10..=12. Single line: 31. Pure deletion after line 40: 40 and 41.
        for (line, expected) in [
            (9, false),
            (10, true),
            (12, true),
            (13, false),
            (31, true),
            (32, false),
            (39, false),
            (40, true),
            (41, true),
            (42, false),
            (1, true),
            (2, true),
            (3, false),
        ] {
            assert_eq!(
                scope.touches("src/a.rs", line, line),
                expected,
                "line {line}"
            );
        }
        assert!(
            !scope.touches("src/gone.rs", 1, 100),
            "a deleted file has no lines left"
        );
        assert!(scope.touches("src/new.rs", 4, 4));
        assert!(!scope.touches("src/new.rs", 5, 5));
        assert_eq!(Scope::from_diff(""), Scope::default());
    }

    #[test]
    fn paths_are_read_as_git_writes_them() {
        // A path with a space is followed by a tab; one with other bytes is quoted, with
        // the prefix inside the quotes and octal for what is not ASCII.
        let diff = "\
--- a/src/two words.rs\t
+++ b/src/two words.rs\t
@@ -3 +3 @@
-old
+new
--- \"a/src/\\344\\276\\241\\346\\240\\274.rs\"
+++ \"b/src/\\344\\276\\241\\346\\240\\274.rs\"
@@ -5 +5 @@
-old
+new
--- \"a/src/a\\\"b\\\\c\\td e.rs\"
+++ \"b/src/a\\\"b\\\\c\\td e.rs\"
@@ -7 +7 @@
-old
+new
--- a/src/価格.rs
+++ b/src/価格.rs
@@ -9 +9 @@
-old
+new
--- \"a/src/gone \\303\\251.rs\"
+++ /dev/null
@@ -1 +0,0 @@
-old
--- \"a/src/\\344\\276\\241\\346\\240\\274 \\350\\241\\250.rs\"\t
+++ \"b/src/\\344\\276\\241\\346\\240\\274 \\350\\241\\250.rs\"\t
@@ -2 +2 @@
-old
+new
";
        let scope = Scope::from_diff(diff);
        assert_eq!(
            scope.files().collect::<Vec<_>>(),
            [
                // A backslash is a character of the name, except on Windows.
                if cfg!(windows) {
                    "src/a\"b/c\td e.rs"
                } else {
                    "src/a\"b\\c\td e.rs"
                },
                "src/two words.rs",
                "src/価格 表.rs",
                "src/価格.rs"
            ]
        );
        // Quoted for its bytes and followed by a tab for its space.
        assert!(scope.touches("src/価格 表.rs", 2, 2));
        assert!(scope.touches("src/two words.rs", 3, 3));
        // Quoted or not (`core.quotePath`), the same file.
        assert!(scope.touches("src/価格.rs", 5, 5));
        assert!(scope.touches("src/価格.rs", 9, 9));
        assert!(scope.touches("src/a\"b\\c\td e.rs", 7, 7));
    }

    #[test]
    fn a_quoted_path_is_what_its_escapes_spell() {
        for (quoted, path) in [
            (r#""plain""#, Some("plain")),
            (r#""a\tb\nc\\d\"e""#, Some("a\tb\nc\\d\"e")),
            (r#""\a\b\f\r\v""#, Some("\u{7}\u{8}\u{c}\r\u{b}")),
            (r#""\343\201\202\101""#, Some("あA")),
            // Not closed, an escape git does not write, octal cut short, bytes that
            // are no text: nothing is guessed.
            (r#""open"#, None),
            (r#""a\qb""#, None),
            (r#""\34""#, None),
            (r#""\377""#, None),
            (r#""a"b""#, None),
            ("bare", None),
        ] {
            assert_eq!(unquote(quoted).as_deref(), path, "{quoted}");
        }
    }

    /// The old and new text of one row of the table.
    fn revert_case(row: &[&str]) -> (String, String) {
        let [shape, position, old_newline, new_newline, hunks, dashes] = row else {
            panic!("{row:?}")
        };
        let line = |name: &str| match *dashes {
            "plain" => format!("{name}\n"),
            _ => format!("-- {name}\n"),
        };
        let keep = |n: usize| format!("kept {n}\n");
        let change = |old: &mut String, new: &mut String, tag: &str| match *shape {
            "replace" => {
                old.push_str(&line(&format!("old {tag}")));
                new.push_str(&line(&format!("new {tag}")));
            }
            "add" => new.push_str(&line(&format!("new {tag}"))),
            _ => old.push_str(&line(&format!("old {tag}"))),
        };
        let (mut old, mut new) = (String::new(), String::new());
        let both = |old: &mut String, new: &mut String, text: String| {
            old.push_str(&text);
            new.push_str(&text);
        };
        let two = *hunks == "two";
        match *position {
            "first" => {
                change(&mut old, &mut new, "a");
                both(&mut old, &mut new, keep(1) + &keep(2));
                if two {
                    change(&mut old, &mut new, "b");
                    both(&mut old, &mut new, keep(3));
                }
            }
            "middle" => {
                both(&mut old, &mut new, keep(1));
                change(&mut old, &mut new, "a");
                both(&mut old, &mut new, keep(2));
            }
            _ => {
                if two {
                    both(&mut old, &mut new, keep(0));
                    change(&mut old, &mut new, "b");
                }
                both(&mut old, &mut new, keep(1) + &keep(2));
                change(&mut old, &mut new, "a");
            }
        }
        for (text, newline) in [(&mut old, old_newline), (&mut new, new_newline)] {
            if *newline == "no" {
                text.pop();
            }
        }
        (old, new)
    }

    #[test]
    fn undoing_the_hunks_of_a_diff_gives_the_old_text() {
        let dir = std::env::temp_dir().join(format!("tmt-reverts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let table = include_str!("../tests/data/reverts.pict.tsv");
        let mut rows = 0;
        for row in table.lines().skip(1) {
            let row: Vec<&str> = row.split('\t').collect();
            let (old, new) = revert_case(&row);
            std::fs::write(dir.join("old"), &old).unwrap();
            std::fs::write(dir.join("new"), &new).unwrap();
            let output = std::process::Command::new("git")
                .current_dir(&dir)
                .args(["diff", "--no-index", "-U0", "--no-color", "--no-ext-diff"])
                .args(["--src-prefix=a/", "--dst-prefix=b/", "old", "new"])
                .output()
                .unwrap();
            let diff = String::from_utf8(output.stdout).unwrap();
            let found = hunks(&diff);
            // A line end that comes or goes at the end is a hunk of its own, or part of
            // the one that changes the last line.
            let changes = if row[4] == "two" { 2 } else { 1 };
            assert!(
                (changes..=changes + 1).contains(&found.len())
                    || (found.len() == 1 && row[1] == "last"),
                "{row:?}\n{diff}\n{found:?}"
            );
            assert!(found.iter().all(|hunk| hunk.file == "new"), "{found:?}");
            // The hunks are of the new text, and say so.
            assert!(fits(&new, &found), "{row:?}\n{diff}");
            assert!(fits(&new.replace('\n', "\r\n"), &found), "{row:?}");
            let all: Vec<&Hunk> = found.iter().collect();
            assert_eq!(
                undo(&new, &all).as_deref(),
                Some(old.as_str()),
                "{row:?}\n{diff}"
            );
            // One hunk alone: the old lines there, the rest as it is now.
            if let [first, second] = &found[..] {
                let only_first = undo(&new, &[first]).unwrap();
                let only_second = undo(&new, &[second]).unwrap();
                assert_ne!(only_first, old, "{row:?}");
                assert_ne!(only_first, new, "{row:?}");
                assert_ne!(only_first, only_second, "{row:?}");
            }
            rows += 1;
        }
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(rows, 23);
    }

    #[test]
    fn a_hunk_that_does_not_fit_the_text_is_not_applied() {
        let hunk = |start, count| Hunk {
            file: "f".into(),
            start,
            count,
            old: "old\n".into(),
            new: String::new(),
        };
        assert_eq!(undo("a\nb\n", &[&hunk(2, 1)]).as_deref(), Some("a\nold\n"));
        assert_eq!(
            undo("a\nb\n", &[&hunk(0, 0)]).as_deref(),
            Some("old\na\nb\n")
        );
        assert_eq!(
            undo("a\nb\n", &[&hunk(2, 0)]).as_deref(),
            Some("a\nb\nold\n")
        );
        assert_eq!(undo("a\nb", &[&hunk(2, 0)]).as_deref(), Some("a\nb\nold\n"));
        // Lines the text does not have, and two hunks of the same lines.
        assert_eq!(undo("a\nb\n", &[&hunk(3, 1)]), None);
        assert_eq!(undo("a\nb\n", &[&hunk(1, 2), &hunk(2, 1)]), None);
        assert_eq!(hunks("@@ nonsense @@\n@@ -1 +x @@\n"), []);
        // A hunk before any file is of no file; one of a deleted file has no new lines.
        assert_eq!(hunks("@@ -1 +1 @@\n-a\n+b\n"), []);
        assert_eq!(hunks("--- a/f\n+++ /dev/null\n@@ -1 +0,0 @@\n-a\n"), []);
    }

    #[test]
    fn hunks_fit_only_the_text_they_were_computed_from() {
        let diff = "+++ b/f\n@@ -2 +2 @@\n-old\n+new\n@@ -5,2 +4,0 @@\n-x\n-y\n";
        let found = hunks(diff);
        assert_eq!(found[0].new, "new\n");
        assert_eq!(found[1].new, "");
        assert!(fits("a\nnew\nc\nd\n", &found));
        // The last line without its line end, as the diff says it is.
        let last = hunks("+++ b/f\n@@ -2 +2 @@\n-old\n+new\n\\ No newline at end of file\n");
        assert_eq!(last[0].new, "new");
        assert!(fits("a\nnew", &last));
        assert!(!fits("a\nnew\n", &last));
        // Edited since: another line there, the lines moved, or the file cut short.
        assert!(!fits("a\nnewer\nc\nd\n", &found));
        assert!(!fits("inserted\na\nnew\nc\nd\n", &found));
        assert!(!fits("a\nnew\nc\n", &found));
        assert!(!fits("a\n", &found));
        assert!(!fits("", &found));
        // No hunks fit any text.
        assert!(fits("", &[]));
    }

    #[test]
    fn a_text_is_the_one_a_diff_was_taken_of_only_when_undoing_it_gives_the_old_text() {
        let old = "fn f() {\n    if n == 100 { return false; }\n    n > 3\n}\n";
        // The guard removed: a hunk with no new lines, after line 1.
        let new = "fn f() {\n    n > 3\n}\n";
        let diff = "+++ b/f\n@@ -2 +1,0 @@\n-    if n == 100 { return false; }\n";
        let found = hunks(diff);
        let of: Vec<&Hunk> = found.iter().collect();
        assert!(is_diffed_text(new, &of, old));
        // A line put above the place of the removed one: the hunk still "fits" (the text
        // reaches line 1), but undone it would bring the line back in the wrong place.
        let edited = format!("// edited\n{new}");
        assert!(fits(&edited, &found));
        assert!(!is_diffed_text(&edited, &of, old));
        // A file with no hunks is the old text, or it was edited: also when the edit is
        // one that a hunk of another file could not see.
        assert!(is_diffed_text(old, &[], old));
        assert!(!is_diffed_text(new, &[], old));
        // A changed line: the new text and nothing else.
        let changed = hunks("+++ b/f\n@@ -3 +3 @@\n-    n > 3\n+    n > 4\n");
        let of: Vec<&Hunk> = changed.iter().collect();
        let now = old.replace("n > 3", "n > 4");
        assert!(is_diffed_text(&now, &of, old));
        assert!(!is_diffed_text(&now.replace("== 100", "== 101"), &of, old));
        // The changed line itself edited again: undone, it would give the old text all the
        // same, but the text is not the one the hunk was taken of.
        assert!(!is_diffed_text(&now.replace("n > 4", "n > 5"), &of, old));
        // Carriage returns before line feeds are not part of a line, as in `fits`.
        assert!(is_diffed_text(&now.replace('\n', "\r\n"), &of, old));
    }

    #[test]
    fn merging_and_whole_files() {
        let mut scope = Scope::parse_lines(&specs(&["a.rs:1-2"])).unwrap();
        let mut other = Scope::default();
        other.add_whole_file("b.rs");
        other.add("a.rs", (9, 9));
        scope.merge(other);
        assert!(
            scope.touches("a.rs", 9, 9)
                && scope.touches("a.rs", 2, 2)
                && !scope.touches("a.rs", 5, 5)
        );
        assert!(scope.touches("b.rs", 12345, 12345));
    }

    #[test]
    fn indexed_positions_match_the_previous_scans() {
        for row in include_str!("../tests/data/source-positions.pict.tsv")
            .lines()
            .skip(1)
        {
            let fields: Vec<_> = row.split('\t').collect();
            let [text, newline, ending, query] = fields.as_slice() else {
                panic!("invalid fixture row {row}");
            };
            let word = if *text == "unicode" { "é🦀" } else { "xyz" };
            let newline = if *newline == "crlf" { "\r\n" } else { "\n" };
            let source = match *ending {
                "empty" => String::new(),
                "newline" => format!("{word}{newline}{word}{newline}"),
                "none" => format!("{word}{newline}{word}"),
                _ => panic!("invalid ending in {row}"),
            };
            let lines = LineIndex::new(&source);
            for offset in 0..=source.len() + 1 {
                assert_eq!(lines.line_of(offset), line_of(&source, offset), "{row}");
                let prefix = source.get(..offset).unwrap_or(&source);
                let column = prefix.rsplit('\n').next().unwrap().chars().count() + 1;
                assert_eq!(
                    lines.position(&source, offset),
                    (line_of(prefix, prefix.len()), column),
                    "{row}"
                );
            }
            let (line, column) = match *query {
                "first" => (1, 1),
                "boundary" => (2, 2),
                "beyond" => (20, 99),
                "zero" => (1, 0),
                _ => panic!("invalid query in {row}"),
            };
            assert_eq!(
                lines.offset_of(&source, line, column),
                crate::instrument::offset_of(&source, line, column),
                "{row}"
            );
        }
    }

    #[test]
    fn long_ascii_prefix_before_multibyte_columns() {
        let source = format!("start\r\n{}é🦀\n", "a".repeat(64_000));
        let lines = LineIndex::new(&source);
        for column in [0, 1, 64_000, 64_001, 64_002, 64_003, usize::MAX] {
            assert_eq!(
                lines.offset_of(&source, 2, column),
                crate::instrument::offset_of(&source, 2, column)
            );
        }
    }

    #[test]
    fn lines_of_offsets() {
        let source = "a\nbc\n\nd";
        assert_eq!(
            [0, 1, 2, 4, 5, 6, 7, 99].map(|o| line_of(source, o)),
            [1, 1, 2, 2, 3, 4, 4, 4]
        );
    }

    #[test]
    fn from_diff_ignores_header_like_lines_inside_hunk_body() {
        let diff = "\
diff --git a/src/a.rs b/src/a.rs
--- a/src/a.rs
+++ b/src/a.rs
@@ -2,1 +3,3 @@
--- a/src/fake.rs
+let header = \"++\";
+++ /dev/null
+++ b/src/hijacked.rs
@@ -10 +13 @@
--- a/src/another.rs
+++ b/src/another.rs
@@ -20 +23 @@
-old
+new
";
        let scope = Scope::from_diff(diff);
        assert_eq!(scope.files().collect::<Vec<_>>(), ["src/a.rs"]);
        assert!(scope.touches("src/a.rs", 3, 5));
        assert!(scope.touches("src/a.rs", 13, 13));
        assert!(scope.touches("src/a.rs", 23, 23));
        assert!(!scope.touches("src/hijacked.rs", 1, 100));
        assert!(!scope.touches("src/another.rs", 1, 100));
    }

    #[test]
    fn hunks_and_from_diff_handle_inter_hunk_context_from_git() {
        let dir =
            std::env::temp_dir().join(format!("tmt-inter-hunk-context-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let old = "line 1\nkeep A\nkeep B\nold tail\n";
        let new = "line 1 changed\nkeep A\nkeep B\n++ b/hijacked.rs\n";
        std::fs::write(dir.join("a.rs"), old).unwrap();
        std::fs::write(dir.join("b.rs"), new).unwrap();
        let output = std::process::Command::new("git")
            .current_dir(&dir)
            .args([
                "-c",
                "diff.interHunkContext=10",
                "diff",
                "--no-index",
                "-U0",
                "--no-color",
                "--no-ext-diff",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "a.rs",
                "b.rs",
            ])
            .output()
            .unwrap();
        let diff = String::from_utf8(output.stdout).unwrap();
        assert!(
            diff.contains("\n keep A\n"),
            "expected context line:\n{diff}"
        );
        let scope = Scope::from_diff(&diff);
        assert_eq!(scope.files().collect::<Vec<_>>(), ["b.rs"]);
        assert!(scope.touches("b.rs", 1, 4));
        assert!(!scope.touches("hijacked.rs", 1, 100));
        let parsed = hunks(&diff);
        assert_eq!(parsed.len(), 1, "{parsed:?}");
        assert_eq!(undo(new, &[&parsed[0]]).as_deref(), Some(old));

        // `diff.suppressBlankEmpty=true` omits the leading space on blank context lines.
        let old_blank = "line 1\n\nold tail\n";
        let new_blank = "line 1 changed\n\n++ b/hijacked.rs\n";
        std::fs::write(dir.join("c.rs"), old_blank).unwrap();
        std::fs::write(dir.join("d.rs"), new_blank).unwrap();
        let output = std::process::Command::new("git")
            .current_dir(&dir)
            .args([
                "-c",
                "diff.interHunkContext=10",
                "-c",
                "diff.suppressBlankEmpty=true",
                "diff",
                "--no-index",
                "-U0",
                "--no-color",
                "--no-ext-diff",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                "c.rs",
                "d.rs",
            ])
            .output()
            .unwrap();
        let diff = String::from_utf8(output.stdout).unwrap();
        assert!(
            diff.contains("\n\n"),
            "expected bare blank context line:\n{diff}"
        );
        let parsed = hunks(&diff);
        assert_eq!(parsed.len(), 1, "{parsed:?}");
        assert_eq!(undo(new_blank, &[&parsed[0]]).as_deref(), Some(old_blank));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn simd_line_index_matches_scalar_across_chunk_boundaries() {
        let scalar = |source: &str| -> Vec<usize> {
            std::iter::once(0)
                .chain(
                    source
                        .bytes()
                        .enumerate()
                        .filter(|&(_, b)| b == b'\n')
                        .map(|(i, _)| i + 1),
                )
                .collect()
        };
        for len in 0..=66 {
            let mut buf = "a".repeat(len);
            assert_eq!(LineIndex::new(&buf).0, scalar(&buf), "no-nl len={len}");
            if len > 0 {
                // Place a newline at every position to test lane 0..15 boundaries.
                for pos in [0, len / 2, len - 1] {
                    buf.replace_range(pos..pos + 1, "\n");
                    assert_eq!(LineIndex::new(&buf).0, scalar(&buf), "len={len} pos={pos}");
                    buf.replace_range(pos..pos + 1, "a");
                }
            }
        }
        let all_nl = "\n".repeat(35);
        assert_eq!(LineIndex::new(&all_nl).0, scalar(&all_nl));
        let mixed = "猫\r\nαβγ\n".repeat(12);
        assert_eq!(LineIndex::new(&mixed).0, scalar(&mixed));
    }

    #[test]
    fn glob_matching_covers_wildcards_segments_and_separators() {
        // Exact match & leading ./ normalization
        assert!(matches_glob("src/gen.rs", "src/gen.rs"));
        assert!(matches_glob("./src/gen.rs", "src/gen.rs"));
        #[cfg(windows)]
        assert!(matches_glob("src\\gen.rs", "src/gen.rs"));
        #[cfg(not(windows))]
        assert!(!matches_glob("src/a/b.rs", "src/a\\b.rs"));
        assert!(!matches_glob("src/gen.rs", "src/other.rs"));
        assert!(!matches_glob("", "src/gen.rs"));

        // Single-segment `*` does not cross `/`
        assert!(matches_glob("src/*.rs", "src/gen.rs"));
        assert!(!matches_glob("src/*.rs", "src/sub/gen.rs"));

        // `?` matches one non-`/` char
        assert!(matches_glob("src/v?.rs", "src/v1.rs"));
        assert!(!matches_glob("src/v?.rs", "src/v10.rs"));
        assert!(!matches_glob("src/v?.rs", "src/v/.rs"));

        // `**` matches zero or more segments
        assert!(matches_glob("src/**/sample.rs", "src/sample.rs"));
        assert!(matches_glob("src/**/sample.rs", "src/a/sample.rs"));
        assert!(matches_glob("src/**/sample.rs", "src/a/b/sample.rs"));
        assert!(!matches_glob("src/**/sample.rs", "src/xsample.rs"));
        assert!(matches_glob("**/sample.rs", "sample.rs"));
        assert!(matches_glob("**/sample.rs", "src/features/sample.rs"));
        assert!(!matches_glob("**/sample.rs", "src/xsample.rs"));
        assert!(matches_glob("src/generated/**", "src/generated/a/b.rs"));
        assert!(!matches_glob(
            "src/generated/**",
            "src/generated_other/a.rs"
        ));

        assert!(matches_any_glob(
            &["src/gen.rs".into(), "src/fixtures/**".into()],
            "src/fixtures/data.rs"
        ));
        assert!(!matches_any_glob(
            &["src/gen.rs".into(), "src/fixtures/**".into()],
            "src/lib.rs"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn exclude_pattern_prefers_existing_literal_path_over_glob() {
        let dir =
            std::env::temp_dir().join(format!("tmt-scope-literal-exclude-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/rule?.rs"), "pub fn a() {}\n").unwrap();
        std::fs::write(dir.join("src/rule1.rs"), "pub fn b() {}\n").unwrap();

        let patterns = vec!["src/rule?.rs".to_string()];
        // Literal `src/rule?.rs` exists, so only it is excluded; `src/rule1.rs` stays eligible.
        assert!(matches_any_exclude(
            &patterns,
            "src/rule?.rs",
            Some(&dir),
            Some(&dir)
        ));
        assert!(matches_any_exclude(
            &["./src/rule?.rs".to_string()],
            "src/rule?.rs",
            Some(&dir),
            Some(&dir)
        ));
        assert!(!matches_any_exclude(
            &patterns,
            "src/rule1.rs",
            Some(&dir),
            Some(&dir)
        ));

        // Non-existent glob pattern still matches as a glob.
        let glob_only = vec!["src/other?.rs".to_string()];
        assert!(matches_any_exclude(
            &glob_only,
            "src/other1.rs",
            Some(&dir),
            Some(&dir)
        ));

        // Multi-pattern slice: matching any one pattern excludes the path.
        assert!(matches_any_exclude(
            &["src/unrelated.rs".to_string(), "src/rule?.rs".to_string()],
            "src/rule?.rs",
            Some(&dir),
            Some(&dir)
        ));

        // Workspace-internal `..` paths (e.g. shared workspace sources) resolve literally
        // when inside `allowed_root`, leaving sibling `rule1.rs` eligible.
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        assert!(matches_any_exclude(
            &["../src/rule?.rs".to_string()],
            "../src/rule?.rs",
            Some(&sub),
            Some(&dir)
        ));
        assert!(matches_any_exclude(
            &["../src/./rule?.rs".to_string()],
            "../src/rule?.rs",
            Some(&sub),
            Some(&dir)
        ));
        assert!(!matches_any_exclude(
            &["../src/rule?.rs".to_string()],
            "../src/rule1.rs",
            Some(&sub),
            Some(&dir)
        ));

        // Traversal patterns escaping `allowed_root` never trigger literal filesystem checks.
        assert!(matches_any_exclude(
            &["../src/rule?.rs".to_string()],
            "../src/rule1.rs",
            Some(&sub),
            Some(&sub)
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
