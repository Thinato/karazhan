//! Grid-view terminal pane: layout math and rendering.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Color, Modifier, Style},
    widgets::{Block, BorderType, Borders, Paragraph, Wrap},
    Frame,
};

use tui_term::widget::PseudoTerminal;

use crate::ui::grid::MIN_LIST_WIDTH;

const MIN_PANE_WIDTH: u16 = 30;
pub const COMPACT_BELOW: u16 = 150;
const DETAIL_H: u16 = 4;

pub struct GridAreas {
    pub list: Rect,
    pub detail: Option<Rect>,
    pub pane: Rect,
}

pub fn grid_areas(main: Rect, list_w: u16) -> GridAreas {
    if main.width >= COMPACT_BELOW {
        let (list, pane) = split_list_pane(main, list_w);
        return GridAreas {
            list,
            detail: None,
            pane,
        };
    }
    let (list, right) = split_list_pane(main, MIN_LIST_WIDTH);
    let [detail, pane] =
        Layout::vertical([Constraint::Length(DETAIL_H), Constraint::Min(0)]).areas(right);
    GridAreas {
        list,
        detail: Some(Rect {
            x: detail.x + 1,
            width: detail.width.saturating_sub(1),
            ..detail
        }),
        pane,
    }
}

fn split_list_pane(area: Rect, list_w: u16) -> (Rect, Rect) {
    let list_w = list_w
        .min(area.width.saturating_sub(MIN_PANE_WIDTH + 1))
        .max(MIN_LIST_WIDTH)
        .min(area.width);
    let gap = (area.width > list_w) as u16;
    (
        Rect {
            width: list_w,
            ..area
        },
        Rect {
            x: area.x + list_w + gap,
            width: area.width - list_w - gap,
            ..area
        },
    )
}

/// Render the pane for a worktree with no terminal session: a bordered block
/// holding the create hint.  `prefix` is the prefix's display form (`^a`).
pub fn render_hint(frame: &mut Frame, area: Rect, prefix: &str) {
    let block = Block::default()
        .title(" terminal ")
        .title_alignment(Alignment::Center)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(Color::DarkGray));
    let hint = Paragraph::new(format!(
        "Press {prefix} c to create a terminal session for this worktree"
    ))
    .style(Style::default().fg(Color::DarkGray))
    .alignment(Alignment::Center)
    .wrap(Wrap { trim: true })
    .block(block);
    frame.render_widget(hint, area);
}

/// Pane title listing the live slots, the active one bracketed: `[1] 2 3`.
pub fn pane_title(slots: &[u8], active: Option<u8>) -> String {
    let names: Vec<String> = slots
        .iter()
        .map(|&s| {
            if Some(s) == active {
                format!("[{s}]")
            } else {
                s.to_string()
            }
        })
        .collect();
    names.join(" ")
}

