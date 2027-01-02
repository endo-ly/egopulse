//! Ratatui rendering for the inline viewport and temporary overlays.

use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::composer::Composer;
use super::markdown::render_markdown;
use super::sessions::SessionsOverlay;
use super::transcript::{Block as TranscriptBlock, ToolBlock, ToolStatus, Transcript};

pub(super) struct DrawState<'a> {
    pub(super) surface_thread: &'a str,
    /// User-managed display name; the thread stays the session identity.
    pub(super) chat_title: Option<&'a str>,
    pub(super) agent_id: &'a str,
    pub(super) transcript: &'a Transcript,
    pub(super) composer: &'a Composer,
    pub(super) status: &'a str,
    pub(super) model: &'a str,
    pub(super) sessions: Option<&'a SessionsOverlay>,
}

pub(super) const CONVERSATION_MIN_HEIGHT: u16 = 1;
pub(super) const STATUS_HEIGHT: u16 = 1;
pub(super) const BORDER_HEIGHT: u16 = 2;
const COMPOSER_MIN_HEIGHT: u16 = 3;
const MAX_COMPLETION_VISIBLE: usize = 6;
const COMPLETION_TITLE: &str = " Commands ";

pub(super) fn draw(frame: &mut ratatui::Frame<'_>, state: DrawState<'_>) {
    let area = frame.area();
    if let Some(sessions) = state.sessions {
        draw_sessions(frame, area, sessions);
        return;
    }

    let composer_height = composer_height(state.composer, area.height);
    let [conversation_area, composer_area, status_area] = Layout::vertical([
        Constraint::Min(CONVERSATION_MIN_HEIGHT),
        Constraint::Length(composer_height),
        Constraint::Length(STATUS_HEIGHT),
    ])
    .areas(area);

    draw_active_turn(frame, conversation_area, state.transcript);
    draw_composer(frame, composer_area, state.composer);
    draw_status(
        frame,
        status_area,
        state.chat_title.unwrap_or(state.surface_thread),
        state.agent_id,
        state.status,
        state.model,
    );

    if let Some(completion) = state.composer.completion()
        && let Some(popup) = completion_popup_area(area, composer_area, completion.candidates())
    {
        draw_completion(frame, popup, completion.candidates(), completion.selected());
    }
}

fn composer_height(composer: &Composer, area_height: u16) -> u16 {
    let available = area_height.saturating_sub(CONVERSATION_MIN_HEIGHT + STATUS_HEIGHT);
    let desired = composer.height().saturating_add(BORDER_HEIGHT);
    desired
        .min(available)
        .max(COMPOSER_MIN_HEIGHT.min(available))
}

fn completion_popup_area(area: Rect, composer_area: Rect, candidates: &[String]) -> Option<Rect> {
    let free_height = composer_area.y.saturating_sub(area.y);
    if free_height < BORDER_HEIGHT + 1 {
        return None;
    }
    let visible_candidates = candidates.len().min(MAX_COMPLETION_VISIBLE) as u16;
    let height = (visible_candidates + BORDER_HEIGHT).min(free_height);
    let minimum_width = COMPLETION_TITLE.width() + BORDER_HEIGHT as usize;
    let width = candidates
        .iter()
        .map(|candidate| candidate.width())
        .max()
        .unwrap_or(0)
        .saturating_add(6)
        .max(minimum_width)
        .min(area.width as usize) as u16;
    Some(Rect {
        x: composer_area.x,
        y: composer_area.y.saturating_sub(height),
        width,
        height,
    })
}

pub(super) fn render_block(block: &TranscriptBlock, width: usize) -> Vec<Line<'static>> {
    let width = width.max(1);
    match block {
        TranscriptBlock::User(text) => render_user(text, width),
        TranscriptBlock::Assistant(text) => {
            let mut lines = vec![Line::from(Span::styled(
                "Assistant",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ))];
            lines.extend(render_markdown(text, width));
            lines
        }
        TranscriptBlock::Tool(tool) => render_tool(tool),
        TranscriptBlock::Notice(text) => vec![Line::from(Span::styled(
            text.clone(),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::ITALIC),
        ))],
        TranscriptBlock::Error(text) => vec![Line::from(Span::styled(
            format!("Error: {text}"),
            Style::default().fg(Color::Red),
        ))],
    }
}

