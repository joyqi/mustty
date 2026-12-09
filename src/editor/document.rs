//! Document model: the title (a first-line H1, or the first after the front matter) is kept
//! separate from the body.

use std::borrow::Cow;
use std::ops::Range;
use std::path::PathBuf;
use std::time::SystemTime;

use ropey::Rope;

use crate::markdown::{front_matter_lines, opens_front_matter};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineEnding {
    Lf,
    CrLf,
}

impl LineEnding {
    /// Line ending for new files: CRLF on Windows, LF elsewhere.
    pub fn platform() -> Self {
        if cfg!(windows) { Self::CrLf } else { Self::Lf }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMeta {
    pub path: Option<PathBuf>,
    pub line_ending: LineEnding,
    pub has_bom: bool,
    /// On-disk mtime and size at the last read / write, used to detect external changes
    pub stamp: Option<DiskStamp>,
}

/// When mtime is coarse (or restored by a sync drive), a size change still reveals an external edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskStamp {
    pub mtime: SystemTime,
    pub len: u64,
}

impl FileMeta {
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            line_ending: LineEnding::platform(),
            has_bom: false,
            stamp: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TitleField {
    Unbound,
    /// A line of `# text`, first in the file or first after the front matter and its blank lines;
    /// `sep` holds the run of newlines right after it.
    Bound {
        text: String,
        sep: String,
    },
}

pub struct Document {
    pub title: TitleField,
    /// Modified only through `replace`
    body: Rope,
    /// How many lines at the top of the body are front matter (0 for none); follows `body`
    front: usize,
    pub meta: FileMeta,
    /// Revision of the current content. Undo goes back to old values, so new revisions come from incrementing `last_revision` and are never reused.
    revision: u64,
    last_revision: u64,
}

impl Document {
    /// `raw` has its BOM stripped and line endings normalized to `\n` (what `io::file::decode` does);
    /// `meta.line_ending` says what `serialize` turns them back into.
    ///
    /// The title is the first line's H1, or with front matter the first line's after the block and
    /// the blank lines under it. A file that opens with an H1 and then a block binds no title:
    /// saving puts the title after a block, so that file could not be written back as it was.
    pub fn parse(raw: &str, meta: FileMeta) -> Self {
        debug_assert!(
            !raw.contains("\r\n"),
            "Document::parse takes \\n-normalized text; decode CRLF input with io::file::decode"
        );
        let front = front_matter_lines(raw.split('\n'));
        let at = title_at(raw, front);
        let (title, body) = match split_title(&raw[at..]) {
            Some((text, sep, rest)) if front > 0 || front_matter_lines(rest.split('\n')) == 0 => {
                let title = TitleField::Bound {
                    text: text.to_owned(),
                    sep: sep.to_owned(),
                };
                (title, [&raw[..at], rest].concat())
            }
            _ => (TitleField::Unbound, raw.to_owned()),
        };
        Self {
            title,
            front,
            body: Rope::from_str(&body),
            meta,
            revision: 0,
            last_revision: 0,
        }
    }

    /// BOM? + body up to the title's place + title line + sep + the rest of the body, with the
    /// original line endings restored. The title goes after the front matter and its blank lines,
    /// or at the top without front matter.
    pub fn serialize(&self) -> String {
        let body = self.body.to_string();
        let at = title_at(&body, self.front);
        let mut out = String::new();
        if self.meta.has_bom {
            out.push('\u{feff}');
        }
        out.push_str(&body[..at]);
        if let TitleField::Bound { text, sep } = &self.title
            && !text.is_empty()
        {
            // A block whose closing line ends the file has no newline to put the title after
            if at > 0 && !body[..at].ends_with('\n') {
                out.push('\n');
            }
            out.push_str("# ");
            out.push_str(text);
            // If the file had only a title line and text was written after it later, add a newline
            out.push_str(if sep.is_empty() && at < body.len() {
                "\n"
            } else {
                sep
            });
        }
        out.push_str(&body[at..]);
        match self.meta.line_ending {
            LineEnding::Lf => out,
            LineEnding::CrLf => out.replace('\n', "\r\n"),
        }
    }

    /// The body's single write path.
    pub fn replace(&mut self, range: Range<usize>, text: &str) {
        let first = self.body.char_to_line(range.start);
        self.body.remove(range.clone());
        self.body.insert(range.start, text);
        // Only an edit that starts inside the block, or a new opening fence, can change it
        if first < self.front
            || (self.front == 0 && opens_front_matter(&self.body.line(0).to_string()))
        {
            self.front = front_matter_lines(self.body.lines().map(Cow::from));
        }
        debug_assert_eq!(
            self.front,
            front_matter_lines(self.body.lines().map(Cow::from)),
            "front matter is out of sync with the body"
        );
        self.bump();
    }