/// Render the attached session's screen (`None` until its first frame).  The
/// border is highlighted while the pane has focus.
pub fn render_term(
    frame: &mut Frame,
    area: Rect,
    screen: Option<&vt100::Screen>,
    title: &str,
    focused: bool,
) {
    let border = if focused {
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    let block = Block::default()
        .title(format!(" {title} "))
        .title_alignment(Alignment::Center)
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(border);
    match screen {
        Some(screen) => frame.render_widget(PseudoTerminal::new(screen).block(block), area),
        None => frame.render_widget(block, area),
    }
}

/// Encode a key as the bytes an xterm sends for it.  `app_cursor` is the
/// inner app's application-cursor mode (DECCKM), which switches unmodified
/// arrows and Home/End from `ESC [` to `ESC O`.
pub fn key_to_bytes(key: KeyEvent, app_cursor: bool) -> Vec<u8> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    // xterm modifier parameter: 1 + shift + 2·alt + 4·ctrl.
    let m = 1 + shift as u8 + 2 * alt as u8 + 4 * ctrl as u8;
    let letter = |c: char, ss3: bool| match (m, ss3) {
        (1, true) => format!("\x1bO{c}"),
        (1, false) => format!("\x1b[{c}"),
        _ => format!("\x1b[1;{m}{c}"),
    };
    let tilde = |n: u8| match m {
        1 => format!("\x1b[{n}~"),
        _ => format!("\x1b[{n};{m}~"),
    };
    let seq = match key.code {
        KeyCode::Up => letter('A', app_cursor),
        KeyCode::Down => letter('B', app_cursor),
        KeyCode::Right => letter('C', app_cursor),
        KeyCode::Left => letter('D', app_cursor),
        KeyCode::Home => letter('H', app_cursor),
        KeyCode::End => letter('F', app_cursor),
        KeyCode::F(n @ 1..=4) => letter((b'P' + n - 1) as char, true),
        KeyCode::F(n @ 5..=12) => tilde([15, 17, 18, 19, 20, 21, 23, 24][n as usize - 5]),
        KeyCode::Insert => tilde(2),
        KeyCode::Delete => tilde(3),
        KeyCode::PageUp => tilde(5),
        KeyCode::PageDown => tilde(6),
        KeyCode::BackTab => "\x1b[Z".to_string(),
        _ => {
            // Plain keys: Alt is an ESC prefix rather than a parameter.
            let mut out = match key.code {
                KeyCode::Char(c) if ctrl => match c {
                    'a'..='z' | 'A'..='Z' => vec![c.to_ascii_lowercase() as u8 - b'a' + 1],
                    ' ' | '@' => vec![0],
                    '[' | '\\' | ']' | '^' | '_' => vec![c as u8 - b'@'],
                    // Legacy crossterm reports 0x1c..=0x1f as Ctrl-4..=7.
                    '4'..='7' => vec![c as u8 - b'4' + 0x1c],
                    _ => c.to_string().into_bytes(),
                },
                KeyCode::Char(c) => c.to_string().into_bytes(),
                KeyCode::Enter => vec![b'\r'],
                KeyCode::Tab => vec![b'\t'],
                KeyCode::Backspace => vec![0x7f],
                KeyCode::Esc => vec![0x1b],
                _ => return Vec::new(),
            };
            if alt {
                out.insert(0, 0x1b);
            }
            return out;
        }
    };
    seq.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{backend::TestBackend, Terminal};

    #[test]
    fn key_to_bytes_table() {
        let k = |code, mods| KeyEvent::new(code, mods);
        let none = KeyModifiers::NONE;
        let ctrl = KeyModifiers::CONTROL;
        let cases: &[(KeyEvent, bool, &[u8])] = &[
            (k(KeyCode::Char('c'), ctrl), false, b"\x03"),
            (k(KeyCode::Char('a'), ctrl), false, b"\x01"),
            (k(KeyCode::Char(' '), ctrl), false, b"\x00"),
            (k(KeyCode::Char(']'), ctrl), false, b"\x1d"),
            (k(KeyCode::Char('b'), KeyModifiers::ALT), false, b"\x1bb"),
            (k(KeyCode::Char('é'), none), false, "é".as_bytes()),
            (k(KeyCode::Enter, none), false, b"\r"),
            (k(KeyCode::Tab, none), false, b"\t"),
            (k(KeyCode::BackTab, KeyModifiers::SHIFT), false, b"\x1b[Z"),
            (k(KeyCode::Backspace, none), false, b"\x7f"),
            (k(KeyCode::Esc, none), false, b"\x1b"),
            (k(KeyCode::Up, none), false, b"\x1b[A"),
            (k(KeyCode::Up, none), true, b"\x1bOA"),
            (k(KeyCode::Right, ctrl), false, b"\x1b[1;5C"),
            (k(KeyCode::Right, ctrl), true, b"\x1b[1;5C"),
            (k(KeyCode::Home, none), false, b"\x1b[H"),
            (k(KeyCode::PageUp, none), false, b"\x1b[5~"),
            (k(KeyCode::Delete, none), false, b"\x1b[3~"),
            (k(KeyCode::F(1), none), false, b"\x1bOP"),
            (k(KeyCode::F(5), none), false, b"\x1b[15~"),
            (k(KeyCode::F(12), none), false, b"\x1b[24~"),
        ];
        for (key, app_cursor, want) in cases {
            assert_eq!(key_to_bytes(*key, *app_cursor), *want, "{key:?}");
        }
    }

    #[test]
    fn pane_title_marks_active() {
        assert_eq!(pane_title(&[1, 2, 3], Some(1)), "[1] 2 3");
        assert_eq!(pane_title(&[1, 2, 3], Some(3)), "1 2 [3]");
        assert_eq!(pane_title(&[2, 5], None), "2 5");
    }

    #[test]
    fn split_gives_the_list_its_width_and_the_pane_the_rest() {
        let split = |w, list_w| {
            let (list, pane) = split_list_pane(Rect::new(0, 0, w, 10), list_w);
            assert_eq!(pane.x + pane.width, w, "w={w}");
            assert!(pane.x - list.width <= 1, "w={w}");
            (list.width, pane.width)
        };
        assert_eq!(split(200, 70), (70, 129));
        assert_eq!(split(200, 100), (100, 99));
        assert_eq!(split(80, 70), (49, 30), "the pane keeps 30 columns");
        assert_eq!(split(50, 70), (31, 18), "the list keeps 31 columns");
        assert_eq!(split(20, 70), (20, 0));
    }

    #[test]
    fn layout_turns_compact_below_150_columns() {
        let wide = grid_areas(Rect::new(0, 1, 150, 30), 70);
        assert_eq!(wide.list, Rect::new(0, 1, 70, 30));
        assert_eq!(wide.detail, None);
        assert_eq!(wide.pane, Rect::new(71, 1, 79, 30));

        let compact = grid_areas(Rect::new(0, 1, 149, 30), 70);
        assert_eq!(compact.list, Rect::new(0, 1, 31, 30));
        assert_eq!(compact.detail, Some(Rect::new(33, 1, 116, 4)));
        assert_eq!(compact.pane, Rect::new(32, 5, 117, 26));
    }

    #[test]
    fn hint_renders_when_no_session() {
        let mut terminal = Terminal::new(TestBackend::new(80, 5)).unwrap();
        terminal
            .draw(|frame| render_hint(frame, frame.area(), "^a"))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(
            text.contains("Press ^a c to create a terminal session for this worktree"),
            "{text}"
        );
    }
}