fn render_user(text: &str, width: usize) -> Vec<Line<'static>> {
    let prefix = "You: ";
    let indent = " ".repeat(prefix.width());
    let first_width = width.saturating_sub(prefix.width()).max(1);
    let continuation_width = width.saturating_sub(indent.width()).max(1);
    let style = Style::default()
        .fg(Color::Green)
        .add_modifier(Modifier::BOLD);
    let mut lines = Vec::new();

    for (logical_index, logical_line) in text.split('\n').enumerate() {
        let line_width = if logical_index == 0 {
            first_width
        } else {
            continuation_width
        };
        for chunk in wrap_line(logical_line, line_width) {
            let label = if lines.is_empty() { prefix } else { &indent };
            lines.push(Line::from(Span::styled(format!("{label}{chunk}"), style)));
        }
    }

    lines
}

fn wrap_line(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_width = 0;
    for character in text.chars() {
        let character_width = character.width().unwrap_or(0);
        if character_width > 0 && current_width > 0 && current_width + character_width > width {
            lines.push(std::mem::take(&mut current));
            current_width = 0;
        }
        current.push(character);
        current_width += character_width;
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(current);
    }
    lines
}

fn draw_active_turn(frame: &mut ratatui::Frame<'_>, area: Rect, transcript: &Transcript) {
    let lines = active_lines(transcript, area.width as usize);
    let scroll = lines.len().saturating_sub(area.height as usize) as u16;
    frame.render_widget(Paragraph::new(Text::from(lines)).scroll((scroll, 0)), area);
}

fn active_lines(transcript: &Transcript, width: usize) -> Vec<Line<'static>> {
    let Some(active) = transcript.active() else {
        return vec![Line::from(Span::styled(
            "Ready — type a message and press Enter",
            Style::default().fg(Color::DarkGray),
        ))];
    };

    let iteration = active.iteration.map_or_else(
        || "starting".to_string(),
        |value| format!("iteration {value}"),
    );
    let mut lines = vec![Line::from(Span::styled(
        format!("⟳ {iteration}"),
        Style::default().fg(Color::Yellow),
    ))];
    if !active.buffer.is_empty() {
        lines.extend(render_plain(&active.buffer, width));
    }
    for tool in &active.tool_cards {
        lines.extend(render_tool(tool));
    }
    lines
}

fn render_plain(text: &str, width: usize) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_width = 0;
    for character in text.chars() {
        if character == '\n' {
            lines.push(Line::raw(std::mem::take(&mut current)));
            current_width = 0;
            continue;
        }
        let character_width = character.width().unwrap_or(0);
        if character_width > 0 && current_width + character_width > width {
            lines.push(Line::raw(std::mem::take(&mut current)));
            current_width = 0;
        }
        current.push(character);
        current_width += character_width;
    }
    if !current.is_empty() || lines.is_empty() {
        lines.push(Line::raw(current));
    }
    lines
}

fn render_tool(tool: &ToolBlock) -> Vec<Line<'static>> {
    let (marker, style, detail) = match &tool.status {
        ToolStatus::Running => ("…", Style::default().fg(Color::Yellow), tool.input.clone()),
        ToolStatus::Completed {
            is_error,
            preview,
            duration_ms,
        } => {
            let style = if *is_error {
                Style::default().fg(Color::Red)
            } else {
                Style::default().fg(Color::Green)
            };
            let detail = duration_ms.map_or_else(
                || preview.clone(),
                |duration_ms| format!("{preview} ({duration_ms}ms)"),
            );
            (if *is_error { "×" } else { "✓" }, style, detail)
        }
    };
    vec![Line::from(vec![
        Span::styled(format!("{marker} {} ", tool.name), style),
        Span::styled(detail, Style::default().fg(Color::DarkGray)),
    ])]
}