    /// Set the title; an Unbound title becomes `Bound { sep: "\n\n" }`.
    pub fn set_title(&mut self, text: String) {
        match &mut self.title {
            TitleField::Bound { text: t, .. } => *t = text,
            TitleField::Unbound => {
                self.title = TitleField::Bound {
                    text,
                    sep: "\n\n".into(),
                }
            }
        }
        self.bump();
    }

    fn bump(&mut self) {
        self.last_revision += 1;
        self.revision = self.last_revision;
    }

    /// Undo / redo jumps back to a given revision.
    pub(crate) fn set_revision(&mut self, revision: u64) {
        self.revision = revision;
    }

    pub fn body(&self) -> &Rope {
        &self.body
    }

    /// How many lines at the top of the body are front matter (0 for none).
    pub fn front(&self) -> usize {
        self.front
    }

    /// The char index in the body where the title belongs and the writing starts: after the front
    /// matter and the empty lines under it, or 0 without front matter.
    pub fn title_at(&self) -> usize {
        self.body
            .byte_to_char(title_at(&self.body.to_string(), self.front))
    }

    pub fn title_text(&self) -> &str {
        match &self.title {
            TitleField::Bound { text, .. } => text,
            TitleField::Unbound => "",
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }
}

/// The byte offset where the title belongs in `text`, whose first `front` lines are front matter:
/// 0 without a block, else after the block and the empty lines under it.
fn title_at(text: &str, front: usize) -> usize {
    if front == 0 {
        return 0;
    }
    let end = text
        .match_indices('\n')
        .nth(front - 1)
        .map_or(text.len(), |(i, _)| i + 1);
    end + text[end..].len() - text[end..].trim_start_matches('\n').len()
}

/// A first line of `# text` (not empty, not closed with `#`): the text, the run of newlines after
/// it, and what follows. An empty title is not bound, as saving would drop it.
fn split_title(text: &str) -> Option<(&str, &str, &str)> {
    let (first, rest) = text.split_once('\n').unwrap_or((text, ""));
    let title = first
        .strip_prefix("# ")
        .filter(|t| !t.is_empty() && !first.ends_with('#'))?;
    let after = rest.trim_start_matches('\n');
    let sep = &text[first.len()..text.len() - after.len()];
    Some((title, sep, after))
}

/// For tests: metadata with LF line endings, so no assertion depends on the platform default (CRLF
/// on Windows). Tests use this rather than `FileMeta::new`, which `test_meta_pins_line_endings`
/// checks; tests/support/mod.rs has the same helper for the integration tests.
#[cfg(test)]
pub(crate) fn lf_meta(path: Option<&str>) -> FileMeta {
    FileMeta {
        path: path.map(PathBuf::from),
        line_ending: LineEnding::Lf,
        has_bom: false,
        stamp: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn parse(raw: &str) -> Document {
        Document::parse(raw, lf_meta(None))
    }

    fn bound(text: &str, sep: &str) -> TitleField {
        TitleField::Bound {
            text: text.into(),
            sep: sep.into(),
        }
    }

    #[test]
    fn title_rules() {
        let cases = [
            ("# 标题\n\n正文\n", bound("标题", "\n\n"), "正文\n"),
            ("# 只有标题", bound("只有标题", ""), ""),
            ("# 只有标题\n", bound("只有标题", "\n"), ""),
            ("# T\n正文", bound("T", "\n"), "正文"),
            ("# T\n\n\n\n正文", bound("T", "\n\n\n\n"), "正文"),
            ("# ", TitleField::Unbound, "# "),
            ("# 闭合 #\n正文", TitleField::Unbound, "# 闭合 #\n正文"),
            ("## 二级\n", TitleField::Unbound, "## 二级\n"),
            ("#无空格\n", TitleField::Unbound, "#无空格\n"),
            (" # 前导空格\n", TitleField::Unbound, " # 前导空格\n"),
            (
                "正文\n# 不在首行\n",
                TitleField::Unbound,
                "正文\n# 不在首行\n",
            ),
            ("", TitleField::Unbound, ""),
            // Front matter: the first H1 after the block and its blank lines
            (
                "---\ntitle: x\n---\n# T\n",
                bound("T", "\n"),
                "---\ntitle: x\n---\n",
            ),
            (
                "---\ntitle: x\n---\n\n# T\n\n正文\n",
                bound("T", "\n\n"),
                "---\ntitle: x\n---\n\n正文\n",
            ),
            (
                "---\nk: v\n---\n\n\n\n# T\n正文",
                bound("T", "\n"),
                "---\nk: v\n---\n\n\n\n正文",
            ),
            (
                "---\nk: v\n---\n\n# T",
                bound("T", ""),
                "---\nk: v\n---\n\n",
            ),
            (
                "+++\ntitle = \"x\"\n+++\n\n# T\n\n正文\n",
                bound("T", "\n\n"),
                "+++\ntitle = \"x\"\n+++\n\n正文\n",
            ),
            (
                "---\nk: v\n...\n# T\n",
                bound("T", "\n"),
                "---\nk: v\n...\n",
            ),
            // No H1 after the block
            (
                "---\nk: v\n---\n\n正文\n# 不在块后首行\n",
                TitleField::Unbound,
                "---\nk: v\n---\n\n正文\n# 不在块后首行\n",
            ),
            (
                "---\nk: v\n---\n\n## 二级\n",
                TitleField::Unbound,
                "---\nk: v\n---\n\n## 二级\n",
            ),
            (
                "---\nk: v\n---\n \n# T\n",
                TitleField::Unbound,
                "---\nk: v\n---\n \n# T\n",
            ),
            // The block ends the file, with or without a newline
            ("---\nk: v\n---", TitleField::Unbound, "---\nk: v\n---"),
            ("---\nk: v\n---\n", TitleField::Unbound, "---\nk: v\n---\n"),
            // An H1 and then a block: ambiguous, the whole file is body
            (
                "# T\n\n---\nk: v\n---\n",
                TitleField::Unbound,
                "# T\n\n---\nk: v\n---\n",
            ),
            (
                "# T\n+++\na = 1\n+++\n正文",
                TitleField::Unbound,
                "# T\n+++\na = 1\n+++\n正文",
            ),
            // Not front matter: an unclosed fence, or a blank second line. The H1 is not first
            ("---\nk: v\n# T\n", TitleField::Unbound, "---\nk: v\n# T\n"),
            (
                "---\n\n# T\n---\n",
                TitleField::Unbound,
                "---\n\n# T\n---\n",
            ),
            // An H1 then an unclosed fence is an ordinary title
            ("# T\n\n---\nk: v\n", bound("T", "\n\n"), "---\nk: v\n"),
        ];
        for (raw, title, body) in cases {
            let doc = parse(raw);
            assert_eq!(doc.title, title, "{raw:?}");
            assert_eq!(doc.body().to_string(), body, "{raw:?}");
            assert_eq!(doc.serialize(), raw, "round trip {raw:?}");
        }
    }

    #[test]
    fn title_edits_serialize() {
        let mut doc = parse("正文\n");
        doc.set_title("新标题".into());
        assert_eq!(doc.serialize(), "# 新标题\n\n正文\n");
        doc.set_title(String::new());
        assert_eq!(doc.serialize(), "正文\n");

        let mut doc = parse("# 只有标题");
        doc.replace(0..0, "补上正文");
        assert_eq!(doc.serialize(), "# 只有标题\n补上正文");
    }

    /// The title's place follows the body: after the front matter while there is one, at the top
    /// when a fence is broken, and back after the block when it is restored
    #[test]
    fn title_follows_the_front_matter() {
        // No title, a block: the new title goes after the block and its blank lines
        let mut doc = parse("---\nk: v\n---\n\n正文\n");
        doc.set_title("T".into());
        assert_eq!(doc.serialize(), "---\nk: v\n---\n\n# T\n\n正文\n");
        // A block that ends the file without a newline gets one before the title
        let mut doc = parse("---\nk: v\n---");
        doc.set_title("T".into());
        assert_eq!(doc.serialize(), "---\nk: v\n---\n# T\n\n");
        assert_eq!(parse(&doc.serialize()).title, bound("T", "\n\n"));
        // A block typed above a bound title: the title moves under it
        let mut doc = parse("# T\n\n正文\n");
        doc.replace(0..0, "---\nk: v\n---\n\n");
        assert_eq!(doc.front(), 3);
        assert_eq!(doc.serialize(), "---\nk: v\n---\n\n# T\n\n正文\n");
        // Breaking the closing fence puts the title back on top; restoring it moves it back
        let raw = "---\nk: v\n---\n\n# T\n\n正文\n";
        let mut doc = parse(raw);
        let fence = doc.body().line_to_char(2);
        doc.replace(fence..fence + 1, "");
        assert_eq!(doc.front(), 0);
        assert_eq!(doc.serialize(), "# T\n\n---\nk: v\n--\n\n正文\n");
        doc.replace(fence..fence, "-");
        assert_eq!(doc.serialize(), raw);
    }

    #[test]
    fn replace_bumps_revision() {
        let mut doc = parse("abc");
        doc.replace(1..2, "中文");
        assert_eq!(doc.body().to_string(), "a中文c");
        assert_eq!(doc.revision(), 1);
    }

    /// `FileMeta::new` picks the platform line ending (CRLF on Windows), so a test that builds its
    /// metadata that way passes on macOS and Linux and fails only on Windows CI. Test code (a file's
    /// part after `#[cfg(test)]` in src/, everything in tests/ but the support helpers) builds it with
    /// `lf_meta` instead. A line that wants the platform default says so with the marker below.
    #[test]
    fn test_meta_pins_line_endings() {
        fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    sources(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    out.push(path);
                }
            }
        }
        // Spelled in two parts so this file's own scan doesn't find it here
        let needle = concat!("FileMeta", "::new(");
        let marker = "platform default on purpose";
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let (mut src, mut tests) = (Vec::new(), Vec::new());
        sources(&root.join("src"), &mut src);
        sources(&root.join("tests"), &mut tests);
        assert!(
            src.len() > 20 && tests.len() > 5,
            "found only {src:?} {tests:?}"
        );
        let support = root.join("tests/support");
        let test_code = src
            .iter()
            .filter_map(|f| {
                let text = std::fs::read_to_string(f).unwrap();
                let (_, tests) = text.split_once("#[cfg(test)]")?;
                Some((f, tests.to_owned()))
            })
            .chain(
                tests
                    .iter()
                    .filter(|f| !f.starts_with(&support))
                    .map(|f| (f, std::fs::read_to_string(f).unwrap())),
            );
        let mut found = Vec::new();
        for (file, code) in test_code {
            for line in code.lines() {
                if line.contains(needle) && !line.contains(marker) {
                    found.push(format!("{}: {}", file.display(), line.trim()));
                }
            }
        }
        assert!(
            found.is_empty(),
            "use lf_meta in tests:\n{}",
            found.join("\n")
        );
    }

