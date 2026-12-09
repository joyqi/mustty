//! Editor: Document + Cursor + History + Focus + register, plus two caches derived from the body.
//!
//! The body's single write path is `Editor::replace`, which also invalidates the affected logical lines in WrapCache and HighlightCache.
//! Typing, deleting, pasting, cutting, register paste, undo, and redo all go through it; every user
//! edit to the body is a set of splices that `Editor::commit` writes and records as one Transaction. The Editor owns `doc` and both caches;
//! outside code can only read through `doc()` and fill the caches lazily through `view()`.

pub mod cursor;
pub mod document;
pub mod history;
pub mod ops;

use std::ops::Range;
use std::path::PathBuf;
use web_time::Instant;

use ropey::Rope;
use unicode_segmentation::UnicodeSegmentation;

use crate::action::{Action, Motion, Target as MoveTarget};
use crate::markdown::HighlightCache;
use crate::text::count::count_words;
use crate::text::grapheme::{next_boundary, prev_boundary};
use crate::text::wrap::{WrapCache, line_text};
use cursor::Cursor;
use document::{DiskStamp, Document};
use history::{Edit, EditKind, History, Snapshot, Target};
use ops::Splice;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Title,
    Body,
}

/// The internal register. Linewise contents (from `DeleteLine`) paste onto the next line; charwise contents paste at the cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Register {
    pub text: String,
    pub linewise: bool,
}

/// Side effects of `apply` that the App must handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    None,
    /// Text was copied / cut; the App writes it to the system clipboard (OSC 52)
    Copied(String),
}

pub struct Editor {
    doc: Document,
    wrap: WrapCache,
    highlight: HighlightCache,
    pub cursor: Cursor,
    /// Char index within the title.
    pub title_cursor: usize,
    pub focus: Focus,
    history: History,
    saved_revision: u64,
    register: Option<Register>,
    /// Body word count, updated incrementally in `replace` from the affected lines (words never span lines, so the per-line sum is the total)
    body_words: usize,
    /// The front matter's share of `body_words`, recounted when an edit reaches the block (it is small)
    front_words: usize,
}

impl Editor {
    pub fn new(doc: Document, wrap_width: u16, tab_width: u16) -> Self {
        let saved_revision = doc.revision();
        let body_words = count_words(&doc.body().to_string());
        let front_words = words_in(doc.body(), 0..doc.front());
        let mut highlight = HighlightCache::default();
        highlight.set_front(doc.front());
        // The writing starts under the front matter; the view still opens at the top
        let mut cursor = Cursor::default();
        cursor.set(doc.title_at());
        Self {
            doc,
            wrap: WrapCache::new(wrap_width, tab_width),
            highlight,
            cursor,
            title_cursor: 0,
            focus: Focus::Body,
            history: History::default(),
            saved_revision,
            register: None,
            body_words,
            front_words,
        }
    }

    /// Word count of title + body, without the front matter.
    pub fn word_count(&self) -> usize {
        count_words(self.doc.title_text()) + self.body_words - self.front_words
    }

    pub fn doc(&self) -> &Document {
        &self.doc
    }

    /// For rendering / scrolling: the body is read-only, the caches can be filled lazily (this cannot write the body).
    pub fn view(&mut self) -> (&Document, &mut WrapCache, &mut HighlightCache) {
        (&self.doc, &mut self.wrap, &mut self.highlight)
    }

    pub fn register(&self) -> Option<&Register> {
        self.register.as_ref()
    }

    /// The non-empty selection in the body.
    pub fn selection(&self) -> Option<Range<usize>> {
        self.cursor
            .selection()
            .filter(|_| self.focus == Focus::Body)
    }

    pub fn is_dirty(&self) -> bool {
        self.doc.revision() != self.saved_revision
    }

    /// A save succeeded: record the path and disk stamp. Saving always closes the current merge group.
    pub fn mark_saved(&mut self, path: PathBuf, stamp: DiskStamp) {
        self.doc.meta.path = Some(path);
        self.doc.meta.stamp = Some(stamp);
        self.saved_revision = self.doc.revision();
        self.history.seal();
    }

    /// Run one edit / motion action. `page` is the number of visual rows for PageUp/PageDown.
    /// Save, quit, and the prompt are handled by the App; M4 actions are ignored here.
    pub fn apply(&mut self, action: &Action, page: isize, now: Instant) -> Effect {
        match action {
            Action::Undo => self.undo(),
            Action::Redo => self.redo(),
            &Action::MoveTo(target, extend) => {
                self.history.seal();
                self.move_to(target, extend);
                return Effect::None;
            }
            Action::Move(..) | Action::SelectAll | Action::Cancel => self.history.seal(),
            _ => {}
        }
        let focus = self.focus;
        let effect = match focus {
            Focus::Title => self.apply_title(action, now),
            Focus::Body => self.apply_body(action, page, now),
        };
        if self.focus != focus {
            self.history.seal();
        }
        effect
    }

    /// The spaces Tab inserts in the body: the count is WrapCache's tab_width, the same value soft wrap and rendering use.
    pub fn tab_spaces(&self) -> String {
        " ".repeat(self.wrap.tab_width() as usize)
    }

    fn apply_body(&mut self, action: &Action, page: isize, now: Instant) -> Effect {
        let rope = self.doc.body();
        let head = self.cursor.head;
        let sel = self.cursor.selection();
        let at_cursor = sel.clone().unwrap_or(head..head);
        if sel.is_none() {
            let mut cx = ops::Ctx {
                rope,
                marks: &mut self.highlight,
                head,
                tab_width: self.wrap.tab_width() as usize,
            };
            if let Some(change) = ops::intent(action, &mut cx) {
                if !change.splices.is_empty() {
                    self.commit(change.splices, change.head, EditKind::Other, now);
                }
                return Effect::None;
            }
        }
        match action {
            Action::Insert(s) => {
                let single = sel.is_none() && s.graphemes(true).count() == 1;
                let kind = if single {
                    EditKind::Insert
                } else {
                    EditKind::Other
                };
                self.change(Target::Body, at_cursor, s, kind, now);
            }
            Action::Paste(s) => {
                let s = s.replace("\r\n", "\n").replace('\r', "\n");
                self.change(Target::Body, at_cursor, &s, EditKind::Other, now);
            }
            Action::Tab => return self.apply_body(&Action::Insert(self.tab_spaces()), page, now),
            Action::Newline => self.change(Target::Body, at_cursor, "\n", EditKind::Other, now),
            Action::DeleteBack | Action::DeleteForward | Action::DeleteWordBack
                if sel.is_some() =>
            {
                self.change(Target::Body, at_cursor, "", EditKind::Other, now);
            }
            Action::DeleteBack if head > 0 => {
                let prev = Cursor::prev(rope, head);
                self.change(Target::Body, prev..head, "", EditKind::DeleteBack, now);
            }
            Action::DeleteForward if head < rope.len_chars() => {
                let next = Cursor::next(rope, head);
                self.change(Target::Body, head..next, "", EditKind::DeleteForward, now);
            }
            Action::DeleteWordBack if head > 0 => {
                let start = Cursor::word_left(rope, head);
                self.change(Target::Body, start..head, "", EditKind::Other, now);
            }
            Action::Move(motion, extend) => self.motion(*motion, *extend, page),
            Action::SelectAll => {
                let end = rope.len_chars();
                self.cursor.set(end);
                self.cursor.anchor = Some(0);
            }
            Action::Cancel => self.cursor.anchor = None,
            Action::Copy | Action::Cut => {
                // Nothing selected, but an anchor equal to the head may still be set: drop it so a
                // later motion cannot grow it into a selection nobody made
                let Some(range) = sel else {
                    self.cursor.anchor = None;
                    return Effect::None;
                };
                let text = rope.slice(range.clone()).to_string();
                self.register = Some(Register {
                    text: text.clone(),
                    linewise: false,
                });
                if *action == Action::Cut {
                    self.change(Target::Body, range, "", EditKind::Other, now);
                }
                return Effect::Copied(text);
            }
            Action::PasteRegister => self.paste_register(now),
            Action::DeleteLine => {
                let line = rope.char_to_line(head);
                self.delete_lines(line, line, now);
            }
            &Action::Delete(motion) => self.delete_motion(motion, page, now),
            &Action::Replace(c) => {
                let line = rope.char_to_line(head);
                let end = rope.line_to_char(line) + line_text(rope, line).chars().count();
                // An empty line has no character to replace
                if head < end {
                    let next = Cursor::next(rope, head);
                    let text = c.to_string();
                    self.change_to(Target::Body, head..next, &text, head, EditKind::Other, now);
                }
            }
            Action::OpenLineBelow => {
                let line = rope.char_to_line(head);
                let end = rope.line_to_char(line) + line_text(rope, line).chars().count();
                self.change(Target::Body, end..end, "\n", EditKind::Other, now);
            }
            Action::OpenLineAbove => {
                let start = rope.line_to_char(rope.char_to_line(head));
                self.change_to(
                    Target::Body,
                    start..start,
                    "\n",
                    start,
                    EditKind::Other,
                    now,
                );
            }
            _ => {}
        }
        Effect::None
    }