fn draw_composer(frame: &mut ratatui::Frame<'_>, area: Rect, composer: &Composer) {
    let lines: Vec<Line<'static>> = composer
        .lines()
        .iter()
        .map(|line| Line::from(line.clone()))
        .collect();
    let cursor = composer.cursor();
    let visible_lines = composer_visible_lines(area.height);
    let scroll = composer_scroll(cursor.line, visible_lines);
    let content_width = area.width.saturating_sub(2).max(1) as usize;
    let line = composer.lines().get(cursor.line).map_or("", String::as_str);
    let cursor_width = line_width_until(line, cursor.column);
    let horizontal_scroll = cursor_width.saturating_sub(content_width.saturating_sub(1));
    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .scroll((scroll, horizontal_scroll.min(u16::MAX as usize) as u16))
            .block(Block::default().borders(Borders::ALL).title(" Message ")),
        area,
    );

    let cursor_x_offset = cursor_width
        .saturating_sub(horizontal_scroll)
        .min(content_width.saturating_sub(1)) as u16;
    let cursor_x = area.x.saturating_add(1).saturating_add(cursor_x_offset);
    let cursor_y = area
        .y
        .saturating_add(1)
        .saturating_add(cursor.line.saturating_sub(scroll as usize) as u16);
    frame.set_cursor_position((cursor_x, cursor_y));
}

fn composer_visible_lines(area_height: u16) -> usize {
    area_height.saturating_sub(BORDER_HEIGHT) as usize
}

fn composer_scroll(cursor_line: usize, visible_lines: usize) -> u16 {
    cursor_line
        .saturating_sub(visible_lines.saturating_sub(1))
        .min(u16::MAX as usize) as u16
}

fn line_width_until(line: &str, column: usize) -> usize {
    line.chars()
        .take(column)
        .map(|character| character.width().unwrap_or(0))
        .sum()
}

fn draw_status(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    surface_thread: &str,
    agent_id: &str,
    status: &str,
    model: &str,
) {
    let line = Line::from(vec![
        Span::styled(
            format!(" {} ", surface_thread),
            Style::default().fg(Color::Cyan),
        ),
        Span::styled(
            format!("agent={} model={} ", agent_id, model),
            Style::default().fg(Color::DarkGray),
        ),
        Span::raw(status),
        Span::styled("  Ctrl-C/Ctrl-D quit", Style::default().fg(Color::DarkGray)),
    ]);
    frame.render_widget(Paragraph::new(line), area);
}

fn draw_completion(
    frame: &mut ratatui::Frame<'_>,
    area: Rect,
    candidates: &[String],
    selected: usize,
) {
    let visible = area.height.saturating_sub(BORDER_HEIGHT) as usize;
    let scroll = completion_scroll(selected, candidates.len(), visible);
    let lines: Vec<Line<'static>> = candidates
        .iter()
        .enumerate()
        .skip(scroll)
        .take(visible)
        .map(|(index, candidate)| {
            let style = if index == selected {
                Style::default().fg(Color::Black).bg(Color::Cyan)
            } else {
                Style::default()
            };
            Line::from(Span::styled(format!(" {candidate}"), style))
        })
        .collect();
    frame.render_widget(
        Paragraph::new(Text::from(lines)).block(
            Block::default()
                .borders(Borders::ALL)
                .title(COMPLETION_TITLE),
        ),
        area,
    );
}

fn completion_scroll(selected: usize, total: usize, visible: usize) -> usize {
    let max_start = total.saturating_sub(visible);
    selected
        .saturating_sub(visible.saturating_sub(1))
        .min(max_start)
}

