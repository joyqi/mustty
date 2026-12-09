//! Token → Style: only Modifiers and one basic ANSI color. No hard-coded RGB, no background.

use ratatui::style::{Color, Modifier, Style};

use crate::code;
use crate::keymap::Mode;
use crate::markdown::Token;

/// `code` is the foreground color for inline code and code blocks (the code_color setting, limited to the 8 basic ANSI colors).
/// `link` is the link_color setting: link text and bare URLs, `None` for the text color.
pub fn style(token: Token, code: Color, link: Option<Color>) -> Style {
    let m = |m: Modifier| Style::default().add_modifier(m);
    match token {
        Token::HeadingMark
        | Token::EmphMark
        | Token::StrongMark
        | Token::CodeMark
        | Token::FenceLine
        | Token::QuoteMark
        | Token::ListMark
        | Token::LinkPunct
        | Token::LinkUrl
        | Token::Rule
        | Token::Done
        | Token::FrontMatter => m(Modifier::DIM),
        Token::Heading(_) | Token::Strong => m(Modifier::BOLD),
        Token::Emph | Token::Quote => m(Modifier::ITALIC),
        Token::Code | Token::FencedCode => Style::default().fg(code),
        Token::LinkText => self::link(link),
        Token::Syntax(t) => syntax(t, code),
    }
}

/// Link text and bare URLs: underlined, in `color` when one is set.
pub fn link(color: Option<Color>) -> Style {
    let style = Style::default().add_modifier(Modifier::UNDERLINED);
    match color {
        Some(c) => style.fg(c),
        None => style,
    }
}

/// Code block tokens, over the block's `code` color: keywords bold, comments dim, strings green;
/// numbers and types keep the base color. Diff lines are green and red.
fn syntax(token: code::Token, code: Color) -> Style {
    let base = Style::default().fg(code);
    match token {
        code::Token::Keyword => base.add_modifier(Modifier::BOLD),
        code::Token::Comment => base.add_modifier(Modifier::DIM),
        code::Token::Str | code::Token::DiffAdd => Style::default().fg(Color::Green),
        code::Token::DiffDel => Style::default().fg(Color::Red),
        code::Token::Type | code::Token::Number => base,
    }
}

/// vim mode indicator: INS uses the default foreground (most prominent: you can type), NOR is DIM
/// like the rest of the status bar (idle), and VIS is yellow (a selection is a special state, as vim
/// conventionally shows it). The labels already differ; the color is only redundant reinforcement.
pub fn mode(mode: Mode) -> Style {
    match mode {
        Mode::Insert => Style::default(),
        Mode::Normal(s) if s.visual => Style::default().fg(Color::Yellow),
        Mode::Normal(_) => Style::from(Modifier::DIM),
    }
}

/// Selection: reversed, again with no background color.
pub fn selection() -> Style {
    Style::default().add_modifier(Modifier::REVERSED)
}

/// A find match: yellow and underlined. Undimmed, so matches in a dimmed paragraph or on a dim
/// mark still stand out. Neither half is enough alone: links are underlined and code can be
/// yellow.
pub fn find_match() -> Style {
    Style::default()
        .fg(Color::Yellow)
        .add_modifier(Modifier::UNDERLINED)
        .remove_modifier(Modifier::DIM)
}

/// The match under the cursor: yellow reversed, which reads as a yellow block without setting a
/// background color.
pub fn find_current() -> Style {
    Style::default()
        .fg(Color::Yellow)
        .add_modifier(Modifier::REVERSED)
        .remove_modifier(Modifier::DIM)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scheme B: code tokens follow the block's color, except strings and diff lines
    #[test]
    fn code_tokens_follow_scheme_b() {
        let code = Color::Yellow;
        let style = |t| style(Token::Syntax(t), code, None);
        let base = Style::default().fg(code);
        assert_eq!(
            style(code::Token::Keyword),
            base.add_modifier(Modifier::BOLD)
        );
        assert_eq!(
            style(code::Token::Comment),
            base.add_modifier(Modifier::DIM)
        );
        assert_eq!(style(code::Token::Type), base);
        assert_eq!(style(code::Token::Number), base);
        assert_eq!(style(code::Token::Str), Style::default().fg(Color::Green));
        assert_eq!(
            style(code::Token::DiffAdd),
            Style::default().fg(Color::Green)
        );
        assert_eq!(style(code::Token::DiffDel), Style::default().fg(Color::Red));
    }

    /// link_color colors link text and bare URLs only; none keeps today's underline
    #[test]
    fn link_color_colors_link_text_only() {
        let underlined = Style::default().add_modifier(Modifier::UNDERLINED);
        let blue = Some(Color::Blue);
        assert_eq!(style(Token::LinkText, Color::Cyan, None), underlined);
        assert_eq!(
            style(Token::LinkText, Color::Cyan, blue),
            underlined.fg(Color::Blue)
        );
        for t in [Token::LinkPunct, Token::LinkUrl, Token::Code, Token::Emph] {
            assert_eq!(
                style(t, Color::Cyan, blue),
                style(t, Color::Cyan, None),
                "{t:?}"
            );
        }
    }
}