    fn motion(&mut self, motion: Motion, extend: bool, page: isize) {
        let rope = self.doc.body();
        let wrap = &mut self.wrap;
        let head = self.cursor.head;
        // Without extend, ←/→ first collapse the selection to the matching end
        if let (false, Some(sel)) = (extend, self.cursor.selection()) {
            match motion {
                Motion::Left => return self.cursor.set(sel.start),
                Motion::Right => return self.cursor.set(sel.end),
                _ => {}
            }
        }
        let anchor = extend.then(|| self.cursor.anchor.unwrap_or(head));
        let c = &mut self.cursor;
        match motion {
            Motion::Left => c.move_left(rope, wrap),
            Motion::Right => c.move_right(rope, wrap),
            Motion::Up => {
                let pos = c.visual(rope, wrap);
                if (pos.line, pos.row) == (0, 0) && !extend {
                    self.focus = Focus::Title;
                    self.title_cursor = self.doc.title_text().chars().count();
                } else {
                    c.move_vertical(rope, wrap, -1);
                }
            }
            Motion::Down => c.move_vertical(rope, wrap, 1),
            Motion::PageUp => c.move_vertical(rope, wrap, -page),
            Motion::PageDown => c.move_vertical(rope, wrap, page),
            Motion::LineStart => c.move_row_start(rope, wrap),
            Motion::LineEnd => c.move_row_end(rope, wrap),
            Motion::DocStart => c.set(0),
            Motion::DocEnd => c.set(rope.len_chars()),
            Motion::WordLeft => c.set(Cursor::word_left(rope, head)),
            Motion::WordRight => c.set(Cursor::word_right(rope, head)),
            Motion::WordEnd => c.set(Cursor::word_end(rope, head)),
        }
        self.cursor.anchor = anchor;
    }

    /// Mouse positioning: in the body, `extend` keeps or starts a selection; in the title, only the title cursor moves.
    fn move_to(&mut self, target: MoveTarget, extend: bool) {
        match target {
            MoveTarget::Body(at) => {
                let from_body = self.focus == Focus::Body;
                self.focus = Focus::Body;
                let anchor =
                    (extend && from_body).then(|| self.cursor.anchor.unwrap_or(self.cursor.head));
                self.cursor.set(at.min(self.doc.body().len_chars()));
                self.cursor.anchor = anchor;
            }
            MoveTarget::Title(at) => {
                self.focus = Focus::Title;
                self.title_cursor = at.min(self.doc.title_text().chars().count());
            }
        }
    }

    fn paste_register(&mut self, now: Instant) {
        let Some(reg) = self.register.clone() else {
            return;
        };
        let rope = self.doc.body();
        let head = self.cursor.head;
        if let Some(sel) = self.cursor.selection() {
            return self.change(Target::Body, sel, &reg.text, EditKind::Other, now);
        }
        if !reg.linewise {
            return self.change(Target::Body, head..head, &reg.text, EditKind::Other, now);
        }
        let line = rope.char_to_line(head);
        // Put the cursor at the start of the pasted line
        let (at, text, head) = if line + 1 < rope.len_lines() {
            let at = rope.line_to_char(line + 1);
            (at, reg.text.clone(), at)
        } else {
            // There is no line start after the last line to insert at: add a newline first
            let body = reg.text.strip_suffix('\n').unwrap_or(&reg.text);
            let at = rope.len_chars();
            (at, format!("\n{body}"), at + 1)
        };
        self.change_to(Target::Body, at..at, &text, head, EditKind::Other, now);
    }

    /// Cut logical lines `first..=last` into the register (linewise). When they run to the end of
    /// the body they go together with the newline before them, so no empty line is left.
    fn delete_lines(&mut self, first: usize, last: usize, now: Instant) {
        let rope = self.doc.body();
        let start = rope.line_to_char(first);
        let text: String = (first..=last)
            .map(|l| format!("{}\n", line_text(rope, l)))
            .collect();
        let (range, head_after) = if last + 1 < rope.len_lines() {
            (start..rope.line_to_char(last + 1), start)
        } else if first > 0 {
            (start - 1..rope.len_chars(), rope.line_to_char(first - 1))
        } else {
            (0..rope.len_chars(), 0)
        };
        self.register = Some(Register {
            text,
            linewise: true,
        });
        self.change_to(Target::Body, range, "", head_after, EditKind::Other, now);
    }

    /// vim `d` + motion. `gg` / `G` are linewise from the cursor's line; the rest are charwise
    /// with vim's ranges: exclusive, except `e` (through the end of the word) and `$` (through
    /// the last character, which here is the row end the motion stops after). `h` / `l` never
    /// leave the line and `w` stops at its end, so none of them joins lines; `b` at the start of
    /// a line takes the last word of the line above, linewise when that word starts the line.
    /// Nothing to delete leaves the body and the register alone.
    fn delete_motion(&mut self, motion: Motion, page: isize, now: Instant) {
        let rope = self.doc.body();
        let head = self.cursor.head;
        let line = rope.char_to_line(head);
        let start = rope.line_to_char(line);
        let end = start + line_text(rope, line).chars().count();
        let range = match motion {
            Motion::DocStart => return self.delete_lines(0, line, now),
            Motion::DocEnd => return self.delete_lines(line, rope.len_lines() - 1, now),
            Motion::Left if head > start => Cursor::prev(rope, head)..head,
            Motion::Right if head < end => head..Cursor::next(rope, head),
            Motion::Left | Motion::Right => return,
            Motion::WordRight => head..Cursor::word_right(rope, head).min(end),
            Motion::WordEnd => {
                let to = Cursor::word_end(rope, head);
                let line_end = |at| {
                    let l = rope.char_to_line(at);
                    at == rope.line_to_char(l) + line_text(rope, l).chars().count()
                };
                // Only an empty line can leave `to` at a line end; there is nothing to take there
                if line_end(to) {
                    head..to
                } else {
                    head..Cursor::next(rope, to)
                }
            }
            Motion::WordLeft if head == start && line > 0 => {
                // vim's `b` from column 0 lands on the last word of the line above; the range then
                // ends at that line's end, and covers the whole line if the word starts it
                let above = line - 1;
                let above_start = rope.line_to_char(above);
                let mut to = Cursor::word_left(rope, head);
                if to > above_start {
                    to = Cursor::word_left(rope, to);
                }
                let text = line_text(rope, above);
                let indent = text.chars().take_while(|c| c.is_whitespace()).count();
                if to <= above_start + indent {
                    return self.delete_lines(above, above, now);
                }
                to..head - 1
            }
            Motion::WordLeft => Cursor::word_left(rope, head)..head,
            Motion::LineStart | Motion::LineEnd => {
                let saved = self.cursor;
                self.motion(motion, false, page);
                let to = self.cursor.head;
                self.cursor = saved;
                to.min(head)..to.max(head)
            }
            // Not operator motions (see the keymap)
            Motion::Up | Motion::Down | Motion::PageUp | Motion::PageDown => return,
        };
        if range.is_empty() {
            return;
        }
        let rope = self.doc.body();
        self.register = Some(Register {
            text: rope.slice(range.clone()).to_string(),
            linewise: false,
        });
        let at = range.start;
        self.change_to(Target::Body, range, "", at, EditKind::Other, now);
    }