fn draw_sessions(frame: &mut ratatui::Frame<'_>, area: Rect, sessions: &SessionsOverlay) {
    frame.render_widget(Clear, area);
    let lines: Vec<Line<'static>> = if sessions.sessions().is_empty() {
        vec![
            Line::from("No saved sessions"),
            Line::from("n: new  Esc: close"),
        ]
    } else {
        let visible = sessions.visible_range(area.height.saturating_sub(BORDER_HEIGHT) as usize);
        sessions
            .sessions()
            .iter()
            .enumerate()
            .skip(visible.start)
            .take(visible.len())
            .map(|(index, session)| {
                let marker = if index == sessions.selected() {
                    "▸"
                } else {
                    " "
                };
                let title = session
                    .chat_title
                    .as_deref()
                    .unwrap_or(&session.surface_thread);
                Line::from(format!(
                    "{marker} {title}  [{}]  {}",
                    session.agent_id, session.last_message_time
                ))
            })
            .collect()
    };
    frame.render_widget(
        Paragraph::new(Text::from(lines))
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" Sessions — Enter open, n new, Esc close "),
            )
            .wrap(ratatui::widgets::Wrap { trim: false }),
        area,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::composer::InputEvent;
    use egopulse_runtime::local_api::protocol::TurnEvent;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serde_json::json;

    fn rendered(terminal: &Terminal<TestBackend>) -> String {
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    fn line_text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn rows(terminal: &Terminal<TestBackend>) -> Vec<String> {
        let buffer = terminal.backend().buffer();
        let width = buffer.area.width as usize;
        buffer
            .content
            .chunks(width)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect())
            .collect()
    }

    fn draw_app(
        terminal: &mut Terminal<TestBackend>,
        transcript: &Transcript,
        composer: &Composer,
        status: &str,
    ) {
        terminal
            .draw(|frame| {
                draw(
                    frame,
                    DrawState {
                        chat_title: None,
                        surface_thread: "session",
                        agent_id: "default",
                        transcript,
                        composer,
                        status,
                        model: "test-model",
                        sessions: None,
                    },
                );
            })
            .expect("draw succeeds");
    }

    #[test]
    fn user_block_preserves_newlines_and_wraps_continuations() {
        // Arrange
        let block = TranscriptBlock::User("first\nsecond".to_string());

        // Act
        let lines = render_block(&block, 20);

        // Assert
        assert_eq!(lines.len(), 2);
        assert_eq!(line_text(&lines[0]), "You: first");
        assert_eq!(line_text(&lines[1]), "     second");

        // Act
        let wrapped = render_block(&TranscriptBlock::User("123456789".to_string()), 10);

        // Assert
        assert_eq!(wrapped.len(), 2);
        assert_eq!(line_text(&wrapped[0]), "You: 12345");
        assert_eq!(line_text(&wrapped[1]), "     6789");
    }

    #[test]
    fn test_backend_contains_composer_and_status() {
        // Arrange
        let transcript = Transcript::new();
        let composer = Composer::new();
        let mut terminal = Terminal::new(TestBackend::new(60, 10)).expect("test terminal");

        // Act
        terminal
            .draw(|frame| {
                draw(
                    frame,
                    DrawState {
                        chat_title: None,
                        surface_thread: "session",
                        agent_id: "default",
                        transcript: &transcript,
                        composer: &composer,
                        status: "Ready",
                        model: "test-model",
                        sessions: None,
                    },
                );
            })
            .expect("draw succeeds");

        // Assert
        let rendered = rendered(&terminal);
        assert!(rendered.contains("Message"));
        assert!(rendered.contains("Ready"));
        assert!(rendered.contains("test-model"));
    }

    #[test]
    fn completion_popup_lists_candidates() {
        // Arrange
        let transcript = Transcript::new();
        let mut composer = Composer::new();
        composer.set_completion_candidates(["/model", "/models"]);
        let mut terminal = Terminal::new(TestBackend::new(60, 10)).expect("test terminal");

        // Act
        terminal
            .draw(|frame| {
                draw(
                    frame,
                    DrawState {
                        chat_title: None,
                        surface_thread: "session",
                        agent_id: "default",
                        transcript: &transcript,
                        composer: &composer,
                        status: "Ready",
                        model: "test-model",
                        sessions: None,
                    },
                );
            })
            .expect("draw succeeds");

        // Assert
        let rendered = rendered(&terminal);
        assert!(rendered.contains("Commands"));
        assert!(rendered.contains("/model"));
        assert!(rendered.contains("/models"));
    }

    #[test]
    fn tool_card_shows_pending_and_result_states() {
        // Arrange
        let mut transcript = Transcript::new();
        transcript.begin_turn("run");
        transcript.apply_turn_event(TurnEvent::ToolStart {
            call_id: "call-1".to_string(),
            name: "shell".to_string(),
            input: json!({"command": "pwd"}),
        });
        let composer = Composer::new();
        let mut terminal = Terminal::new(TestBackend::new(60, 12)).expect("test terminal");

        // Act
        terminal
            .draw(|frame| {
                draw(
                    frame,
                    DrawState {
                        chat_title: None,
                        surface_thread: "session",
                        agent_id: "default",
                        transcript: &transcript,
                        composer: &composer,
                        status: "Working…",
                        model: "test-model",
                        sessions: None,
                    },
                );
            })
            .expect("draw pending tool");

        // Assert
        let pending = rendered(&terminal);
        assert!(pending.contains("… shell"));

        // Act
        transcript.apply_turn_event(TurnEvent::ToolResult {
            call_id: "call-1".to_string(),
            name: "shell".to_string(),
            is_error: false,
            preview: "/tmp".to_string(),
            duration_ms: 12,
        });
        terminal
            .draw(|frame| {
                draw(
                    frame,
                    DrawState {
                        chat_title: None,
                        surface_thread: "session",
                        agent_id: "default",
                        transcript: &transcript,
                        composer: &composer,
                        status: "Working…",
                        model: "test-model",
                        sessions: None,
                    },
                );
            })
            .expect("draw completed tool");

        // Assert
        let completed = rendered(&terminal);
        assert!(completed.contains("✓ shell"));
        assert!(completed.contains("/tmp (12ms)"));
    }

    #[test]
    fn long_line_keeps_cursor_inside_composer() {
        // Arrange
        let transcript = Transcript::new();
        let mut composer = Composer::new();
        composer.handle(InputEvent::Paste("01234567890123456789".to_string()));
        let mut terminal = Terminal::new(TestBackend::new(12, 10)).expect("test terminal");

        // Act
        terminal
            .draw(|frame| {
                draw(
                    frame,
                    DrawState {
                        chat_title: None,
                        surface_thread: "session",
                        agent_id: "default",
                        transcript: &transcript,
                        composer: &composer,
                        status: "Ready",
                        model: "test-model",
                        sessions: None,
                    },
                );
            })
            .expect("draw succeeds");

        // Assert
        terminal.backend_mut().assert_cursor_position((10, 7));
    }

    #[test]
    fn eight_line_input_is_fully_visible_in_twelve_line_viewport() {
        // Arrange
        let transcript = Transcript::new();
        let mut composer = Composer::new();
        let input = (1..=8)
            .map(|line| format!("line{line}"))
            .collect::<Vec<_>>()
            .join("\n");
        composer.handle(InputEvent::Paste(input));
        let mut terminal = Terminal::new(TestBackend::new(80, 12)).expect("test terminal");

        // Act
        draw_app(&mut terminal, &transcript, &composer, "Ready");

        // Assert
        let rows = rows(&terminal);
        assert_eq!(rows.len(), 12);
        for (row_index, line_number) in (2..=9).zip(1..=8) {
            assert!(
                rows[row_index].contains(&format!("line{line_number}")),
                "row {row_index}: {}",
                rows[row_index]
            );
        }
        assert!(rows[11].contains("Ready"));
        terminal.backend_mut().assert_cursor_position((6, 9));
    }

    #[test]
    fn short_terminals_keep_conversation_status_and_composer_inside_viewport() {
        for height in [10, 11] {
            // Arrange
            let transcript = Transcript::new();
            let mut composer = Composer::new();
            composer.handle(InputEvent::Paste("1\n2\n3\n4\n5\n6\n7\n8".to_string()));
            let mut terminal = Terminal::new(TestBackend::new(80, height)).expect("test terminal");

            // Act
            draw_app(&mut terminal, &transcript, &composer, "Ready");

            // Assert
            let rows = rows(&terminal);
            assert_eq!(rows.len(), height as usize);
            assert!(
                rows[0].contains("Ready —"),
                "conversation missing at height {height}: {}",
                rows[0]
            );
            assert!(
                rows[height as usize - 1].contains("Ready"),
                "status missing at height {height}: {}",
                rows[height as usize - 1]
            );
            assert!(rendered(&terminal).contains("Message"));
        }
    }

    #[test]
    fn completion_popup_scrolls_to_selected_candidate() {
        // Arrange
        let transcript = Transcript::new();
        let mut composer = Composer::new();
        composer.handle(InputEvent::Paste("/".to_string()));
        composer.set_completion_candidates((0..10).map(|index| format!("/cmd{index}")));
        composer.move_completion(7);
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).expect("test terminal");

        // Act
        draw_app(&mut terminal, &transcript, &composer, "Ready");

        // Assert
        let rendered = rendered(&terminal);
        assert!(rendered.contains("Commands"));
        for index in 2..=7 {
            assert!(
                rendered.contains(&format!("/cmd{index}")),
                "selected window must show /cmd{index}"
            );
        }
        for index in [0, 1, 8, 9] {
            assert!(!rendered.contains(&format!("/cmd{index}")));
        }
    }

    #[test]
    fn completion_popup_is_skipped_without_room_above_composer() {
        // Arrange
        let transcript = Transcript::new();
        let mut composer = Composer::new();
        composer.handle(InputEvent::Paste("1\n2\n3\n4\n5\n6\n7\n8".to_string()));
        composer.set_completion_candidates(["/model", "/models"]);
        let mut terminal = Terminal::new(TestBackend::new(60, 10)).expect("test terminal");

        // Act
        draw_app(&mut terminal, &transcript, &composer, "Ready");

        // Assert
        let rendered = rendered(&terminal);
        assert!(!rendered.contains("Commands"));
        assert!(!rendered.contains("/model"));
    }

    #[test]
    fn completion_popup_clips_to_available_height_and_keeps_selection_visible() {
        // Arrange
        let transcript = Transcript::new();
        let mut composer = Composer::new();
        composer.handle(InputEvent::Paste("1\n2\n3\n4".to_string()));
        composer.set_completion_candidates((0..8).map(|index| format!("/cmd{index}")));
        composer.move_completion(5);
        let mut terminal = Terminal::new(TestBackend::new(40, 10)).expect("test terminal");

        // Act
        draw_app(&mut terminal, &transcript, &composer, "Ready");

        // Assert
        let rendered = rendered(&terminal);
        assert!(rendered.contains("Commands"));
        assert!(rendered.contains("/cmd5"));
        for index in [0, 4, 6, 7] {
            assert!(!rendered.contains(&format!("/cmd{index}")));
        }
    }

    #[test]
    fn completion_popup_width_covers_title_and_wide_candidates() {
        // Arrange: a short candidate still needs room for the full title.
        let transcript = Transcript::new();
        let mut composer = Composer::new();
        composer.set_completion_candidates(["/a"]);
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).expect("test terminal");

        // Act
        draw_app(&mut terminal, &transcript, &composer, "Ready");

        // Assert
        assert!(rendered(&terminal).contains(" Commands "));
        let narrow = completion_popup_area(
            Rect::new(0, 0, 8, 12),
            Rect::new(0, 8, 8, 3),
            &["/a-very-long-command".to_string()],
        )
        .expect("popup");
        assert_eq!(narrow.width, 8);

        // Act: a full-width candidate is measured by display width.
        composer.set_completion_candidates(["あいうえお"]);
        draw_app(&mut terminal, &transcript, &composer, "Ready");

        // Assert
        let rendered = rendered(&terminal);
        for character in "あいうえお".chars() {
            assert!(rendered.contains(character), "missing {character}");
        }
    }
}
