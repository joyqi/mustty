//! Lightweight line-by-line Markdown scanner. It only produces style ranges and never changes the
//! text. Each line depends only on the block state it starts in (inside a fenced code block or
//! not, and where the code lexer stands), so results can be cached per line and rescanned
//! incrementally.

use std::ops::Range;

use ropey::Rope;

use crate::code::{self, CodeState, LangId};
use crate::text::wrap::line_text;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BlockState {
    #[default]
    Normal,
    Fenced {
        fence: char,
        len: u8,
        /// From the opening fence's info string; `None` when it names no language we know
        lang: Option<LangId>,
        /// The code lexer's state at the start of the line. The closing fence drops it, so an edit
        /// inside a block rescans at most to the block's end.
        code: CodeState,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Token {
    HeadingMark,
    Heading(u8),
    EmphMark,
    Emph,
    StrongMark,
    Strong,
    CodeMark,
    Code,
    FenceLine,
    FencedCode,
    /// A code lexer token inside a fenced block, layered over `FencedCode`
    Syntax(code::Token),
    QuoteMark,
    Quote,
    ListMark,
    /// A checked task item's text, after its `- [x] ` marker
    Done,
    LinkPunct,
    LinkText,
    LinkUrl,
    Rule,
    /// A whole line of the front matter block at the top of the body, fences included
    FrontMatter,
}

/// Char offsets `[start, end)` within the line. Ranges may nest; the renderer layers styles in
/// order (outer first).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StyledRange {
    pub start: usize,
    pub end: usize,
    pub token: Token,
}

pub fn scan_line(line: &str, state_in: BlockState) -> (Vec<StyledRange>, BlockState) {
    let chars: Vec<char> = line.chars().collect();
    let n = chars.len();
    let whole = |token| {
        vec![StyledRange {
            start: 0,
            end: n,
            token,
        }]
    };
    let indent = chars.iter().take_while(|&&c| c == ' ').count();
    let fence_run = |c: char| {
        let run = chars[indent..].iter().take_while(|&&x| x == c).count();
        (indent <= 3 && run >= 3).then_some(run)
    };

    if let BlockState::Fenced {
        fence,
        len,
        lang,
        code,
    } = state_in
    {
        let closes = fence_run(fence).is_some_and(|run| {
            run >= len as usize && chars[indent + run..].iter().all(|c| c.is_whitespace())
        });
        if closes {
            return (whole(Token::FenceLine), BlockState::Normal);
        }
        let mut out = whole(Token::FencedCode);
        let Some(lang) = lang else {
            return (out, state_in);
        };
        let (ranges, code) = code::scan(lang, line, code);
        out.extend(ranges.into_iter().map(|r| StyledRange {
            start: r.start,
            end: r.end,
            token: Token::Syntax(r.token),
        }));
        let state_out = BlockState::Fenced {
            fence,
            len,
            lang: Some(lang),
            code,
        };
        return (out, state_out);
    }
    for fence in ['`', '~'] {
        if let Some(run) = fence_run(fence) {
            let info = &chars[indent + run..];
            // A backtick fence's info string must not contain backticks
            if fence == '~' || !info.contains(&'`') {
                let len = run.min(u8::MAX as usize) as u8;
                let lang = code::aliases::from_info(&info.iter().collect::<String>());
                let state_out = BlockState::Fenced {
                    fence,
                    len,
                    lang,
                    code: CodeState::Normal,
                };
                return (whole(Token::FenceLine), state_out);
            }
        }
    }
    if is_rule(&chars) {
        return (whole(Token::Rule), BlockState::Normal);
    }

    let mut out = Vec::new();
    let mut pos = 0;
    // Quotes can nest: `> > text`
    while pos < n && chars[pos] == '>' {
        let end = pos + 1 + usize::from(chars.get(pos + 1) == Some(&' '));
        out.push(StyledRange {
            start: pos,
            end,
            token: Token::QuoteMark,
        });
        pos = end;
    }
    if pos > 0 {
        out.insert(
            0,
            StyledRange {
                start: pos,
                end: n,
                token: Token::Quote,
            },
        );
    }
    if let Some(level) = heading_level(&chars[pos..]) {
        let mark_end = pos
            + level
            + chars[pos + level..]
                .iter()
                .take_while(|&&c| c == ' ')
                .count();
        out.push(StyledRange {
            start: pos,
            end: mark_end,
            token: Token::HeadingMark,
        });
        out.push(StyledRange {
            start: mark_end,
            end: n,
            token: Token::Heading(level as u8),
        });
        pos = mark_end;
    } else if let Some(marker) = list_marker(&chars, pos) {
        out.push(StyledRange {
            start: pos,
            end: marker.end,
            token: Token::ListMark,
        });
        // In a quote the box is part of the quoted text, not a task
        if marker.task == Some(true) && pos == 0 {
            out.push(StyledRange {
                start: marker.end,
                end: n,
                token: Token::Done,
            });
        }
        pos = marker.end;
    }
    scan_inline(&chars, pos, &mut out);
    (out, BlockState::Normal)
}

/// How many lines at the top of a document are its front matter (0 for none): line 0 is exactly
/// `---` (YAML) or `+++` (TOML), line 1 is not blank, and a closing line follows (`---` or `...`
/// for `---`, `+++` for `+++`); the block runs through the first one. Trailing spaces and tabs
/// are allowed on the fences, an indent or a fourth mark is not. Without a closing line there is
/// no front matter. `lines` may keep their `\n`.
pub fn front_matter_lines<I>(lines: I) -> usize
where
    I: IntoIterator,
    I::Item: AsRef<str>,
{
    let bare = |line: &str| line.trim_end_matches([' ', '\t', '\n']).to_owned();
    let mut lines = lines.into_iter();
    let closes: &[&str] = match lines.next().map(|l| bare(l.as_ref())).as_deref() {
        Some("---") => &["---", "..."],
        Some("+++") => &["+++"],
        _ => return 0,
    };
    let mut lines = lines.peekable();
    if lines.peek().is_none_or(|l| l.as_ref().trim().is_empty()) {
        return 0;
    }
    lines
        .position(|l| closes.contains(&bare(l.as_ref()).as_str()))
        .map_or(0, |i| i + 2)
}

/// Whether line 0 could open front matter (the closing line decides whether it does).
pub fn opens_front_matter(line: &str) -> bool {
    matches!(line.trim_end_matches([' ', '\t', '\n']), "---" | "+++")
}

/// The target of the link under char `at` in a line scanned into `ranges`: the `(url)` of a
/// Markdown link when `at` is anywhere from its `[` to its `)`, or a bare URL itself. `at` may sit
/// right after either, where the cursor lands after typing one. A Markdown target loses its
/// `"title"` and `<>`; whether it can be opened is up to the caller.
pub fn url_at(line: &str, ranges: &[StyledRange], at: usize) -> Option<String> {
    let chars: Vec<char> = line.chars().collect();
    let text = |start, end| chars[start..end].iter().collect::<String>();
    ranges
        .iter()
        .filter(|r| r.token == Token::LinkText)
        .find_map(|t| {
            // A Markdown link's text is followed by `](` and its URL; a bare URL by neither
            let url = ranges
                .iter()
                .find(|u| u.token == Token::LinkUrl && u.start == t.end + 2);
            match url {
                Some(u) if (t.start - 1..=u.end + 1).contains(&at) => {
                    let target = text(u.start, u.end);
                    let target = target.split_whitespace().next().unwrap_or("");
                    Some(
                        target
                            .trim_start_matches('<')
                            .trim_end_matches('>')
                            .to_owned(),
                    )
                }
                None if (t.start..=t.end).contains(&at) => Some(text(t.start, t.end)),
                _ => None,
            }
        })
}

/// `---`, `***`, `___` (spaces allowed in between, at least 3 marks)
fn is_rule(chars: &[char]) -> bool {
    let marks: Vec<char> = chars
        .iter()
        .copied()
        .filter(|c| !c.is_whitespace())
        .collect();
    marks.len() >= 3
        && matches!(marks[0], '-' | '*' | '_')
        && marks.iter().all(|&c| c == marks[0])
        && chars.iter().take_while(|&&c| c == ' ').count() <= 3
}

fn heading_level(chars: &[char]) -> Option<usize> {
    let level = chars.iter().take_while(|&&c| c == '#').count();
    let follows = chars.get(level).is_none_or(|&c| c == ' ');
    ((1..=6).contains(&level) && follows).then_some(level)
}

/// A list item's marker, parsed from the start of a line (after any quote marks).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListMarker {
    /// Leading spaces
    pub indent: usize,
    pub kind: MarkerKind,
    /// The task box: `None` without one, `Some(checked)` with `[ ]` / `[x]`
    pub task: Option<bool>,
    /// The marker itself with its space, after the indent and before any task box: 2 for `- `, 4
    /// for `10. `
    pub width: usize,
    /// Where the whole marker ends: indent, marker, space and task box
    pub end: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerKind {
    /// `-`, `*` or `+`
    Bullet(char),
    /// `1.` or `1)`
    Ordered { number: u32, delim: char },
}

/// The list marker at `from`: `- `, `* `, `+ `, `1. `, `1) `, optionally indented and followed
/// by a task box (`- [ ] `).
pub fn list_marker(chars: &[char], from: usize) -> Option<ListMarker> {
    let indent = chars[from..].iter().take_while(|&&c| c == ' ').count();
    let mut i = from + indent;
    let kind = match chars.get(i) {
        Some(&c @ ('-' | '*' | '+')) => {
            i += 1;
            MarkerKind::Bullet(c)
        }
        Some(c) if c.is_ascii_digit() => {
            let digits = chars[i..].iter().take_while(|c| c.is_ascii_digit()).count();
            let delim = match chars.get(i + digits) {
                Some(&d @ ('.' | ')')) if digits <= 9 => d,
                _ => return None,
            };
            let number = chars[i..i + digits]
                .iter()
                .collect::<String>()
                .parse()
                .ok()?;
            i += digits + 1;
            MarkerKind::Ordered { number, delim }
        }
        _ => return None,
    };
    if chars.get(i) != Some(&' ') {
        return None;
    }
    i += 1;
    let width = i - from - indent;
    let mut task = None;
    if let Some(['[', mark @ (' ' | 'x' | 'X'), ']']) = chars.get(i..i + 3)
        && chars.get(i + 3).is_none_or(|&c| c == ' ')
    {
        task = Some(*mark != ' ');
        i = (i + 4).min(chars.len());
    }
    Some(ListMarker {
        indent,
        kind,
        task,
        width,
        end: i,
    })
}

/// Inline passes: code → links → `**`/`__` → `*`/`_`. Matching is sequential, never backtracks and
/// never spans lines; unclosed markers stay unstyled.
fn scan_inline(chars: &[char], from: usize, out: &mut Vec<StyledRange>) {
    let n = chars.len();
    // Positions claimed by code, link URLs or delimiters; later passes skip them
    let mut taken = vec![false; n];
    let push =
        |out: &mut Vec<StyledRange>, taken: &mut [bool], r: Range<usize>, token, take: bool| {
            if take {
                taken[r.clone()].iter_mut().for_each(|t| *t = true);
            }
            out.push(StyledRange {
                start: r.start,
                end: r.end,
                token,
            });
        };

    // Inline code: a run of n backticks pairs with the next run of exactly n backticks
    let mut i = from;
    while i < n {
        if chars[i] != '`' {
            i += 1;
            continue;
        }
        let len = run_len(chars, i, '`');
        let close = (i + len..n).find(|&j| {
            chars[j] == '`' && (j == 0 || chars[j - 1] != '`') && run_len(chars, j, '`') == len
        });
        match close {
            Some(j) => {
                push(out, &mut taken, i..i + len, Token::CodeMark, true);
                push(out, &mut taken, i + len..j, Token::Code, true);
                push(out, &mut taken, j..j + len, Token::CodeMark, true);
                i = j + len;
            }
            None => i += len,
        }
    }

    // Links: [text](url)
    let mut i = from;
    while i < n {
        if chars[i] != '[' || taken[i] {
            i += 1;
            continue;
        }
        let close = (i + 1..n).find(|&j| chars[j] == ']' && !taken[j]);
        let Some(j) = close.filter(|&j| chars.get(j + 1) == Some(&'(')) else {
            i += 1;
            continue;
        };
        let Some(k) = (j + 2..n).find(|&k| chars[k] == ')' && !taken[k]) else {
            i += 1;
            continue;
        };
        push(out, &mut taken, i..i + 1, Token::LinkPunct, true);
        push(out, &mut taken, i + 1..j, Token::LinkText, false);
        push(out, &mut taken, j..j + 2, Token::LinkPunct, true);
        push(out, &mut taken, j + 2..k, Token::LinkUrl, true);
        push(out, &mut taken, k..k + 1, Token::LinkPunct, true);
        i = k + 1;
    }

    // Bare URLs: `http://`, `https://`, `www.`, outside code, link URLs and link text
    let linked: Vec<Range<usize>> = out
        .iter()
        .filter(|r| r.token == Token::LinkText)
        .map(|r| r.start..r.end)
        .collect();
    let mut i = from;
    while i < n {
        let free = !taken[i] && !linked.iter().any(|r| r.contains(&i));
        match bare_url(chars, &taken, i).filter(|_| free) {
            Some(end) => {
                push(out, &mut taken, i..end, Token::LinkText, true);
                i = end;
            }
            None => i += 1,
        }
    }

    // Strong before emphasis, so emphasis can nest inside strong text
    for (width, mark, content) in [
        (2, Token::StrongMark, Token::Strong),
        (1, Token::EmphMark, Token::Emph),
    ] {
        let mut i = from;
        while i + width <= n {
            let Some(d) = delimiter(chars, &taken, i, width).filter(|_| opens(chars, i, width))
            else {
                i += 1;
                continue;
            };
            let close = (i + width + 1..=n - width).find(|&j| {
                delimiter(chars, &taken, j, width) == Some(d) && closes(chars, j, width, d)
            });
            match close {
                Some(j) => {
                    push(out, &mut taken, i..i + width, mark, true);
                    push(out, &mut taken, i + width..j, content, false);
                    push(out, &mut taken, j..j + width, mark, true);
                    i = j + width;
                }
                None => i += 1,
            }
        }
    }
}

/// CJK and fullwidth punctuation: it ends a bare URL, so `x.io，还有` links only `x.io`.
const CJK_PUNCT: &str = "，。、；：！？「」『』（）《》〈〉【】…—～·";

/// The end of a bare URL starting at `at`, as GitHub autolinks it: a scheme or `www.` after a
/// non-ASCII-alphanumeric (or the line start, so `见https://…` works), running to whitespace, an
/// ASCII control char, `<`, `>`, CJK punctuation or a claimed char, minus trailing punctuation and
/// any `)` without a matching `(` inside the URL. Other non-ASCII letters stay in the URL
/// (`…/wiki/春`).
fn bare_url(chars: &[char], taken: &[bool], at: usize) -> Option<usize> {
    if at > 0 && chars[at - 1].is_ascii_alphanumeric() {
        return None;
    }
    let starts = |prefix: &str| {
        prefix.chars().enumerate().all(|(k, p)| {
            chars
                .get(at + k)
                .is_some_and(|c| c.eq_ignore_ascii_case(&p))
        })
    };
    let prefix = ["https://", "http://", "www."]
        .into_iter()
        .find(|p| starts(p))?
        .len();
    let mut end = (at..chars.len())
        .find(|&k| {
            let c = chars[k];
            taken[k]
                || c.is_whitespace()
                || c.is_control()
                || matches!(c, '<' | '>')
                || CJK_PUNCT.contains(c)
        })
        .unwrap_or(chars.len());
    loop {
        let unbalanced = || {
            let count = |c| chars[at..end].iter().filter(|&&x| x == c).count();
            count(')') > count('(')
        };
        match chars[end - 1] {
            '.' | ',' | ':' | ';' | '!' | '?' | '\'' | '"' | '*' | '_' | '~' => end -= 1,
            ')' if unbalanced() => end -= 1,
            c if CJK_PUNCT.contains(c) => end -= 1,
            _ => break,
        }
    }
    (end > at + prefix).then_some(end)
}

fn run_len(chars: &[char], at: usize, c: char) -> usize {
    chars[at..].iter().take_while(|&&x| x == c).count()
}

/// Whether `at` holds exactly `width` identical `*` or `_` (not part of a longer run, and not yet
/// claimed).
fn delimiter(chars: &[char], taken: &[bool], at: usize, width: usize) -> Option<char> {
    let d = *chars.get(at)?;
    let exact = matches!(d, '*' | '_')
        && (at..at + width).all(|k| chars.get(k) == Some(&d) && !taken[k])
        && (at == 0 || chars[at - 1] != d || taken[at - 1])
        && chars
            .get(at + width)
            .is_none_or(|&c| c != d || taken[at + width]);
    exact.then_some(d)
}

/// Opening delimiter: non-whitespace on the right; line start or a non-alphanumeric on the left
/// (so `snake_case` is not mistaken for emphasis).
fn opens(chars: &[char], at: usize, width: usize) -> bool {
    let right_ok = chars.get(at + width).is_some_and(|c| !c.is_whitespace());
    let left_ok = at == 0 || !chars[at - 1].is_alphanumeric();
    right_ok && left_ok
}

/// Closing delimiter: non-whitespace on the left; for `_`, the right side must also be line end or
/// a non-alphanumeric.
fn closes(chars: &[char], at: usize, width: usize, d: char) -> bool {
    let left_ok = at > 0 && !chars[at - 1].is_whitespace();
    let right_ok = d == '*' || chars.get(at + width).is_none_or(|c| !c.is_alphanumeric());
    left_ok && right_ok
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    state_in: BlockState,
    ranges: Vec<StyledRange>,
    state_out: BlockState,
}

/// Per-line cache of scan results. It only keeps a contiguous valid prefix starting at line 0 and
/// extends it forward when a later line is requested. The first `front` lines are front matter:
/// one whole-line `FrontMatter` range each, in and out of `Normal`.
#[derive(Debug, Default)]
pub struct HighlightCache {
    entries: Vec<Entry>,
    front: usize,
}

impl HighlightCache {
    /// The body's front matter line count, set after every edit and before `invalidate`. A change
    /// drops the cache, which then refills lazily.
    pub fn set_front(&mut self, front: usize) {
        if front != self.front {
            self.front = front;
            self.entries.clear();
        }
    }

    pub fn ranges(&mut self, rope: &Rope, line: usize) -> &[StyledRange] {
        while self.entries.len() <= line {
            let l = self.entries.len();
            let state_in = self
                .entries
                .last()
                .map_or(BlockState::Normal, |e| e.state_out);
            self.entries.push(scan(rope, l, state_in, self.front));
        }
        &self.entries[line].ranges
    }

    /// Rescans after an edit. `lines` are the affected logical lines before the edit, `inserted` is
    /// the net change in line count, and `rope` is the body after the edit. Rescanning starts at
    /// the edited line and stops at the first line whose entry state matches the cache, since every
    /// line after it is unchanged. Returns the number of lines rescanned.
    pub fn invalidate(&mut self, rope: &Rope, lines: Range<usize>, inserted: isize) -> usize {
        let first = lines.start;
        if first >= self.entries.len() {
            return 0;
        }
        // An edit in the front matter can move lines in or out of it with no state change to stop
        // at; the lines from it on refill lazily
        if lines.end > self.entries.len() || first < self.front {
            self.entries.truncate(first);
            return 0;
        }
        let new_count = (lines.len() as isize + inserted).max(0) as usize;
        let mut state = self.entries[first].state_in;
        let fresh: Vec<Entry> = (first..first + new_count)
            .map(|l| {
                let e = scan(rope, l, state, self.front);
                state = e.state_out;
                e
            })
            .collect();
        let mut rescanned = fresh.len();
        self.entries.splice(lines, fresh);
        for l in first + new_count..self.entries.len() {
            if self.entries[l].state_in == state {
                break;
            }
            self.entries[l] = scan(rope, l, state, self.front);
            state = self.entries[l].state_out;
            rescanned += 1;
        }
        rescanned
    }

    /// The front matter is the body's, and every cached line in `lines` starts in the previous
    /// line's output state and matches a fresh scan (for tests and debug assertions).
    pub fn is_consistent_in(&self, rope: &Rope, lines: Range<usize>) -> bool {
        self.front == front_matter_lines(rope.lines().map(std::borrow::Cow::from))
            && self.entries.len() <= rope.len_lines()
            && lines.filter(|&l| l < self.entries.len()).all(|l| {
                let e = &self.entries[l];
                let prev = if l == 0 {
                    BlockState::Normal
                } else {
                    self.entries[l - 1].state_out
                };
                e.state_in == prev && *e == scan(rope, l, e.state_in, self.front)
            })
    }

    pub fn is_consistent(&self, rope: &Rope) -> bool {
        self.is_consistent_in(rope, 0..self.entries.len())
    }
}

fn scan(rope: &Rope, line: usize, state_in: BlockState, front: usize) -> Entry {
    let text = line_text(rope, line);
    let (ranges, state_out) = if line < front {
        let range = StyledRange {
            start: 0,
            end: text.chars().count(),
            token: Token::FrontMatter,
        };
        (vec![range], BlockState::Normal)
    } else {
        scan_line(&text, state_in)
    };
    Entry {
        state_in,
        ranges,
        state_out,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::code::LangId;

    const FENCED: BlockState = BlockState::Fenced {
        fence: '`',
        len: 3,
        lang: None,
        code: CodeState::Normal,
    };

    fn fenced(fence: char, len: u8) -> BlockState {
        BlockState::Fenced {
            fence,
            len,
            lang: None,
            code: CodeState::Normal,
        }
    }

    /// Renders ranges in a snapshot-friendly form: one `Token  "text"` line per range.
    fn show(line: &str) -> String {
        let chars: Vec<char> = line.chars().collect();
        let (ranges, _) = scan_line(line, BlockState::Normal);
        let mut s = format!("{line}\n");
        for r in ranges {
            let text: String = chars[r.start..r.end].iter().collect();
            s += &format!("  {:?} {text:?}\n", r.token);
        }
        s
    }

    #[test]
    fn elements_snapshot() {
        let lines = [
            "# 一级标题",
            "### 三级 *强调* 标题",
            "*强调* 与 _下划线强调_",
            "**加粗** 与 __加粗__",
            "行内 `code` 和 ``含 ` 的代码``",
            "> 引用的一段话",
            "> > 嵌套引用",
            "- 无序列表",
            "* 星号列表",
            "12. 有序列表",
            "- [ ] 待办",
            "- [x] 已完成",
            "[链接文字](https://example.com/a_b_c)",
            "---",
            "* * *",
            "**加粗里有 *强调* 嵌套**",
            "*强调里有 **加粗** 嵌套*",
        ];
        insta::assert_snapshot!(lines.map(show).concat());
    }

    #[test]
    fn unclosed_and_false_positives_snapshot() {
        let lines = [
            "**未闭合的加粗",
            "*未闭合的强调",
            "`未闭合的代码",
            "[未闭合链接](http://x",
            "snake_case_name 不是强调",
            "2 * 3 * 4 不是强调",
            "** 两侧有空格 ** 不是加粗",
            "`*代码里*不是强调`",
            "#不是标题",
            "-不是列表",
        ];
        insta::assert_snapshot!(lines.map(show).concat());
    }

    /// Bare URLs, as (line, the LinkText runs the scanner finds)
    #[test]
    fn bare_urls() {
        let cases: [(&str, &[&str]); 23] = [
            ("see https://x.io/a_b now", &["https://x.io/a_b"]),
            ("http://x.io", &["http://x.io"]),
            ("www.x.io/path?q=1", &["www.x.io/path?q=1"]),
            ("HTTPS://X.IO", &["HTTPS://X.IO"]),
            ("end https://x.io.", &["https://x.io"]),
            (
                "list https://a.io, https://b.io; done",
                &["https://a.io", "https://b.io"],
            ),
            ("(see https://x.io)", &["https://x.io"]),
            (
                "https://en.wikipedia.org/wiki/Foo_(bar)",
                &["https://en.wikipedia.org/wiki/Foo_(bar)"],
            ),
            ("<https://x.io>", &["https://x.io"]),
            ("*https://x.io*", &["https://x.io"]),
            ("`https://x.io` in code", &[]),
            ("[text](https://x.io)", &["text"]),
            ("[see https://x.io](https://y.io)", &["see https://x.io"]),
            ("snake_case_name", &[]),
            ("xhttp://x.io", &[]),
            ("https://", &[]),
            ("www.", &[]),
            ("a https://x.io/`b` c", &["https://x.io/"]),
            ("见https://x.io，还有", &["https://x.io"]),
            (
                "见 https://zh.wikipedia.org/wiki/春 一文",
                &["https://zh.wikipedia.org/wiki/春"],
            ),
            ("https://x.io/文章，还有", &["https://x.io/文章"]),
            ("详见 https://x.io/路径。", &["https://x.io/路径"]),
            ("（见 https://x.io/页）", &["https://x.io/页"]),
        ];
        for (line, want) in cases {
            let chars: Vec<char> = line.chars().collect();
            let (ranges, _) = scan_line(line, BlockState::Normal);
            let got: Vec<String> = ranges
                .iter()
                .filter(|r| r.token == Token::LinkText)
                .map(|r| chars[r.start..r.end].iter().collect())
                .collect();
            assert_eq!(got, want, "{line:?}");
        }
        // Inside a URL, `_` is not emphasis
        let (ranges, _) = scan_line("https://x.io/_a_ b", BlockState::Normal);
        assert!(ranges.iter().all(|r| r.token != Token::Emph));
    }

    #[test]
    fn url_at_finds_the_link_under_the_cursor() {
        let at = |line: &str, at| url_at(line, &scan_line(line, BlockState::Normal).0, at);
        let md = "see [the docs](https://x.io/a \"Title\") now";
        // On `[`, the text, `](`, the URL, `)`, and right after it
        for i in [4, 5, 13, 14, 16, 30, 37, 38] {
            assert_eq!(at(md, i).as_deref(), Some("https://x.io/a"), "{i}");
        }
        // Before `[` and past the char after `)`
        for i in [0, 3, 39] {
            assert_eq!(at(md, i), None, "{i}");
        }
        let bare = "go https://x.io/p, then";
        assert_eq!(at(bare, 3).as_deref(), Some("https://x.io/p"));
        assert_eq!(
            at(bare, 17).as_deref(),
            Some("https://x.io/p"),
            "right after it"
        );
        assert_eq!(at(bare, 18), None, "past the comma");
        assert_eq!(at(bare, 2), None);
        assert_eq!(at("www.x.io", 0).as_deref(), Some("www.x.io"));
        assert_eq!(
            at("[a](<https://x.io/b c>)", 1).as_deref(),
            Some("https://x.io/b")
        );
        assert_eq!(
            at("[a](javascript:alert(1))", 1).as_deref(),
            Some("javascript:alert(1")
        );
        assert_eq!(at("[](https://x.io)", 0).as_deref(), Some("https://x.io"));
        assert_eq!(at("no link here", 3), None);
        assert_eq!(at("`https://x.io`", 3), None, "code is not a link");
    }

    #[test]
    fn list_markers() {
        use MarkerKind::*;
        let m = |indent, kind, task, width, end| {
            Some(ListMarker {
                indent,
                kind,
                task,
                width,
                end,
            })
        };
        let ord = |number, delim| Ordered { number, delim };
        let cases = [
            ("- a", m(0, Bullet('-'), None, 2, 2)),
            ("* a", m(0, Bullet('*'), None, 2, 2)),
            ("+ a", m(0, Bullet('+'), None, 2, 2)),
            ("- ", m(0, Bullet('-'), None, 2, 2)),
            ("1. a", m(0, ord(1, '.'), None, 3, 3)),
            ("7) a", m(0, ord(7, ')'), None, 3, 3)),
            ("10. a", m(0, ord(10, '.'), None, 4, 4)),
            ("123456789. a", m(0, ord(123456789, '.'), None, 11, 11)),
            ("    - a", m(4, Bullet('-'), None, 2, 6)),
            ("   12. a", m(3, ord(12, '.'), None, 4, 7)),
            ("- [ ] a", m(0, Bullet('-'), Some(false), 2, 6)),
            ("- [x] a", m(0, Bullet('-'), Some(true), 2, 6)),
            ("1. [X] a", m(0, ord(1, '.'), Some(true), 3, 7)),
            ("- [ ]", m(0, Bullet('-'), Some(false), 2, 5)),
            ("- [ ]a", m(0, Bullet('-'), None, 2, 2)),
            ("- [y] a", m(0, Bullet('-'), None, 2, 2)),
            ("-x", None),
            ("-", None),
            ("1.x", None),
            ("1.", None),
            ("1 a", None),
            ("1234567890. a", None),
            ("a. b", None),
            ("", None),
        ];
        for (line, want) in cases {
            let chars: Vec<char> = line.chars().collect();
            assert_eq!(list_marker(&chars, 0), want, "{line:?}");
        }
        // After quote marks, the indent counts from `from`
        let chars: Vec<char> = "> - a".chars().collect();
        assert_eq!(list_marker(&chars, 2), m(0, Bullet('-'), None, 2, 4));
    }

    /// A checked item's text after the marker is `Done`; the marker keeps its own range
    #[test]
    fn checked_task_text_is_done() {
        let done = |line: &str, state| {
            let (ranges, _) = scan_line(line, state);
            ranges
                .iter()
                .filter(|r| r.token == Token::Done)
                .map(|r| (r.start, r.end))
                .collect::<Vec<_>>()
        };
        let normal = BlockState::Normal;
        assert_eq!(done("- [x] 完成", normal), [(6, 8)]);
        assert_eq!(done("- [X] done", normal), [(6, 10)]);
        assert_eq!(done("* [x] *a*", normal), [(6, 9)]);
        assert_eq!(done("12. [x] b", normal), [(8, 9)]);
        assert_eq!(done("    - [x] nested", normal), [(10, 16)]);
        assert_eq!(done("- [x]", normal), [(5, 5)]);
        assert_eq!(done("- [ ] open", normal), []);
        assert_eq!(done("- [x]no space", normal), []);
        assert_eq!(done("- plain", normal), []);
        assert_eq!(done("> - [x] quoted", normal), []);
        assert_eq!(done("- [x] fenced", FENCED), []);
        let (ranges, _) = scan_line("- [x] a", normal);
        assert!(ranges.contains(&StyledRange {
            start: 0,
            end: 6,
            token: Token::ListMark
        }));
    }

    #[test]
    fn fence_state_transitions() {
        let tilde = fenced('~', 4);
        let rust = BlockState::Fenced {
            fence: '`',
            len: 3,
            lang: code::aliases::from_info("rust"),
            code: CodeState::Normal,
        };
        let cases = [
            ("```rust", BlockState::Normal, Token::FenceLine, rust),
            ("```", BlockState::Normal, Token::FenceLine, FENCED),
            ("   ```", BlockState::Normal, Token::FenceLine, FENCED),
            (
                "    ```",
                BlockState::Normal,
                Token::Code,
                BlockState::Normal,
            ), // indented 4: not a fence
            (
                "``` a`b",
                BlockState::Normal,
                Token::Code,
                BlockState::Normal,
            ), // info contains a backtick: not a fence
            ("~~~~", BlockState::Normal, Token::FenceLine, tilde),
            ("code **not bold**", FENCED, Token::FencedCode, FENCED),
            ("```", FENCED, Token::FenceLine, BlockState::Normal),
            ("````  ", FENCED, Token::FenceLine, BlockState::Normal),
            ("``", FENCED, Token::FencedCode, FENCED),
            ("```", tilde, Token::FencedCode, tilde),
            ("~~~", tilde, Token::FencedCode, tilde), // shorter than the opening fence
            ("~~~~~", tilde, Token::FenceLine, BlockState::Normal),
            ("``` info", FENCED, Token::FencedCode, FENCED), // no info after a closing fence
        ];
        for (line, state_in, first_token, state_out) in cases {
            let (ranges, out) = scan_line(line, state_in);
            assert_eq!(out, state_out, "{line:?}");
            if first_token == Token::Code {
                assert!(
                    ranges.iter().all(|r| r.token != Token::FenceLine),
                    "{line:?}"
                );
            } else {
                assert_eq!(
                    ranges.first().map(|r| r.token),
                    Some(first_token),
                    "{line:?}"
                );
            }
        }
    }

    fn cached(rope: &Rope) -> HighlightCache {
        let mut hl = HighlightCache::default();
        hl.ranges(rope, rope.len_lines() - 1);
        hl
    }

    #[test]
    fn incremental_rescan_stops_when_state_matches() {
        let text: String = ["a", "```", "code", "```", "b", "c", "d"]
            .map(|l| format!("{l}\n"))
            .concat();
        let mut rope = Rope::from_str(&text);
        let mut hl = cached(&rope);
        // A plain inline edit rescans only that line
        rope.insert(rope.line_to_char(4), "*x* ");
        assert_eq!(hl.invalidate(&rope, 4..5, 0), 1);
        assert!(hl.is_consistent(&rope));
        // A fence inserted before line 0 flips every later block state; the rescan runs to the end
        rope.insert(0, "```\n");
        let n = hl.invalidate(&rope, 0..1, 1);
        assert_eq!(n, rope.len_lines());
        assert!(hl.is_consistent(&rope));
        assert_eq!(hl.ranges(&rope, 5)[0].token, Token::FencedCode);
        // Typing a language into a fence line's info string changes the block's state, but the
        // closing fence resets it: the rescan stops after that (lines 0-2), not at the document end
        rope.insert(3, "rust");
        assert_eq!(hl.invalidate(&rope, 0..1, 0), 3);
        assert!(hl.is_consistent(&rope));
        // Delete a closing fence line (two lines merge into one)
        let at = rope.line_to_char(4);
        rope.remove(at - 1..at + 3);
        hl.invalidate(&rope, 3..5, -1);
        assert!(hl.is_consistent(&rope));
    }

    /// The code lexer's state rides in the block state, which the cache compares to stop
    /// rescanning: an edit above a code block, or inside it, must leave the block's coloring
    /// exactly as a fresh scan would, and an edit inside a block rescans no further than its end
    #[test]
    fn code_state_survives_incremental_rescans() {
        let text = [
            "para",
            "```rust",
            "let s = \"one",
            "two\"; /* open",
            "still comment */ fn x() {}",
            "```",
            "after",
            "```py",
            "x = 1",
            "```",
        ]
        .map(|l| format!("{l}\n"))
        .concat();
        let mut rope = Rope::from_str(&text);
        let mut hl = cached(&rope);
        let syntax = |hl: &mut HighlightCache, rope: &Rope, line: usize| -> Vec<Token> {
            hl.ranges(rope, line)
                .iter()
                .map(|r| r.token)
                .filter(|t| matches!(t, Token::Syntax(_)))
                .collect()
        };
        let before: Vec<_> = (0..rope.len_lines())
            .map(|l| syntax(&mut hl, &rope, l))
            .collect();
        assert_eq!(
            syntax(&mut hl, &rope, 4),
            [
                Token::Syntax(code::Token::Comment),
                Token::Syntax(code::Token::Keyword)
            ]
        );
        // Edit the line above the block: only that line is rescanned, the block keeps its colors
        rope.insert(0, "more ");
        assert_eq!(hl.invalidate(&rope, 0..1, 0), 1);
        assert!(hl.is_consistent(&rope));
        for (l, want) in before.iter().enumerate() {
            assert_eq!(&syntax(&mut hl, &rope, l), want, "line {l}");
        }
        // Close the string early inside the block: the lines after it change state, and the
        // rescan stops at the closing fence (lines 2-5), not at the next block
        let at = rope.line_to_char(2) + "let s = \"one".chars().count();
        rope.insert(at, "\"");
        assert_eq!(hl.invalidate(&rope, 2..3, 0), 4);
        assert!(hl.is_consistent(&rope));
        assert_eq!(syntax(&mut hl, &rope, 8), before[8]);
        // Undo it: back to the original coloring
        rope.remove(at..at + 1);
        hl.invalidate(&rope, 2..3, 0);
        assert!(hl.is_consistent(&rope));
        for (l, want) in before.iter().enumerate() {
            assert_eq!(&syntax(&mut hl, &rope, l), want, "line {l}");
        }
    }

    /// Every line of `text` from the top, as (text, code token) for the Syntax ranges
    fn syntax_of(text: &str) -> Vec<Vec<(String, code::Token)>> {
        let mut state = BlockState::Normal;
        text.lines()
            .map(|line| {
                let (ranges, next) = scan_line(line, state);
                state = next;
                let chars: Vec<char> = line.chars().collect();
                ranges
                    .iter()
                    .filter_map(|r| match r.token {
                        Token::Syntax(t) => Some((chars[r.start..r.end].iter().collect(), t)),
                        _ => None,
                    })
                    .collect()
            })
            .collect()
    }

    #[test]
    fn fence_info_string_picks_the_language() {
        let lang = |line: &str| match scan_line(line, BlockState::Normal).1 {
            BlockState::Fenced { lang, .. } => lang,
            BlockState::Normal => panic!("{line:?} is not a fence"),
        };
        let rust = code::aliases::from_info("rust");
        assert!(rust.is_some());
        for line in [
            "```rust",
            "```Rust,no_run",
            "  ``` rs ignore",
            "~~~rust title=\"x\"",
        ] {
            assert_eq!(lang(line), rust, "{line:?}");
        }
        assert_eq!(lang("```{.python}"), code::aliases::from_info("py"));
        assert_eq!(lang("```text"), Some(LangId::PLAIN));
        for line in ["```", "```haskell", "~~~ {r}"] {
            assert_eq!(lang(line), None, "{line:?}");
        }
    }

    /// Without a known language, a block is one FencedCode range per line, as before the lexer
    #[test]
    fn unknown_or_plain_blocks_stay_whole_line() {
        for info in ["", "haskell", "text", "console"] {
            let text = format!("```{info}\nlet s = \"x\"; // c\n```");
            let mut state = BlockState::Normal;
            for line in text.lines() {
                let (ranges, next) = scan_line(line, state);
                assert_eq!(ranges.len(), 1, "{info:?} {line:?}");
                state = next;
            }
            assert_eq!(state, BlockState::Normal);
        }
    }

    /// An unclosed comment or string ends with the block: the closing fence resets the lexer, the
    /// text after it is Markdown again, and the next block starts fresh
    #[test]
    fn closing_fence_resets_the_code_state() {
        let text = "```c\n/* never closed\nint x;\n```\n*emphasis* after\n```js\nlet y = 1;\n```";
        let syntax = syntax_of(text);
        assert_eq!(syntax[2], [("int x;".to_string(), code::Token::Comment)]);
        let (ranges, _) = scan_line("*emphasis* after", BlockState::Normal);
        assert!(ranges.iter().any(|r| r.token == Token::Emph));
        assert_eq!(
            syntax[6],
            [
                ("let".to_string(), code::Token::Keyword),
                ("1".to_string(), code::Token::Number)
            ]
        );
    }

    /// A longer fence holds a shorter one as code: a Markdown block that shows a fence
    #[test]
    fn shorter_fence_inside_a_block_is_code() {
        let text = "````markdown\n# Title\n```rust\nfn main() {}\n```\n````\nafter";
        let syntax = syntax_of(text);
        assert_eq!(syntax[1], [("# Title".to_string(), code::Token::Keyword)]);
        // Markdown's lexer leaves the inner fence and code plain, rather than lexing it as Rust
        assert!(syntax[3].is_empty());
        let mut state = BlockState::Normal;
        for line in text.lines().take(6) {
            state = scan_line(line, state).1;
        }
        assert_eq!(state, BlockState::Normal);
    }

    /// Every row of the design's recognition table, as (body text, front matter lines)
    #[test]
    fn front_matter_recognition() {
        let cases = [
            ("---\ntitle: x\n---\nbody", 3),
            ("---\ntitle: x\n---\n", 3),
            ("---\ntitle: x\n---", 3),
            ("---\na: 1\nb: 2\n...\nbody", 4),
            ("+++\ntitle = \"x\"\n+++\nbody", 3),
            ("+++\ntitle = \"x\"\n...\n+++\n", 4),
            ("---\na\n+++\n---\n", 4),
            ("--- \t\na: 1\n---  \n", 3),
            ("---\n---\n", 2),
            ("---\n...", 2),
            ("---\n一段话\n---\n", 3),
            ("---\na: 1\n---\nb\n---\n", 3),
            // Not front matter
            ("\n---\na: 1\n---\n", 0),
            ("---\n\n正文\n---\n", 0),
            ("---\n \na: 1\n---\n", 0),
            ("---\na: 1\nno closing line", 0),
            ("---\na: 1\n", 0),
            ("---", 0),
            ("---\n", 0),
            ("----\na: 1\n----\n", 0),
            ("---\na: 1\n----\n", 0),
            (" ---\na: 1\n---\n", 0),
            ("---\na: 1\n ---\n", 0),
            ("- - -\na: 1\n---\n", 0),
            ("+++\na = 1\n---\n", 0),
            ("+++\na = 1\n...\n", 0),
            ("{\n\"a\": 1\n}\n", 0),
            ("# T\n\n---\nk: v\n---\n", 0),
            ("", 0),
        ];
        for (text, want) in cases {
            assert_eq!(front_matter_lines(text.split('\n')), want, "{text:?}");
            // The rope's lines keep their `\n`
            let rope = Rope::from_str(text);
            let got = front_matter_lines(rope.lines().map(std::borrow::Cow::from));
            assert_eq!(got, want, "rope {text:?}");
        }
    }

    /// Inside the block every line is one FrontMatter range, whatever it looks like; the line
    /// after it starts in Normal, so Markdown and fenced code work as before
    #[test]
    fn front_matter_scans_as_whole_lines() {
        let text = "---\ntitle: *x* `y` [a](b)\n- [x] tag\n# not a heading\n```\n---\n```rust\nlet a = 1;\n```\n- item\n---\n";
        let rope = Rope::from_str(text);
        let mut hl = HighlightCache::default();
        hl.set_front(6);
        for line in 0..6 {
            let len = line_text(&rope, line).chars().count();
            let want = [StyledRange {
                start: 0,
                end: len,
                token: Token::FrontMatter,
            }];
            assert_eq!(hl.ranges(&rope, line), want, "line {line}");
        }
        assert_eq!(hl.ranges(&rope, 6)[0].token, Token::FenceLine);
        assert!(
            hl.ranges(&rope, 7)
                .iter()
                .any(|r| r.token == Token::Syntax(code::Token::Keyword))
        );
        assert_eq!(hl.ranges(&rope, 8)[0].token, Token::FenceLine);
        assert_eq!(hl.ranges(&rope, 9)[0].token, Token::ListMark);
        assert_eq!(hl.ranges(&rope, 10)[0].token, Token::Rule);
        assert!(hl.is_consistent(&rope));
        // Without front matter the same lines are Markdown again
        hl.set_front(0);
        assert_eq!(hl.ranges(&rope, 0)[0].token, Token::Rule);
        assert_eq!(hl.ranges(&rope, 3)[0].token, Token::HeadingMark);
        assert_eq!(hl.ranges(&rope, 4)[0].token, Token::FenceLine);
    }

    /// An edit inside the block that keeps its length still moves lines out of it: `---\n...\n`
    /// with `---\n` typed on top is a two-line block over a `...` paragraph line
    #[test]
    fn front_matter_edit_rescans_shifted_lines() {
        let mut rope = Rope::from_str("---\n...\nbody\n");
        let mut hl = HighlightCache::default();
        hl.set_front(2);
        hl.ranges(&rope, 2);
        rope.insert(0, "---\n");
        hl.set_front(2);
        hl.invalidate(&rope, 0..1, 1);
        hl.ranges(&rope, 3);
        assert!(hl.is_consistent(&rope));
        assert!(
            hl.ranges(&rope, 2).is_empty(),
            "`...` is a paragraph line again"
        );
    }

    #[test]
    fn invalidate_beyond_cached_prefix_is_lazy() {
        let mut rope = Rope::from_str("a\nb\nc\nd\n");
        let mut hl = HighlightCache::default();
        hl.ranges(&rope, 1);
        rope.insert(rope.line_to_char(3), "```\n");
        assert_eq!(hl.invalidate(&rope, 3..4, 1), 0);
        assert!(hl.is_consistent(&rope));
        assert_eq!(hl.ranges(&rope, 4)[0].token, Token::FencedCode);
    }
}