    fn apply_title(&mut self, action: &Action, now: Instant) -> Effect {
        let text = self.doc.title_text();
        let len = text.chars().count();
        let at = self.title_cursor;
        match action {
            // The title is a single line
            Action::Insert(s) | Action::Paste(s) => {
                let s = s.replace("\r\n", " ").replace(['\r', '\n'], " ");
                let kind = match action {
                    Action::Insert(_) if s.graphemes(true).count() == 1 => EditKind::Insert,
                    _ => EditKind::Other,
                };
                self.change(Target::Title, at..at, &s, kind, now);
            }
            Action::PasteRegister => {
                if let Some(reg) = &self.register {
                    let s = reg.text.trim_end_matches('\n').replace('\n', " ");
                    self.change(Target::Title, at..at, &s, EditKind::Other, now);
                }
            }
            Action::DeleteBack if at > 0 => {
                let prev = prev_boundary(text, at);
                self.change(Target::Title, prev..at, "", EditKind::DeleteBack, now);
            }
            Action::DeleteForward if at < len => {
                let next = next_boundary(text, at);
                self.change(Target::Title, at..next, "", EditKind::DeleteForward, now);
            }
            Action::DeleteWordBack if at > 0 => {
                let start = Cursor::word_left(&Rope::from_str(text), at);
                self.change(Target::Title, start..at, "", EditKind::Other, now);
            }
            // Tab means nothing in a single-line title, so it leaves the title like Enter / ↓
            Action::Newline | Action::Tab | Action::Move(Motion::Down | Motion::DocStart, _) => {
                self.focus = Focus::Body;
                self.cursor.set(0);
            }
            Action::Move(Motion::DocEnd, _) => {
                self.focus = Focus::Body;
                self.cursor.set(self.doc.body().len_chars());
            }
            Action::SelectAll => {
                self.focus = Focus::Body;
                return self.apply_body(action, 0, now);
            }
            Action::Move(Motion::Left, _) => self.title_cursor = prev_boundary(text, at),
            Action::Move(Motion::Right, _) => self.title_cursor = next_boundary(text, at),
            Action::Move(Motion::WordLeft, _) => {
                self.title_cursor = Cursor::word_left(&Rope::from_str(text), at)
            }
            Action::Move(Motion::WordRight, _) => {
                self.title_cursor = Cursor::word_right(&Rope::from_str(text), at)
            }
            Action::Move(Motion::LineStart, _) => self.title_cursor = 0,
            Action::Move(Motion::LineEnd, _) => self.title_cursor = len,
            _ => {}
        }
        Effect::None
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            focus: self.focus,
            cursor: self.cursor,
            title_cursor: self.title_cursor,
            revision: self.doc.revision(),
        }
    }

    fn restore(&mut self, s: Snapshot) {
        self.focus = s.focus;
        self.cursor = s.cursor;
        self.title_cursor = s.title_cursor;
        self.doc.set_revision(s.revision);
    }

    /// One user edit, with the cursor placed after the inserted text.
    fn change(
        &mut self,
        target: Target,
        range: Range<usize>,
        text: &str,
        kind: EditKind,
        now: Instant,
    ) {
        let head = range.start + text.chars().count();
        self.change_to(target, range, text, head, kind, now);
    }

    /// One user edit: write, put the cursor at `head`, and record it in History.
    fn change_to(
        &mut self,
        target: Target,
        range: Range<usize>,
        text: &str,
        head: usize,
        kind: EditKind,
        now: Instant,
    ) {
        if target == Target::Body {
            let splice = Splice {
                range,
                text: text.to_owned(),
            };
            return self.commit(vec![splice], head, kind, now);
        }
        let before = self.snapshot();
        let deleted = self.write(target, range.clone(), text);
        self.title_cursor = head;
        let edit = Edit {
            target,
            at: range.start,
            deleted,
            inserted: text.to_owned(),
        };
        self.history
            .record(vec![edit], kind, before, self.snapshot(), now);
    }

    /// Every body edit goes through here: write the splices (non-overlapping, in coordinates
    /// before the edit), let `ops::settle` fix up the lines they touched, put the cursor at `head`
    /// (after the edit, moved past the fixes), and record all of it as one Transaction.
    fn commit(&mut self, splices: Vec<Splice>, head: usize, kind: EditKind, now: Instant) {
        let before = self.snapshot();
        let rope = self.doc.body();
        let from = splices.iter().map(|s| s.range.start).min().unwrap_or(0);
        let to = splices.iter().map(|s| s.range.end).max().unwrap_or(0);
        let (first, last) = (rope.char_to_line(from), rope.char_to_line(to));
        let count = rope.len_lines();
        let shape = ops::shape(rope, &mut self.highlight, first..last + 1, from..to);
        let mut edits = self.write_splices(splices);
        let rope = self.doc.body();
        let end = (last + 1 + rope.len_lines())
            .saturating_sub(count)
            .max(first + 1);
        let fixes = ops::settle(rope, &mut self.highlight, first..end, &shape);
        let head = ops::map(head, &fixes);
        edits.extend(self.write_splices(fixes));
        self.cursor.set(head);
        self.history
            .record(edits, kind, before, self.snapshot(), now);
    }

    /// Writes splices back to front, so each one's coordinates still hold when it is written;
    /// returns the edits in the order written (undo replays them in reverse).
    fn write_splices(&mut self, mut splices: Vec<Splice>) -> Vec<Edit> {
        splices.sort_by_key(|s| std::cmp::Reverse(s.range.start));
        splices
            .into_iter()
            .map(|s| Edit {
                target: Target::Body,
                at: s.range.start,
                deleted: self.write(Target::Body, s.range, &s.text),
                inserted: s.text,
            })
            .collect()
    }

    fn undo(&mut self) {
        let Some(tx) = self.history.undo() else {
            return;
        };
        for e in tx.edits.iter().rev() {
            self.write(
                e.target,
                e.at..e.at + e.inserted.chars().count(),
                &e.deleted,
            );
        }
        self.restore(tx.before);
    }

    fn redo(&mut self) {
        let Some(tx) = self.history.redo() else {
            return;
        };
        for e in &tx.edits {
            self.write(
                e.target,
                e.at..e.at + e.deleted.chars().count(),
                &e.inserted,
            );
        }
        self.restore(tx.after);
    }

    /// Replace a char range of the body or title; return the deleted text.
    fn write(&mut self, target: Target, range: Range<usize>, text: &str) -> String {
        match target {
            Target::Body => {
                let deleted = self.doc.body().slice(range.clone()).to_string();
                self.replace(range, text);
                deleted
            }
            Target::Title => {
                let title = self.doc.title_text();
                let byte = |i: usize| title.char_indices().nth(i).map_or(title.len(), |(b, _)| b);
                let (start, end) = (byte(range.start), byte(range.end));
                let deleted = title[start..end].to_owned();
                let new = [&title[..start], text, &title[end..]].concat();
                self.doc.set_title(new);
                deleted
            }
        }
    }

    /// The body's single write path: write the body and invalidate the affected logical lines in both caches.
    fn replace(&mut self, range: Range<usize>, text: &str) {
        let rope = self.doc.body();
        let first = rope.char_to_line(range.start);
        let lines = first..rope.char_to_line(range.end) + 1;
        let before = rope.len_lines();
        let old_front = self.doc.front();
        let old_words = words_in(rope, lines.clone());
        self.doc.replace(range, text);
        let rope = self.doc.body();
        let after = rope.len_lines();
        let inserted = after as isize - before as isize;
        let new_end = first + (lines.len() as isize + inserted) as usize;
        self.body_words = self.body_words + words_in(rope, first..new_end) - old_words;
        // An edit below the block can neither change it nor create one
        if first < old_front.max(self.doc.front()) {
            self.front_words = words_in(rope, 0..self.doc.front());
        }
        self.wrap.invalidate(lines.clone(), inserted);
        self.highlight.set_front(self.doc.front());
        let rescanned = self.highlight.invalidate(rope, lines.clone(), inserted);
        // Around the edit (including one line on each side), the caches must match a fresh recomputation
        let near = first.saturating_sub(1)..(new_end.max(first + rescanned) + 1).min(after);
        debug_assert!(
            self.wrap.is_consistent(rope, near.clone()),
            "WrapCache is out of sync with the body"
        );
        debug_assert!(
            self.highlight.is_consistent_in(rope, near),
            "HighlightCache is out of sync with the body"
        );
    }
}