    /// The other half of the guard: CRLF text handed straight to parse (not through decode) is caught
    /// on every platform, not just where serialize would double the \r
    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "normalized")]
    fn parse_rejects_crlf_text() {
        Document::parse("# T\r\n\r\na\r\n", lf_meta(None));
    }

    #[test]
    fn new_documents_use_platform_line_ending() {
        // New files use the platform line ending (CRLF on Windows, LF elsewhere)
        let meta = FileMeta::new(None); // platform default on purpose
        assert_eq!(meta.line_ending, LineEnding::platform());
        let doc = Document::parse("# T\n\na\n", meta);
        let want = if cfg!(windows) {
            "# T\r\n\r\na\r\n"
        } else {
            "# T\n\na\n"
        };
        assert_eq!(doc.serialize(), want);
    }

    /// Files made of fences, key lines, blank lines, H1s and prose: parse then serialize gives the
    /// same bytes, and text shows as front matter exactly when it is saved at byte 0
    #[test]
    fn front_matter_round_trip() {
        use proptest::prelude::*;
        let line = prop::sample::select(vec![
            "---", "+++", "...", "--- ", "----", "k: v", "a = 1", "", " ", "# T", "# ", "# x #",
            "## h", "正文", "- a",
        ]);
        let file = (prop::collection::vec(line, 0..10), any::<bool>()).prop_map(|(lines, nl)| {
            let mut s = lines.join("\n");
            if nl {
                s.push('\n');
            }
            s
        });
        proptest!(|(raw in file)| {
            let doc = parse(&raw);
            prop_assert_eq!(&doc.serialize(), &raw);
            // The body's block is the file's: same lines, at byte 0
            prop_assert_eq!(doc.front(), front_matter_lines(raw.split('\n')));
        });
    }

    #[test]
    fn crlf_and_bom_restored() {
        let meta = FileMeta {
            path: None,
            line_ending: LineEnding::CrLf,
            has_bom: true,
            stamp: None,
        };
        let doc = Document::parse("# T\n\na\nb", meta.clone());
        assert_eq!(doc.serialize(), "\u{feff}# T\r\n\r\na\r\nb");
        let doc = Document::parse("---\nk: v\n---\n\n# T\n\na", meta);
        assert_eq!(doc.title_text(), "T");
        assert_eq!(
            doc.serialize(),
            "\u{feff}---\r\nk: v\r\n---\r\n\r\n# T\r\n\r\na"
        );
    }
}