/// Words in logical lines `lines` of `rope`.
fn words_in(rope: &Rope, lines: Range<usize>) -> usize {
    lines.map(|l| count_words(&line_text(rope, l))).sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown::front_matter_lines;
    use document::lf_meta;
    use proptest::prelude::*;
    use std::time::{Duration, SystemTime};

    fn editor(raw: &str) -> Editor {
        Editor::new(Document::parse(raw, lf_meta(None)), 20, 4)
    }

    fn run(ed: &mut Editor, actions: &[Action]) -> Effect {
        let now = Instant::now();
        let mut last = Effect::None;
        for a in actions {
            last = ed.apply(a, 5, now);
        }
        last
    }

    fn ins(s: &str) -> Action {
        Action::Insert(s.into())
    }

    fn mv(m: Motion) -> Action {
        Action::Move(m, false)
    }

    fn ext(m: Motion) -> Action {
        Action::Move(m, true)
    }

    fn body(ed: &Editor) -> String {
        ed.doc().body().to_string()
    }

    fn stamp() -> DiskStamp {
        DiskStamp {
            mtime: SystemTime::now(),
            len: 0,
        }
    }

    #[test]
    fn insert_and_delete_by_grapheme() {
        let mut ed = editor("");
        let clusters = ["e\u{301}", "👨\u{200d}👩\u{200d}👧", "🇨🇳", "中"];
        for c in clusters {
            // IME / the terminal may deliver one char at a time
            for ch in c.chars() {
                run(&mut ed, &[ins(&ch.to_string())]);
            }
        }
        assert_eq!(body(&ed), clusters.concat());
        assert!(ed.is_dirty());
        run(&mut ed, &[mv(Motion::Left), Action::DeleteBack]);
        assert_eq!(body(&ed), "e\u{301}👨\u{200d}👩\u{200d}👧中");
        run(&mut ed, &[Action::DeleteBack]);
        assert_eq!(body(&ed), "e\u{301}中");
        run(&mut ed, &[Action::DeleteForward]);
        assert_eq!(body(&ed), "e\u{301}");
        run(&mut ed, &[Action::DeleteBack, Action::DeleteBack]);
        assert_eq!(body(&ed), "");
    }

    #[test]
    fn newline_and_join_lines() {
        let mut ed = editor("ab");
        run(&mut ed, &[mv(Motion::Right), Action::Newline]);
        assert_eq!(body(&ed), "a\nb");
        run(&mut ed, &[Action::DeleteBack]);
        assert_eq!((body(&ed).as_str(), ed.cursor.head), ("ab", 1));
    }

    #[test]
    fn tab_in_title_leaves_like_enter() {
        // With the cursor mid-title or at its end, Tab gives exactly the same result as Enter
        for left in [0, 1] {
            let mut by_tab = editor("# 标题\n\n正文");
            let mut by_enter = editor("# 标题\n\n正文");
            for ed in [&mut by_tab, &mut by_enter] {
                run(ed, &[mv(Motion::Up)]);
                run(ed, &vec![mv(Motion::Left); left]);
                assert_eq!(ed.focus, Focus::Title);
            }
            run(&mut by_tab, &[Action::Tab]);
            run(&mut by_enter, &[Action::Newline]);
            assert_eq!((by_tab.focus, by_tab.cursor.head), (Focus::Body, 0));
            assert_eq!(by_tab.doc().title_text(), "标题", "title gains no spaces");
            assert_eq!(by_tab.doc().serialize(), "# 标题\n\n正文");
            assert!(!by_tab.is_dirty());
            assert_eq!(
                (by_tab.focus, by_tab.cursor.head, by_tab.cursor.anchor),
                (by_enter.focus, by_enter.cursor.head, by_enter.cursor.anchor)
            );
            assert_eq!(by_tab.doc().serialize(), by_enter.doc().serialize());
            // Only Tab back in the body inserts spaces
            run(&mut by_tab, &[Action::Tab]);
            assert_eq!(body(&by_tab), "    正文");
        }
    }

    #[test]
    fn tab_in_body_inserts_tab_width_spaces() {
        for width in [1, 2, 4, 8] {
            let mut ed = Editor::new(Document::parse("ab", lf_meta(None)), 20, width);
            run(&mut ed, &[mv(Motion::Right), Action::Tab]);
            let spaces = " ".repeat(width as usize);
            assert_eq!(body(&ed), format!("a{spaces}b"), "tab_width {width}");
            assert_eq!(ed.cursor.head, 1 + width as usize);
            // The selection is replaced by spaces
            run(&mut ed, &[Action::SelectAll, Action::Tab]);
            assert_eq!(body(&ed), spaces);
            // A single undo reverts the whole thing
            run(&mut ed, &[Action::Undo]);
            assert_eq!(body(&ed), format!("a{spaces}b"));
        }
    }

    /// Ctrl+D is one undo step in each of its cases, and undo restores the file byte for byte
    #[test]
    fn toggle_task_is_one_undo_step() {
        let cases = [
            ("# T\n\n- [ ] a\n", "# T\n\n- [x] a\n"),
            ("# T\n\n- [X] a\n", "# T\n\n- [ ] a\n"),
            ("# T\n\n  * a\n", "# T\n\n  * [ ] a\n"),
            ("# T\n\nplain\n", "# T\n\n- [ ] plain\n"),
            ("# T\n\n", "# T\n\n- [ ] "),
            ("# T\n\n> - [ ] q\n", "# T\n\n> - [ ] q\n"),
            ("# T\n\n## H\n", "# T\n\n## H\n"),
            ("# T\n\n---\n", "# T\n\n---\n"),
        ];
        for (raw, toggled) in cases {
            let mut ed = Editor::new(Document::parse(raw, lf_meta(None)), 20, 4);
            let revision = ed.doc().revision();
            run(&mut ed, &[Action::ToggleTask]);
            assert_eq!(ed.doc().serialize(), toggled, "{raw:?}");
            run(&mut ed, &[Action::Undo]);
            assert_eq!(ed.doc().serialize(), raw, "{raw:?}: one undo restores it");
            assert_eq!(ed.doc().revision(), revision, "{raw:?}");
            assert_eq!(ed.cursor.head, 0, "{raw:?}");
            run(&mut ed, &[Action::Redo]);
            assert_eq!(ed.doc().serialize(), toggled, "{raw:?}");
        }
        // In the title it does nothing
        let mut ed = editor("# 标题\n\n正文");
        run(&mut ed, &[mv(Motion::Up), Action::ToggleTask]);
        assert_eq!(ed.doc().serialize(), "# 标题\n\n正文");
    }

    /// Inside front matter, Ctrl+D does nothing and Enter on `- a` or Tab on it adds no marker or
    /// indent of a list: the block is not Markdown
    #[test]
    fn list_keys_do_nothing_in_front_matter() {
        let raw = "---\ntags:\n- a\n---\n\n- b\n";
        for line in 0..4 {
            let mut ed = editor(raw);
            ed.cursor.set(ed.doc().body().line_to_char(line));
            run(&mut ed, &[Action::ToggleTask]);
            assert_eq!(body(&ed), raw, "Ctrl+D on line {line}");
            assert!(!ed.is_dirty(), "line {line}");
        }
        let mut ed = editor(raw);
        ed.cursor.set("---\ntags:\n- a".chars().count());
        run(&mut ed, &[Action::Newline]);
        assert_eq!(body(&ed), "---\ntags:\n- a\n\n---\n\n- b\n");
        let mut ed = editor(raw);
        ed.cursor.set("---\ntags:\n- ".chars().count());
        run(&mut ed, &[Action::Tab]);
        assert_eq!(body(&ed), "---\ntags:\n-     a\n---\n\n- b\n");
        // Below the block, lists work as before
        let mut ed = editor(raw);
        run(
            &mut ed,
            &[mv(Motion::DocEnd), mv(Motion::Up), Action::ToggleTask],
        );
        assert_eq!(body(&ed), "---\ntags:\n- a\n---\n\n- [ ] b\n");
    }

    /// Breaking a fence turns the block back into Markdown, in the same edit; undo restores it
    #[test]
    fn breaking_a_fence_ends_the_block() {
        let mut ed = editor("---\nk: v\n---\n\n正文\n");
        assert_eq!(ed.doc().front(), 3);
        ed.cursor.set(ed.doc().body().line_to_char(2) + 3);
        run(&mut ed, &[Action::DeleteBack]);
        assert_eq!(ed.doc().front(), 0);
        let (doc, _, hl) = ed.view();
        assert_eq!(
            hl.ranges(doc.body(), 0)[0].token,
            crate::markdown::Token::Rule
        );
        run(&mut ed, &[Action::Undo]);
        assert_eq!(ed.doc().front(), 3);
        let (doc, _, hl) = ed.view();
        assert_eq!(
            hl.ranges(doc.body(), 0)[0].token,
            crate::markdown::Token::FrontMatter
        );
        // Typing a closing fence makes a block of an open one
        let mut ed = editor("---\nk: v\n");
        assert_eq!(ed.doc().front(), 0);
        run(&mut ed, &[mv(Motion::DocEnd), ins("."), ins("."), ins(".")]);
        assert_eq!(ed.doc().front(), 3);
    }

    /// Breaking a fence moves the title back to the top of the file in the same edit; one undo
    /// puts the block and the title's place back
    #[test]
    fn breaking_a_fence_moves_the_title_and_undo_restores_it() {
        let raw = "---\nk: v\n---\n\n# T\n\n正文\n";
        let mut ed = editor(raw);
        assert_eq!(ed.doc().title_text(), "T");
        ed.cursor.set(ed.doc().body().line_to_char(2) + 3);
        run(&mut ed, &[Action::DeleteBack]);
        assert_eq!(ed.doc().serialize(), "# T\n\n---\nk: v\n--\n\n正文\n");
        run(&mut ed, &[Action::Undo]);
        assert_eq!(ed.doc().serialize(), raw);
        assert!(!ed.is_dirty());
        // Typing a title into a document with a block and no H1 puts it under the block
        let mut ed = editor("---\nk: v\n---\n\n正文\n");
        run(&mut ed, &[mv(Motion::DocStart), mv(Motion::Up), ins("T")]);
        assert_eq!(ed.doc().serialize(), "---\nk: v\n---\n\n# T\n\n正文\n");
    }

    /// The word count leaves the block out, and follows it as a fence is broken and restored
    #[test]
    fn word_count_leaves_out_front_matter() {
        let mut ed = editor("---\ntitle: one two\n---\n\n# T\n\nthree four\n");
        assert_eq!(ed.word_count(), 3);
        ed.cursor.set(ed.doc().body().line_to_char(2) + 3);
        run(&mut ed, &[Action::DeleteBack]);
        // `---` → `--`: the block is gone, its words count
        assert_eq!(ed.word_count(), 6);
        run(&mut ed, &[ins("-")]);
        assert_eq!(ed.word_count(), 3);
        run(&mut ed, &[Action::Undo, Action::Undo]);
        assert_eq!(ed.word_count(), 3);
        // Words typed inside the block are not counted; below it they are
        ed.cursor.set(ed.doc().body().line_to_char(1));
        run(&mut ed, &[ins("x"), ins(" ")]);
        assert_eq!(ed.word_count(), 3);
        run(&mut ed, &[mv(Motion::DocEnd), ins("y")]);
        assert_eq!(ed.word_count(), 4);
    }

    /// A document opens with the cursor under the block and its blank lines, at the top otherwise
    #[test]
    fn cursor_opens_under_front_matter() {
        let cases = [
            ("---\nk: v\n---\n\n\n正文\n", "正文\n"),
            ("---\nk: v\n---\n\n# T\n\n正文", "正文"),
            ("---\nk: v\n---\n正文", "正文"),
            ("---\nk: v\n---\n", ""),
            ("---\nk: v\n---", ""),
            ("---\n\nk: v\n---\n", "---\n\nk: v\n---\n"),
            ("# T\n\n正文", "正文"),
        ];
        for (raw, after) in cases {
            let ed = editor(raw);
            let rope = ed.doc().body();
            let head = ed.cursor.head;
            assert_eq!(rope.slice(head..).to_string(), after, "{raw:?}");
            assert_eq!(ed.focus, Focus::Body);
        }
    }

    #[test]
    fn title_focus_round_trip() {
        let mut ed = editor("# 标题\n\n正文");
        run(&mut ed, &[mv(Motion::Up)]);
        assert_eq!((ed.focus, ed.title_cursor), (Focus::Title, 2));
        run(&mut ed, &[Action::DeleteBack, ins("目\n录")]);
        assert_eq!(ed.doc().title_text(), "标目 录");
        run(&mut ed, &[Action::Newline]);
        assert_eq!((ed.focus, ed.cursor.head), (Focus::Body, 0));
        assert_eq!(ed.doc().serialize(), "# 标目 录\n\n正文");
        run(&mut ed, &[mv(Motion::Up), mv(Motion::Down)]);
        assert_eq!(ed.focus, Focus::Body);
    }

    #[test]
    fn unbound_title_becomes_bound() {
        let mut ed = editor("正文\n");
        run(&mut ed, &[mv(Motion::Up), ins("T")]);
        assert_eq!(ed.doc().serialize(), "# T\n\n正文\n");
    }

    #[test]
    fn undo_three_words_then_redo() {
        let mut ed = editor("");
        let t0 = Instant::now();
        for (i, c) in "hello world foo".chars().enumerate() {
            ed.apply(
                &ins(&c.to_string()),
                5,
                t0 + Duration::from_millis(i as u64 * 80),
            );
        }
        let mut seen = vec![];
        for _ in 0..4 {
            run(&mut ed, &[Action::Undo]);
            seen.push((body(&ed), ed.cursor.head));
        }
        let want = [("hello world ", 12), ("hello ", 6), ("", 0), ("", 0)];
        assert_eq!(seen, want.map(|(s, h)| (s.to_owned(), h)));
        run(&mut ed, &[Action::Redo, Action::Redo]);
        assert_eq!((body(&ed), ed.cursor.head), ("hello world ".into(), 12));
    }

    #[test]
    fn undo_to_save_point_clears_dirty() {
        let mut ed = editor("abc");
        let t0 = Instant::now();
        ed.apply(&ins("x"), 5, t0);
        ed.mark_saved("a.md".into(), stamp());
        ed.apply(&ins("y"), 5, t0);
        assert!(ed.is_dirty());
        run(&mut ed, &[Action::Undo]);
        assert!(!ed.is_dirty(), "back at the save point");
        run(&mut ed, &[Action::Undo]);
        assert!(ed.is_dirty());
        run(&mut ed, &[Action::Redo]);
        assert!(!ed.is_dirty());
        // A new edit after undo: its revision must not collide with the save point
        run(&mut ed, &[Action::Undo, ins("z")]);
        assert!(ed.is_dirty());
    }

    #[test]
    fn title_edits_are_undoable() {
        let mut ed = editor("正文");
        run(&mut ed, &[mv(Motion::Up), ins("新"), ins("题")]);
        run(&mut ed, &[Action::Newline, ins("！")]);
        assert_eq!(ed.doc().serialize(), "# 新题\n\n！正文");
        run(&mut ed, &[Action::Undo]);
        assert_eq!((ed.focus, body(&ed).as_str()), (Focus::Body, "正文"));
        run(&mut ed, &[Action::Undo]);
        assert_eq!((ed.focus, ed.title_cursor), (Focus::Title, 0));
        assert_eq!(ed.doc().serialize(), "正文");
        assert!(!ed.is_dirty());
    }

    #[test]
    fn paste_is_one_transaction_and_normalized() {
        let mut ed = editor("[]");
        let text: String = (0..5000).map(|i| format!("第 {i} 行\r\n")).collect();
        run(&mut ed, &[mv(Motion::Right), Action::Paste(text + "a\rb")]);
        assert_eq!(ed.doc().body().len_lines(), 5002);
        assert!(!body(&ed).contains('\r'));
        run(&mut ed, &[Action::Undo]);
        assert_eq!((body(&ed).as_str(), ed.cursor.head), ("[]", 1));
    }

    #[test]
    fn shift_motions_extend_selection() {
        let mut ed = editor("hello world\nsecond");
        run(&mut ed, &[ext(Motion::WordRight), ext(Motion::WordRight)]);
        assert_eq!(ed.selection(), Some(0..11));
        run(&mut ed, &[ext(Motion::Down)]);
        assert_eq!(ed.selection(), Some(0..18));
        run(&mut ed, &[ext(Motion::LineStart)]);
        assert_eq!(ed.selection(), Some(0..12));
        // ← without extend collapses to the selection start; Esc cancels
        run(&mut ed, &[mv(Motion::Left)]);
        assert_eq!((ed.selection(), ed.cursor.head), (None, 0));
        run(&mut ed, &[ext(Motion::Right), Action::Cancel]);
        assert_eq!(ed.selection(), None);
        // Shift+↑ on the first line does not enter the title
        run(&mut ed, &[ext(Motion::Up)]);
        assert_eq!(ed.focus, Focus::Body);
    }

    #[test]
    fn typing_replaces_selection_and_undo_restores_it() {
        let mut ed = editor("abc def");
        run(&mut ed, &[ext(Motion::WordRight)]);
        run(&mut ed, &[ins("X")]);
        assert_eq!(body(&ed), "Xdef");
        run(&mut ed, &[Action::Undo]);
        assert_eq!(
            (body(&ed).as_str(), ed.selection()),
            ("abc def", Some(0..4))
        );
        run(&mut ed, &[Action::DeleteBack]);
        assert_eq!(body(&ed), "def");
    }

    #[test]
    fn select_all_copy_cut_paste_register() {
        let mut ed = editor("# T\n\n中文 text");
        assert_eq!(run(&mut ed, &[Action::Copy]), Effect::None, "no selection");
        let copied = run(&mut ed, &[Action::SelectAll, Action::Copy]);
        assert_eq!(copied, Effect::Copied("中文 text".into()));
        run(&mut ed, &[mv(Motion::DocEnd), Action::PasteRegister]);
        assert_eq!(body(&ed), "中文 text中文 text");
        run(&mut ed, &[mv(Motion::DocStart), ext(Motion::WordRight)]);
        assert_eq!(run(&mut ed, &[Action::Cut]), Effect::Copied("中文 ".into()));
        assert_eq!(body(&ed), "text中文 text");
        assert_eq!(
            ed.register(),
            Some(&Register {
                text: "中文 ".into(),
                linewise: false
            })
        );
        // Cut is undoable
        run(&mut ed, &[Action::Undo]);
        assert_eq!(body(&ed), "中文 text中文 text");
        // Pasting into the title: single line
        run(
            &mut ed,
            &[mv(Motion::Left), mv(Motion::Up), Action::PasteRegister],
        );
        assert_eq!(ed.doc().title_text(), "T中文 ");
    }

    #[test]
    fn copy_and_cut_without_selection_drop_a_collapsed_anchor() {
        for action in [Action::Copy, Action::Cut] {
            let mut ed = editor("# T\n\nab");
            run(&mut ed, &[mv(Motion::DocEnd)]);
            // An anchor on the head: set, but selecting nothing
            ed.apply(
                &Action::MoveTo(MoveTarget::Body(2), true),
                1,
                Instant::now(),
            );
            assert_eq!((ed.cursor.anchor, ed.selection()), (Some(2), None));
            assert_eq!(run(&mut ed, std::slice::from_ref(&action)), Effect::None);
            assert_eq!(ed.cursor.anchor, None, "{action:?}");
            run(&mut ed, &[mv(Motion::Left)]);
            assert_eq!((body(&ed).as_str(), ed.selection()), ("ab", None));
        }
    }

    #[test]
    fn delete_line_and_linewise_paste() {
        let mut ed = editor("one\ntwo\nthree");
        run(&mut ed, &[Action::DeleteLine]);
        assert_eq!((body(&ed).as_str(), ed.cursor.head), ("two\nthree", 0));
        assert_eq!(
            ed.register(),
            Some(&Register {
                text: "one\n".into(),
                linewise: true
            })
        );
        // A linewise register pastes onto the next line
        run(&mut ed, &[Action::PasteRegister]);
        assert_eq!((body(&ed).as_str(), ed.cursor.head), ("two\none\nthree", 4));
        // Last line (no trailing newline): deleted along with the newline before it; the cursor goes back to the previous line
        run(&mut ed, &[mv(Motion::DocEnd), Action::DeleteLine]);
        assert_eq!((body(&ed).as_str(), ed.cursor.head), ("two\none", 4));
        // Pasting on the last line adds a newline
        run(&mut ed, &[Action::PasteRegister]);
        assert_eq!((body(&ed).as_str(), ed.cursor.head), ("two\none\nthree", 8));
        // A single-line body
        let mut single = editor("only");
        run(&mut single, &[Action::DeleteLine]);
        assert_eq!(body(&single), "");
        run(&mut single, &[Action::Undo]);
        assert_eq!(body(&single), "only");
    }

    #[test]
    fn open_line_below_is_one_undo() {
        let mut ed = editor("ab\ncd");
        run(&mut ed, &[mv(Motion::Right), Action::OpenLineBelow]);
        assert_eq!((body(&ed).as_str(), ed.cursor.head), ("ab\n\ncd", 3));
        run(&mut ed, &[ins("x"), Action::Undo]);
        run(&mut ed, &[Action::Undo]);
        assert_eq!((body(&ed).as_str(), ed.cursor.head), ("ab\ncd", 1));
    }

    #[test]
    fn enter_on_a_list_item_is_one_undo() {
        let mut ed = editor("- [x] ab");
        run(
            &mut ed,
            &[mv(Motion::DocEnd), mv(Motion::Left), Action::Newline],
        );
        assert_eq!(
            (body(&ed).as_str(), ed.cursor.head),
            ("- [x] a\n- [ ] b", 14)
        );
        run(&mut ed, &[Action::Undo]);
        assert_eq!((body(&ed).as_str(), ed.cursor.head), ("- [x] ab", 7));
        assert!(!ed.is_dirty());
        // With a selection, Enter replaces it as before
        run(&mut ed, &[Action::Redo, ext(Motion::Left), Action::Newline]);
        assert_eq!(body(&ed), "- [x] a\n- [ ]\nb");
    }

    #[test]
    fn numbered_lists_renumber_in_the_same_undo_step() {
        let mut ed = editor("1. a\n2. b\n3. c");
        run(
            &mut ed,
            &[mv(Motion::Right), mv(Motion::Right), mv(Motion::Right)],
        );
        run(&mut ed, &[mv(Motion::Right), Action::Newline, ins("x")]);
        assert_eq!(body(&ed), "1. a\n2. x\n3. b\n4. c");
        assert_eq!(ed.cursor.head, 9);
        // Typing x merged with nothing; undo takes it, then the new item and its renumbering
        run(&mut ed, &[Action::Undo]);
        assert_eq!(body(&ed), "1. a\n2. \n3. b\n4. c");
        run(&mut ed, &[Action::Undo]);
        assert_eq!(
            (body(&ed).as_str(), ed.cursor.head),
            ("1. a\n2. b\n3. c", 4)
        );
        assert!(!ed.is_dirty(), "back at the opening revision");
        run(&mut ed, &[Action::Redo]);
        assert_eq!(body(&ed), "1. a\n2. \n3. b\n4. c");
        // dd, then p elsewhere: each step fixes the numbers. Removing the first item leaves the
        // list starting where it did
        let mut ed = editor("1. a\n2. b\n3. c\n4. d\n\npara");
        run(&mut ed, &[mv(Motion::Down), Action::DeleteLine]);
        assert_eq!(body(&ed), "1. a\n2. c\n3. d\n\npara");
        run(&mut ed, &[mv(Motion::Down), Action::PasteRegister]);
        assert_eq!(body(&ed), "1. a\n2. c\n3. d\n4. b\n\npara");
        run(&mut ed, &[mv(Motion::DocStart), Action::DeleteLine]);
        assert_eq!(body(&ed), "1. c\n2. d\n3. b\n\npara");
        // A cut and a paste
        run(&mut ed, &[mv(Motion::Down), ext(Motion::Down), Action::Cut]);
        assert_eq!(body(&ed), "1. c\n2. b\n\npara");
        run(
            &mut ed,
            &[mv(Motion::DocEnd), Action::Paste("\n1. x\n1. y".into())],
        );
        assert_eq!(body(&ed), "1. c\n2. b\n\npara\n1. x\n2. y");
        run(&mut ed, &[Action::Paste("\n\n1. z".into())]);
        assert_eq!(body(&ed), "1. c\n2. b\n\npara\n1. x\n2. y\n\n3. z");
    }

    #[test]
    fn a_list_keeps_its_start_when_it_loses_its_first_item() {
        // Before (`|` is the cursor), keys, after; each is one undo step back to before
        let cases: &[(&str, &[Action], &str)] = &[
            // dd on the first item
            ("|1. a\n2. b\n3. c", &[Action::DeleteLine], "1. b\n2. c"),
            // Backspace on the marker of the first item
            ("1. |a\n2. b\n3. c", &[Action::DeleteBack], "a\n1. b\n2. c"),
            // A list starting at 5 still starts at 5
            ("|5. a\n6. b\n7. c", &[Action::DeleteLine], "5. b\n6. c"),
            // Deleting only the number is not deleting the item: nothing to inherit
            (
                "1|. a\n2. b\n3. c",
                &[Action::DeleteBack],
                ". a\n2. b\n3. c",
            ),
            // Backspace on a middle item: the first item is still there
            ("1. a\n2. |b\n3. c", &[Action::DeleteBack], "1. a\nb\n3. c"),
            // Moving the first nested item out: the sublist goes on from 1
            (
                "1. a\n    1. |x\n    2. y\n    3. z",
                &[Action::BackTab],
                "1. a\n2. x\n    1. y\n    2. z",
            ),
            // Cutting a list along with the paragraph after it leaves the next list alone
            (
                "|1. a\n2. b\n\npara\n\n5. q\n6. r",
                &[
                    ext(Motion::Down),
                    ext(Motion::Down),
                    ext(Motion::Down),
                    ext(Motion::LineEnd),
                    Action::Cut,
                ],
                "\n\n5. q\n6. r",
            ),
        ];
        for &(before, keys, want) in cases {
            let at = before.find('|').unwrap();
            let text = before.replace('|', "");
            let mut ed = editor(&text);
            ed.cursor.set(text[..at].chars().count());
            run(&mut ed, keys);
            assert_eq!(body(&ed), want, "{before:?}");
            run(&mut ed, &[Action::Undo]);
            assert_eq!(body(&ed), text, "undo {before:?}");
            assert!(!ed.is_dirty(), "{before:?}");
            run(&mut ed, &[Action::Redo]);
            assert_eq!(body(&ed), want, "redo {before:?}");
        }
        // Typing a new number on the first item after deleting the old one: the list counts from it
        let mut ed = editor("1. a\n2. b\n3. c");
        run(&mut ed, &[mv(Motion::Right), Action::DeleteBack, ins("3")]);
        assert_eq!(body(&ed), "3. a\n4. b\n5. c");
    }

    #[test]
    fn typing_in_an_item_still_merges_by_word() {
        let mut ed = editor("1. a\n2. b");
        let t0 = Instant::now();
        ed.apply(&mv(Motion::DocEnd), 5, t0);
        for (i, c) in " cd ef".chars().enumerate() {
            ed.apply(
                &ins(&c.to_string()),
                5,
                t0 + Duration::from_millis(i as u64),
            );
        }
        assert_eq!(body(&ed), "1. a\n2. b cd ef");
        run(&mut ed, &[Action::Undo]);
        assert_eq!(body(&ed), "1. a\n2. b cd ");
        // Editing the number of a later item puts it right back, in one step
        let mut ed = editor("1. a\n2. b");
        run(
            &mut ed,
            &[mv(Motion::Down), mv(Motion::LineStart), ins("7")],
        );
        assert_eq!((body(&ed).as_str(), ed.cursor.head), ("1. a\n2. b", 6));
        run(&mut ed, &[Action::Undo]);
        assert_eq!(body(&ed), "1. a\n2. b");
        assert!(!ed.is_dirty());
    }

    #[test]
    fn open_line_above_is_one_undo() {
        let mut ed = editor("ab\ncd");
        run(&mut ed, &[mv(Motion::Down), Action::OpenLineAbove]);
        assert_eq!((body(&ed).as_str(), ed.cursor.head), ("ab\n\ncd", 3));
        run(&mut ed, &[Action::Undo]);
        assert_eq!((body(&ed).as_str(), ed.cursor.head), ("ab\ncd", 3));
        // On a list item, a new item with the same marker; the numbers below move up
        let mut ed = editor("1. a\n2. b");
        run(&mut ed, &[mv(Motion::Down), Action::OpenLineAbove]);
        assert_eq!((body(&ed).as_str(), ed.cursor.head), ("1. a\n2. \n3. b", 8));
        run(&mut ed, &[Action::Undo]);
        assert_eq!(body(&ed), "1. a\n2. b");
        run(&mut ed, &[Action::OpenLineBelow]);
        assert_eq!(
            (body(&ed).as_str(), ed.cursor.head),
            ("1. a\n2. b\n3. ", 13)
        );
    }

    #[test]
    fn delete_word_back() {
        let mut ed = editor("hello 中文写作 world");
        run(&mut ed, &[mv(Motion::DocEnd), Action::DeleteWordBack]);
        assert_eq!(body(&ed), "hello 中文写作 ");
        run(&mut ed, &[Action::DeleteWordBack]);
        assert_eq!(body(&ed), "hello ");
    }

    #[test]
    fn word_end_motion_in_mixed_text() {
        let mut ed = editor("ab 中文，cd");
        let stops: Vec<usize> = (0..4)
            .map(|_| {
                run(&mut ed, &[mv(Motion::WordEnd)]);
                ed.cursor.head
            })
            .collect();
        assert_eq!(stops, vec![1, 4, 5, 7]);
    }

    #[derive(Debug, Clone)]
    enum Op {
        Act(Action),
        Paste(String),
        Insert(String),
    }

    fn op() -> impl Strategy<Value = Op> {
        let motions = [
            Motion::Left,
            Motion::Right,
            Motion::Up,
            Motion::Down,
            Motion::LineEnd,
            Motion::DocEnd,
            Motion::WordLeft,
            Motion::WordRight,
            Motion::WordEnd,
        ];
        let simple = [
            Action::DeleteBack,
            Action::DeleteForward,
            Action::DeleteWordBack,
            Action::Undo,
            Action::Redo,
            Action::SelectAll,
            Action::Copy,
            Action::Cut,
            Action::PasteRegister,
            Action::DeleteLine,
            Action::OpenLineBelow,
            Action::Newline,
            Action::Tab,
            Action::BackTab,
            Action::OpenLineAbove,
            Action::Cancel,
        ];
        prop_oneof![
            "[a 中`*\n]|e\u{301}".prop_map(Op::Insert),
            "[ab 中*`#>\n]{0,30}".prop_map(Op::Paste),
            prop::sample::select(simple.to_vec()).prop_map(Op::Act),
            (prop::sample::select(motions.to_vec()), any::<bool>())
                .prop_map(|(m, e)| Op::Act(Action::Move(m, e))),
            prop::sample::select(motions.to_vec()).prop_map(|m| Op::Act(Action::Delete(m))),
            Just(Op::Act(Action::Delete(Motion::LineStart))),
            Just(Op::Act(Action::Delete(Motion::DocStart))),
            prop::sample::select(vec!['x', '中', '-', '`'])
                .prop_map(|c| Op::Act(Action::Replace(c))),
            Just(Op::Paste("```\n".into())),
            Just(Op::Paste("\n1. a\n1. b\n    - [ ] c\n".into())),
            prop::sample::select(vec!["- ", "1. ", "    ", "2) "])
                .prop_map(|s| Op::Insert(s.into())),
        ]
    }

    /// Front matter edits: a fence typed, broken and restored, and the lines of a block in any order
    fn front_op() -> impl Strategy<Value = Op> {
        prop_oneof![
            prop::sample::select(vec!["---\n", "+++\n", "...\n", "---", "k: v\n", "\n"])
                .prop_map(|s| Op::Paste(s.into())),
            Just(Op::Act(Action::Move(Motion::DocStart, false))),
        ]
    }

    const STARTS: [&str; 3] = [
        "一二三四五六七八九十 **hello** world\n```\n代码\n```\n第二行\n1. one\n    - two\n2. three\n",
        "---\ntitle: 标题 *x*\ntags:\n- a\n---\n\n正文 **hello** world\n```\n代码\n```\n1. one\n",
        "+++\ntitle = \"x\"\n+++\n# T\n\n- [ ] a\n",
    ];

    proptest! {
        /// After any sequence of edits / pastes / cuts / register ops / undo / redo, both caches match a fresh recomputation
        /// (front matter included) and the cursor stays inside the document; undoing everything restores the original text.
        #[test]
        fn caches_stay_consistent(
            start in prop::sample::select(STARTS.to_vec()),
            ops in prop::collection::vec(prop_oneof![4 => op(), 1 => front_op()], 1..60),
        ) {
            let mut ed = editor(start);
            let original = body(&ed);
            let t0 = Instant::now();
            for (i, o) in ops.iter().enumerate() {
                // Steps are 2 s apart so each forms its own group, which makes undoing everything straightforward
                let now = t0 + Duration::from_secs(2 * i as u64);
                let action = match o {
                    Op::Act(a) => a.clone(),
                    Op::Paste(s) => Action::Paste(s.clone()),
                    Op::Insert(s) => Action::Insert(s.clone()),
                };
                if ed.focus == Focus::Title {
                    ed.apply(&Action::Newline, 5, now);
                }
                ed.apply(&action, 5, now);
                let caret = ed.cursor;
                let words = ed.word_count();
                let (doc, wrap, hl) = ed.view();
                let rope = doc.body();
                // Fill lazily near the last line like rendering does, to exercise the cache growth path
                hl.ranges(rope, rope.len_lines() - 1);
                wrap.rows(rope, rope.len_lines() - 1);
                prop_assert!(wrap.is_consistent(rope, 0..rope.len_lines()));
                prop_assert!(hl.is_consistent(rope));
                prop_assert_eq!(doc.front(), front_matter_lines(rope.lines().map(std::borrow::Cow::from)));
                prop_assert!(caret.head <= rope.len_chars());
                let front = words_in(rope, 0..doc.front());
                let full = count_words(doc.title_text()) + count_words(&rope.to_string()) - front;
                prop_assert_eq!(words, full);
                prop_assert!(caret.anchor.is_none_or(|a| a <= rope.len_chars()));
            }
            for _ in 0..ops.len() {
                ed.apply(&Action::Undo, 5, t0);
            }
            prop_assert_eq!(body(&ed), original);
            prop_assert!(!ed.is_dirty());
        }
    }
}
