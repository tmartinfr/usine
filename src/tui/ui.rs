//! Rendering of the App state with ratatui widgets.

use std::collections::HashMap;

use ansi_to_tui::IntoText;
use chrono::{Duration, Local};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Cell, Clear, Paragraph, Row, Table, TableState, Wrap};
use usine::config::display_path;
use usine::connectors::claude::{Agent, Session};
use usine::model::{Issue, MergeRequest, Role, StatusCategory};

use super::app::{
    App, Content, Focus, Item, Level, MENU_ENTRIES, Menu, Pane, StatusMenu, View, claude_state,
    review_state,
};
use super::sort::{
    ISSUE_COLUMNS, MR_COLUMNS, ReviewState, Sort, merge_readiness, pipeline_rank, priority_rank,
};

/// Color of focused borders, titles and key hints.
const ACCENT: Color = Color::Cyan;
/// Color of the Claude review pane.
const CLAUDE: Color = Color::Magenta;
const MUTED: Color = Color::DarkGray;

/// A table cell: text and style.
type Styled = (String, Style);

/// Columns of the MRs in the split view, as indexes into `MR_COLUMNS`.
const SPLIT_MR_CELLS: [usize; 9] = [0, 1, 2, 3, 4, 5, 6, 8, 9];

pub fn render(frame: &mut Frame, app: &mut App) {
    // The bottom panes show the sessions of the selected MR, if any.
    let starting = app.selected_mr().is_some_and(|mr| app.starting.contains(&mr.reference));
    let review = starting || app.selected_review().is_some();
    let review_height = match (app.selected_review(), app.selected_claude()) {
        (None, None) if starting => Constraint::Length(3),
        (None, None) => Constraint::Length(0),
        _ => Constraint::Fill(2),
    };
    let calls_height = if app.show_calls { Constraint::Fill(1) } else { Constraint::Length(0) };
    // As high as its rows (borders and header included), up to 8 of them.
    let agents_height = match app.show_agents {
        true => Constraint::Length(app.agents().len().clamp(1, 8) as u16 + 3),
        false => Constraint::Length(0),
    };
    let notifications_height =
        if app.show_notifications { Constraint::Fill(1) } else { Constraint::Length(0) };
    // The split view uses the height of both stacked panes.
    let middle_height = match app.view {
        View::Stacked => Constraint::Fill(1),
        View::Split => Constraint::Length(0),
    };
    let [top, middle, bottom, agents, notifications, calls, footer] = Layout::vertical([
        Constraint::Fill(1),
        middle_height,
        review_height,
        agents_height,
        notifications_height,
        calls_height,
        Constraint::Length(1),
    ])
    .areas(frame.area());

    match app.view {
        View::Stacked => render_stacked(frame, top, middle, app),
        View::Split => render_split(frame, top, app),
    }
    match (review, app.selected_claude()) {
        (true, Some(session)) => {
            let [left, right] =
                Layout::horizontal([Constraint::Fill(1), Constraint::Fill(1)]).areas(bottom);
            render_review(frame, left, app);
            render_claude(frame, right, app, session);
        }
        (true, None) => render_review(frame, bottom, app),
        (false, Some(session)) => render_claude(frame, bottom, app, session),
        (false, None) => {}
    }
    if app.show_agents {
        render_agents(frame, agents, app);
    }
    if app.show_notifications {
        render_notifications(frame, notifications, app);
    }
    if app.show_calls {
        render_calls(frame, calls, app);
    }
    render_footer(frame, footer, app);
    if let Some(menu) = &mut app.menu {
        render_menu(frame, frame.area(), menu);
    }
    if let Some(menu) = &mut app.status_menu {
        render_status_menu(frame, frame.area(), menu, &app.status_colors);
    }
    if let Some((issue, scroll)) = &mut app.viewing {
        render_issue(frame, frame.area(), issue, scroll, &app.status_colors);
    }
}

/// The issue shown by `v`, centered over the panes.
fn render_issue(
    frame: &mut Frame,
    area: Rect,
    issue: &Issue,
    scroll: &mut u16,
    status_colors: &HashMap<String, Color>,
) {
    let cells = issue_row(issue, status_colors);
    let (status, priority) = (&cells[1], &cells[2]);
    let mut text = vec![
        Line::from(issue.title.clone()).bold(),
        Line::from(vec![
            Span::styled(status.0.clone(), status.1),
            Span::styled("  priority ", Style::new().fg(MUTED)),
            Span::styled(priority.0.clone(), priority.1),
            Span::styled(format!("  {}", issue.kind), Style::new().fg(MUTED)),
        ]),
        Line::default(),
    ];
    match issue.description.as_str() {
        "" => text.push(Line::from("No description.").fg(MUTED)),
        description => text.extend(description.lines().map(|line| Line::from(line.to_string()))),
    }
    let width = area.width.saturating_sub(4).min(100);
    let height = area.height.saturating_sub(4);
    let popup = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    let title = Span::styled(format!(" {} ", issue.key), Style::new().fg(ACCENT).bold());
    let block = pane_block(vec![title], ACCENT);
    let inner = block.inner(popup);
    let paragraph = Paragraph::new(text).wrap(Wrap { trim: false });
    // Keys scroll freely: stop at the last screen of text.
    let last = paragraph.line_count(inner.width).saturating_sub(inner.height as usize);
    *scroll = (*scroll).min(last as u16);
    frame.render_widget(Clear, popup);
    frame.render_widget(paragraph.scroll((*scroll, 0)).block(block), popup);
}

/// The menu of `c`, centered over the panes.
fn render_menu(frame: &mut Frame, area: Rect, menu: &mut Menu) {
    let (title, rows): (String, Vec<Row>) = match &menu.conversations {
        None => (
            menu.mr.reference.clone(),
            MENU_ENTRIES
                .iter()
                .enumerate()
                .map(|(n, entry)| {
                    Row::new(vec![Cell::from((n + 1).to_string()).fg(ACCENT), Cell::from(*entry)])
                })
                .collect(),
        ),
        Some(conversations) => (
            format!("Resume in {}", display_path(menu.mr.worktree.as_deref())),
            conversations
                .iter()
                .map(|c| {
                    let updated = c.updated.format("%Y-%m-%d %H:%M").to_string();
                    Row::new(vec![Cell::from(updated).fg(MUTED), Cell::from(c.title.clone())])
                })
                .collect(),
        ),
    };
    let first_width = if menu.conversations.is_some() { 16 } else { 1 };
    render_popup(frame, area, title, rows, first_width, &mut menu.table);
}

/// The menu of `m`: target statuses, with the transition name when it differs.
fn render_status_menu(
    frame: &mut Frame,
    area: Rect,
    menu: &mut StatusMenu,
    status_colors: &HashMap<String, Color>,
) {
    let rows: Vec<Row> = menu.transitions.iter().map(|t| {
        let style = status_style(&t.status, t.status_category, status_colors);
        let name = if t.name.eq_ignore_ascii_case(&t.status) { String::new() } else { t.name.clone() };
        Row::new(vec![Cell::from(t.status.clone()).style(style), Cell::from(name).fg(MUTED)])
    }).collect();
    let first_width = menu.transitions.iter().map(|t| t.status.chars().count()).max().unwrap_or(0);
    let title = format!("Move {} to", menu.key);
    render_popup(frame, area, title, rows, first_width as u16, &mut menu.table);
}

/// A two-column menu centered over the panes.
fn render_popup(
    frame: &mut Frame,
    area: Rect,
    title: String,
    rows: Vec<Row>,
    first_width: u16,
    state: &mut TableState,
) {
    let width = area.width.saturating_sub(4).min(100);
    let height = (rows.len() as u16 + 2).min(area.height.saturating_sub(2));
    let popup = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    let block = pane_block(vec![Span::styled(format!(" {title} "), Style::new().fg(ACCENT).bold())], ACCENT);
    let table = Table::new(rows, [Constraint::Length(first_width), Constraint::Fill(1)])
        .column_spacing(2)
        .block(block)
        .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD));
    frame.render_widget(Clear, popup);
    frame.render_stateful_widget(table, popup, state);
}

fn render_stacked(frame: &mut Frame, top: Rect, middle: Rect, app: &mut App) {
    let status_colors = &app.status_colors;
    let issue_row = |issue: &Issue| issue_row(issue, status_colors);
    render_pane(
        frame,
        top,
        PaneView {
            title: "Jira issues",
            section: "[jira]",
            header: &ISSUE_COLUMNS,
            row: &issue_row,
            focused: app.focus == Focus::Jira,
            choosing: app.sorting.filter(|_| app.focus == Focus::Jira),
            config_path: &app.config_path,
        },
        &mut app.jira,
    );
    let (reviews, starting, claude) = (&app.reviews, &app.starting, &app.claude_sessions);
    let merge_request_row = |mr: &MergeRequest| merge_request_row(mr, reviews, starting, claude);
    render_pane(
        frame,
        middle,
        PaneView {
            title: "GitLab MRs",
            section: "[gitlab]",
            header: &MR_COLUMNS,
            row: &merge_request_row,
            focused: app.focus == Focus::Gitlab,
            choosing: app.sorting.filter(|_| app.focus == Focus::Gitlab),
            config_path: &app.config_path,
        },
        &mut app.gitlab,
    );
}

/// Issues on the left, their MRs on the right, then the MRs of no listed issue.
fn render_split(frame: &mut Frame, area: Rect, app: &mut App) {
    let [left, right] = Layout::horizontal([Constraint::Fill(1), Constraint::Fill(1)]).areas(area);
    let (issues, mrs) = (app.jira.items(), app.gitlab.items());
    let blank = |count: usize| vec![(String::new(), Style::new()); count];
    let (mut issue_rows, mut mr_rows) = (Vec::new(), Vec::new());
    for (n, &(issue, mr)) in app.linked_rows.iter().enumerate() {
        // An issue with several MRs is shown on its first row only.
        let first = n == 0 || app.linked_rows[n - 1].0 != issue;
        issue_rows.push(match issue {
            Some(issue) if first => issue_row(&issues[issue], &app.status_colors),
            _ => blank(ISSUE_COLUMNS.len()),
        });
        mr_rows.push(match mr {
            Some(mr) => {
                let cells =
                    merge_request_row(&mrs[mr], &app.reviews, &app.starting, &app.claude_sessions);
                SPLIT_MR_CELLS.iter().map(|&c| cells[c].clone()).collect()
            }
            None => blank(SPLIT_MR_CELLS.len()),
        });
    }
    let jira_count = matches!(app.jira.content, Content::Loaded(_)).then_some(issues.len());
    let gitlab_count = matches!(app.gitlab.content, Content::Loaded(_)).then_some(mrs.len());

    // The focused side is highlighted, the other side of the same row is bold.
    let focus = app.focus;
    let highlight = |side: Focus| match focus {
        f if f == side => Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD),
        _ => Style::new().bold(),
    };

    // Once loaded, a side shows its rows even when it has no item of its own.
    let block = titled_block("Jira issues", jira_count, app.jira.loading, focus == Focus::Jira);
    let text = placeholder(&app.jira.content, "[jira]", &app.config_path);
    match text.filter(|_| jira_count.is_none()) {
        Some(text) => render_message(frame, left, block, text),
        None => {
            let header = header_labels(&ISSUE_COLUMNS, app.jira.sort);
            let choosing = app.sorting.filter(|_| focus == Focus::Jira);
            let style = highlight(Focus::Jira);
            let table = &mut app.linked_table;
            let rows = issue_rows.into_iter().map(lines).collect();
            render_table(frame, left, block, header, choosing, rows, style, table);
        }
    }

    // Same rows and selection as the issues: both sides scroll together.
    let mut linked_table = app.linked_table;
    let focused = focus == Focus::LinkedMrs;
    let block = titled_block("GitLab MRs", gitlab_count, app.gitlab.loading, focused);
    let text = placeholder(&app.gitlab.content, "[gitlab]", &app.config_path);
    match text.filter(|_| gitlab_count.is_none()) {
        Some(text) => render_message(frame, right, block, text),
        None => {
            let header = SPLIT_MR_CELLS.iter().map(|&c| MR_COLUMNS[c].to_string()).collect();
            let style = highlight(Focus::LinkedMrs);
            let rows = mr_rows.into_iter().map(lines).collect();
            render_table(frame, right, block, header, None, rows, style, &mut linked_table);
        }
    }
}

/// Table cells of `row`, one span each.
fn lines(row: Vec<Styled>) -> Vec<Line<'static>> {
    row.into_iter().map(|(text, style)| Line::styled(text, style)).collect()
}

struct PaneView<'a, T> {
    title: &'a str,
    section: &'a str,
    header: &'a [&'a str],
    row: &'a dyn Fn(&T) -> Vec<Styled>,
    focused: bool,
    /// Column highlighted while choosing the sort column.
    choosing: Option<usize>,
    config_path: &'a str,
}

/// Cells of `mr`, one per column of `MR_COLUMNS`. `claude`: sessions running
/// Claude in a worktree.
fn merge_request_row(
    mr: &MergeRequest,
    reviews: &[Session],
    starting: &[String],
    claude: &[Session],
) -> Vec<Styled> {
    let marker = |state| match state {
        ReviewState::Starting => ("~".to_string(), Style::new().fg(Color::Yellow).bold()),
        ReviewState::Finished => ("*".to_string(), Style::new().fg(Color::Blue).bold()),
        ReviewState::Running => ("*".to_string(), Style::new().fg(Color::Green).bold()),
        ReviewState::Absent => (" ".to_string(), Style::new()),
    };
    let title_style = if mr.draft { Style::new().fg(MUTED).italic() } else { Style::new() };
    let role = match mr.role {
        Role::Author => ("author".to_string(), Style::new().fg(MUTED)),
        Role::Reviewer => ("reviewer".to_string(), Style::new().fg(Color::LightBlue)),
    };
    vec![
        marker(review_state(reviews, starting, mr)),
        marker(claude_state(claude, mr)),
        role,
        (mr.author.clone(), Style::new()),
        (mr.reference.clone(), Style::new().bold()),
        (mr.merge_status.clone(), Style::new().fg(merge_status_color(&mr.merge_status))),
        pipeline_cell(mr.pipeline.as_deref()),
        updated_cell(mr.updated),
        (mr.title.clone(), title_style),
        (display_path(mr.worktree.as_deref()), Style::new().fg(MUTED)),
    ]
}

/// Color of `status` from `status_colors`, else of its category.
fn status_style(status: &str, category: StatusCategory, status_colors: &HashMap<String, Color>) -> Style {
    let color = match category {
        StatusCategory::Todo => Color::Blue,
        StatusCategory::InProgress => Color::Yellow,
        StatusCategory::Done => Color::Green,
    };
    Style::new().fg(status_colors.get(&status.to_lowercase()).copied().unwrap_or(color))
}

fn issue_row(issue: &Issue, status_colors: &HashMap<String, Color>) -> Vec<Styled> {
    let priority_color = priority_color(issue.priority.as_deref());
    let priority = issue.priority.clone().unwrap_or_else(|| "-".into());
    vec![
        (issue.key.clone(), Style::new().bold()),
        (issue.status.clone(), status_style(&issue.status, issue.status_category, status_colors)),
        (priority, Style::new().fg(priority_color)),
        updated_cell(issue.updated),
        (issue.title.clone(), Style::new()),
    ]
}

fn priority_color(priority: Option<&str>) -> Color {
    match priority_rank(priority) {
        0 => Color::LightRed,
        1 => Color::Red,
        2 => Color::Yellow,
        3 => Color::Green,
        4 => Color::Blue,
        _ => MUTED,
    }
}

fn merge_status_color(status: &str) -> Color {
    match merge_readiness(status) {
        0 => Color::Green,
        1 => Color::Yellow,
        2 => Color::Red,
        _ => MUTED,
    }
}

fn pipeline_cell(pipeline: Option<&str>) -> Styled {
    let color = match pipeline_rank(pipeline) {
        0 => Color::Green,
        1 => Color::Yellow,
        2 => Color::Red,
        _ => MUTED,
    };
    (pipeline.unwrap_or("-").to_string(), Style::new().fg(color))
}

/// Dates of the last 24 hours stand out, older ones are muted.
fn updated_cell(updated: chrono::DateTime<chrono::FixedOffset>) -> Styled {
    let recent = Local::now().fixed_offset() - updated < Duration::hours(24);
    let style = if recent { Style::new().fg(Color::White) } else { Style::new().fg(MUTED) };
    (updated.format("%Y-%m-%d").to_string(), style)
}

fn pane_block<'a>(title: Vec<Span<'a>>, border: Color) -> Block<'a> {
    Block::bordered()
        .title(Line::from(title))
        .border_style(Style::new().fg(border))
}

/// Bordered block titled `name (count)`, highlighted when focused.
fn titled_block(name: &str, count: Option<usize>, loading: bool, focused: bool) -> Block<'static> {
    let (border, title_style) = if focused {
        (ACCENT, Style::new().fg(ACCENT).bold())
    } else {
        (MUTED, Style::new().bold())
    };
    pane_block(title_spans(name, count, loading, title_style), border)
}

/// `name (count)`, then `(refreshing)` while loading.
fn title_spans(name: &str, count: Option<usize>, loading: bool, style: Style) -> Vec<Span<'static>> {
    let mut title = vec![Span::styled(format!(" {name} "), style)];
    if let Some(count) = count {
        title.push(Span::styled(format!("({count}) "), Style::new().fg(MUTED)));
    }
    if loading {
        title.push(Span::styled("(refreshing) ", Style::new().fg(Color::Yellow)));
    }
    title
}

/// What to show instead of the table when `content` has no item.
fn placeholder<T>(content: &Content<T>, section: &str, config_path: &str) -> Option<Line<'static>> {
    Some(match content {
        Content::Loaded(items) if !items.is_empty() => return None,
        Content::NotConfigured => {
            Line::from(format!("No {section} section in {config_path}")).fg(Color::Yellow)
        }
        Content::Pending => Line::from("Loading...").fg(MUTED).italic(),
        Content::Failed(err) => Line::from(err.clone()).fg(Color::Red),
        Content::Loaded(_) => Line::from("Nothing to show.").fg(MUTED),
    })
}

fn render_message(frame: &mut Frame, area: Rect, block: Block, text: Line) {
    frame.render_widget(Paragraph::new(text).wrap(Wrap { trim: true }).block(block), area);
}

fn render_pane<T: Item>(frame: &mut Frame, area: Rect, view: PaneView<T>, pane: &mut Pane<T>) {
    let count = match &pane.content {
        Content::Loaded(items) => Some(items.len()),
        _ => None,
    };
    let block = titled_block(view.title, count, pane.loading, view.focused);
    if let Some(text) = placeholder(&pane.content, view.section, view.config_path) {
        render_message(frame, area, block, text);
        return;
    }
    let rows = pane.items().iter().map(|item| lines((view.row)(item))).collect();
    let header = header_labels(view.header, pane.sort);
    let highlight = if view.focused {
        Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD)
    } else {
        Style::new()
    };
    render_table(frame, area, block, header, view.choosing, rows, highlight, &mut pane.table);
}

/// Table with a highlighted header cell while choosing the sort column.
#[allow(clippy::too_many_arguments)]
fn render_table(
    frame: &mut Frame,
    area: Rect,
    block: Block,
    header: Vec<String>,
    choosing: Option<usize>,
    rows: Vec<Vec<Line<'static>>>,
    highlight: Style,
    state: &mut TableState,
) {
    let mut widths: Vec<usize> = header.iter().map(|h| h.chars().count()).collect();
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.width());
        }
    }
    // Every column fits its content, except the last one which takes the rest.
    let last = widths.len() - 1;
    let constraints = widths.iter().enumerate().map(|(i, &w)| match i {
        i if i == last => Constraint::Fill(1),
        _ => Constraint::Length(w as u16),
    });
    let rows = rows.into_iter().map(Row::new);
    let header = Row::new(header.into_iter().enumerate().map(|(i, label)| {
        let cell = Cell::from(label);
        if choosing == Some(i) { cell.reversed() } else { cell }
    }))
    .style(Style::new().fg(Color::Yellow).bold().underlined());
    let table = Table::new(rows, constraints)
        .header(header)
        .column_spacing(2)
        .row_highlight_style(highlight)
        .block(block);
    frame.render_stateful_widget(table, area, state);
}

/// Column names, with `^` (ascending) or `v` (descending) on the sort column.
fn header_labels(columns: &[&str], sort: Option<Sort>) -> Vec<String> {
    columns
        .iter()
        .enumerate()
        .map(|(i, name)| match sort {
            Some(sort) if sort.column == i => {
                format!("{name} {}", if sort.descending { "v" } else { "^" })
            }
            _ => name.to_string(),
        })
        .collect()
}

/// Live view of the review session of the selected MR.
/// Review of the selected MR, running, finished or starting.
fn render_review(frame: &mut Frame, area: Rect, app: &App) {
    let title_style = Style::new().fg(CLAUDE).bold();
    let Some(mr) = app.selected_mr() else { return };
    let mut title = vec![
        Span::styled(" Review ", title_style),
        Span::styled(format!("{} ", mr.reference), Style::new().bold()),
    ];
    let Some(review) = app.selected_review() else {
        title.push(Span::styled("[starting] ", Style::new().fg(Color::Yellow)));
        let text = Line::from("Preparing the worktree and starting Claude...").fg(Color::Yellow);
        frame.render_widget(Paragraph::new(text).block(pane_block(title, MUTED)), area);
        return;
    };

    title.push(session_state(review));
    title.extend([
        Span::styled(" a", Style::new().fg(ACCENT).bold()),
        Span::styled(": attach ", Style::new().fg(MUTED)),
    ]);
    render_preview(frame, area, pane_block(title, CLAUDE), app.preview_of(&review.name));
}

/// Live screen of the Claude session started with `c` on the selected MR.
fn render_claude(frame: &mut Frame, area: Rect, app: &App, session: &Session) {
    let mut title = vec![Span::styled(" Claude ", Style::new().fg(CLAUDE).bold())];
    title.push(session_state(session));
    // Once Claude exited, `c` opens the menu again.
    let action = if session.finished { ": menu " } else { ": attach " };
    title.extend([
        Span::styled(" c", Style::new().fg(ACCENT).bold()),
        Span::styled(action, Style::new().fg(MUTED)),
    ]);
    render_preview(frame, area, pane_block(title, CLAUDE), app.preview_of(&session.name));
}

fn session_state(session: &Session) -> Span<'static> {
    match session.finished {
        true => Span::styled("[finished] ", Style::new().fg(Color::Blue).bold()),
        false => Span::styled("[running] ", Style::new().fg(Color::Green).bold()),
    }
}

/// End of a captured session screen, like a terminal would show it.
fn render_preview(frame: &mut Frame, area: Rect, block: Block, raw: Option<&str>) {
    let raw = raw.unwrap_or("");
    let inner_height = area.height.saturating_sub(2) as usize;
    // The preview keeps Claude's colors; unparsable output falls back to plain text.
    let text = raw.into_text().unwrap_or_else(|_| Text::raw(raw));
    let skip = text.lines.len().saturating_sub(inner_height);
    let lines: Vec<Line> = text.lines.into_iter().skip(skip).collect();
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

/// Calls made by the connectors, latest at the bottom.
fn render_calls(frame: &mut Frame, area: Rect, app: &App) {
    let calls = app.api_log.calls();
    let title = vec![
        Span::styled(" API calls ", Style::new().bold()),
        Span::styled(format!("({}) ", calls.len()), Style::new().fg(MUTED)),
        Span::styled(" l", Style::new().fg(ACCENT).bold()),
        Span::styled(": hide ", Style::new().fg(MUTED)),
    ];
    let block = pane_block(title, MUTED);
    if calls.is_empty() {
        let text = Line::from("No call yet.").fg(MUTED);
        frame.render_widget(Paragraph::new(text).block(block), area);
        return;
    }
    let inner_height = area.height.saturating_sub(2) as usize;
    let skip = calls.len().saturating_sub(inner_height);
    let lines: Vec<Line> = calls[skip..]
        .iter()
        .map(|call| {
            let (outcome, color) = match &call.outcome {
                Ok(status) if (200..300).contains(status) => (status.to_string(), Color::Green),
                Ok(status) => (status.to_string(), Color::Red),
                Err(err) => (err.clone(), Color::Red),
            };
            let duration = format!("{}ms", call.duration.as_millis());
            Line::from(vec![
                Span::styled(format!("{}  ", call.at.format("%H:%M:%S")), Style::new().fg(MUTED)),
                Span::raw(format!("{:<4}  ", call.method)),
                Span::styled(format!("{outcome:<3}  "), Style::new().fg(color)),
                Span::styled(format!("{duration:>6}  "), Style::new().fg(MUTED)),
                Span::raw(call.url.clone()),
            ])
        })
        .collect();
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

/// Every Claude session running on this machine.
fn render_agents(frame: &mut Frame, area: Rect, app: &mut App) {
    let focused = app.focus == Focus::Agents;
    let count = app.agents.as_ref().ok().map(Vec::len);
    let block = titled_block("Claude instances", count, false, focused);
    let text = match &app.agents {
        Err(err) => Some(Line::from(err.clone()).fg(Color::Red)),
        Ok(agents) if agents.is_empty() => Some(Line::from("No Claude running.").fg(MUTED)),
        Ok(_) => None,
    };
    if let Some(text) = text {
        render_message(frame, area, block, text);
        return;
    }
    let rows = app.agents().iter().map(|agent| lines(agent_row(agent))).collect();
    let header = ["STATUS", "AGE", "NAME", "DIRECTORY"].map(String::from).to_vec();
    let highlight = if focused {
        Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD)
    } else {
        Style::new()
    };
    render_table(frame, area, block, header, None, rows, highlight, &mut app.agents_table);
}

fn agent_row(agent: &Agent) -> Vec<Styled> {
    let color = match agent.status.as_str() {
        "busy" => Color::Green,
        "waiting" => Color::Yellow,
        "idle" => Color::Blue,
        _ => MUTED,
    };
    let status = match &agent.waiting_for {
        Some(reason) => format!("{}: {reason}", agent.status),
        None => agent.status.clone(),
    };
    let minutes = (Local::now().timestamp_millis() - agent.started_at) / 60_000;
    let age = match minutes {
        0..60 => format!("{minutes}m"),
        60..1440 => format!("{}h", minutes / 60),
        _ => format!("{}d", minutes / 1440),
    };
    vec![
        (status, Style::new().fg(color)),
        (age, Style::new().fg(MUTED)),
        (agent.name.clone(), Style::new()),
        (display_path(Some(&agent.cwd)), Style::new().fg(MUTED)),
    ]
}

/// Changes notified so far, latest at the bottom.
fn render_notifications(frame: &mut Frame, area: Rect, app: &mut App) {
    let focused = app.focus == Focus::Notifications;
    let title_style = if focused { Style::new().fg(ACCENT).bold() } else { Style::new().bold() };
    let title = vec![
        Span::styled(" Notifications ", title_style),
        Span::styled(format!("({}) ", app.notified.len()), Style::new().fg(MUTED)),
        Span::styled(" n", Style::new().fg(ACCENT).bold()),
        Span::styled(": hide ", Style::new().fg(MUTED)),
    ];
    let block = pane_block(title, if focused { ACCENT } else { MUTED });
    if app.notified.is_empty() {
        let text = Line::from("No notification yet.").fg(MUTED);
        frame.render_widget(Paragraph::new(text).block(block), area);
        return;
    }
    let rows = app.notified.iter().map(|(at, change)| {
        Row::new(vec![
            Cell::from(at.format("%H:%M:%S").to_string()).fg(MUTED),
            Cell::from(change.text.clone()),
        ])
    });
    let highlight = if focused {
        Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD)
    } else {
        Style::new()
    };
    let table = Table::new(rows, [Constraint::Length(8), Constraint::Fill(1)])
        .column_spacing(2)
        .block(block)
        .row_highlight_style(highlight);
    frame.render_stateful_widget(table, area, &mut app.notifications_table);
}

const SORT_KEYS: [(&str, &str); 3] = [
    ("h/l", "choose column"),
    ("Enter", "sort (again: reverse)"),
    ("Esc", "cancel"),
];

const MENU_KEYS: [(&str, &str); 3] = [("j/k", "move"), ("Enter", "choose"), ("Esc", "back")];

const VIEW_KEYS: [(&str, &str); 3] = [("j/k/Space", "scroll"), ("Enter", "open"), ("Esc", "close")];

const KEYS: [(&str, &str); 16] = [
    ("Tab", "switch"),
    ("j/k", "move"),
    ("Enter", "open"),
    ("v", "issue"),
    ("m", "status"),
    ("s", "sort"),
    ("r", "refresh"),
    ("a", "attach"),
    ("x", "close"),
    ("c", "claude"),
    ("w", "view"),
    ("t", "testing"),
    ("i", "instances"),
    ("n", "notifs"),
    ("l", "calls"),
    ("q", "quit"),
];

/// Key help, replaced by the last message until the next key press.
fn render_footer(frame: &mut Frame, area: Rect, app: &App) {
    let line = match &app.message {
        Some(notice) => {
            let color = match notice.level {
                Level::Info => Color::Green,
                Level::Warning => Color::Yellow,
                Level::Error => Color::Red,
            };
            Line::from(format!(" {}", notice.text)).fg(color)
        }
        None => {
            let menu = app.menu.is_some() || app.status_menu.is_some();
            let (mut spans, keys) = match app.sorting {
                Some(_) => {
                    let label = Span::styled(" Sort by: ", Style::new().fg(ACCENT).bold());
                    (vec![label], &SORT_KEYS[..])
                }
                None if menu => (vec![Span::raw(" ")], &MENU_KEYS[..]),
                None if app.viewing.is_some() => (vec![Span::raw(" ")], &VIEW_KEYS[..]),
                None => (vec![Span::raw(" ")], &KEYS[..]),
            };
            // Keys of the other kind of pane are left out.
            let hidden = |key: &str| match key {
                "v" | "m" => !app.on_issues(),
                "a" => !app.on_mrs() && app.focus != Focus::Agents,
                "x" | "c" => !app.on_mrs(),
                _ => false,
            };
            for (key, action) in keys.iter().filter(|(key, _)| !hidden(key)) {
                spans.push(Span::styled(*key, Style::new().fg(ACCENT).bold()));
                spans.push(Span::styled(format!(": {action}  "), Style::new().fg(MUTED)));
            }
            let main_keys = app.sorting.is_none() && !menu && app.viewing.is_none();
            if let Some(at) = app.last_update.filter(|_| main_keys) {
                spans.push(Span::styled(format!("updated {}", at.format("%H:%M")), Style::new().fg(MUTED)));
            }
            Line::from(spans)
        }
    };
    frame.render_widget(line, area);
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::*;
    use usine::connectors::claude::Conversation;
    use usine::model::Transition;

    use crate::tui::app::{Msg, Notice};
    use crate::tui::app::tests::{agent, issue, mr, session, split_app};

    #[test]
    fn instances_pane_lists_sessions_or_the_error() {
        let mut app = App::new(true, true, "config.toml".into());
        let mut waiting = agent(1, "waiting");
        waiting.waiting_for = Some("permission prompt".into());
        waiting.started_at = Local::now().timestamp_millis() - 125 * 60_000;
        app.on_msg(Msg::Agents(Ok(vec![waiting])));
        let screen = draw(&mut app);
        assert!(screen.contains("Claude instances (1)"), "{screen}");
        assert!(screen.contains("waiting: permission prompt  2h   Task 1  /work/api"), "{screen}");
        app.on_msg(Msg::Agents(Err("cannot run claude".into())));
        assert!(draw(&mut app).contains("cannot run claude"));
        app.on_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
        assert!(!draw(&mut app).contains("Claude instances"));
    }

    fn draw_buffer(app: &mut App) -> Buffer {
        let mut terminal = Terminal::new(TestBackend::new(150, 24)).unwrap();
        terminal.draw(|frame| render(frame, app)).unwrap();
        terminal.backend().buffer().clone()
    }

    /// Style of the first cell of the first occurrence of `text` on screen.
    fn style_of(buffer: &Buffer, text: &str) -> Style {
        let width = buffer.area.width as usize;
        for (y, line) in buffer.content().chunks(width).enumerate() {
            let symbols: Vec<&str> = line.iter().map(|cell| cell.symbol()).collect();
            let row = symbols.concat();
            if let Some(byte) = row.find(text) {
                // Map the byte offset back to a cell index.
                let mut offset = 0;
                for (x, symbol) in symbols.iter().enumerate() {
                    if offset == byte {
                        return buffer[(x as u16, y as u16)].style();
                    }
                    offset += symbol.len();
                }
            }
        }
        panic!("{text:?} not on screen");
    }

    fn draw(app: &mut App) -> String {
        let buffer = draw_buffer(app);
        buffer
            .content()
            .chunks(buffer.area.width as usize)
            .map(|line| line.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn renders_both_panes_with_data() {
        let mut app = App::new(true, true, "config.toml".into());
        app.on_msg(Msg::Jira(Ok(vec![issue("PAY-1"), issue("PAY-2")])));
        let worktree = Some("/srv/api-feat".into());
        app.on_msg(Msg::Gitlab(Ok(vec![MergeRequest { worktree, ..mr(42) }])));

        let screen = draw(&mut app);

        assert!(screen.contains("Jira issues (2)"), "{screen}");
        assert!(screen.contains("R  C  ROLE ^  AUTHOR  MR"), "{screen}");
        assert!(screen.contains("TITLE  WORKTREE"), "{screen}");
        assert!(screen.contains("MR 42  /srv/api-feat"), "{screen}");

        let claude = |finished| Session { name: "c".into(), subject: "group/project!42".into(), finished };
        app.on_msg(Msg::ClaudeSessions(vec![claude(false)]));
        // The C column marks the Claude session.
        let buffer = draw_buffer(&mut app);
        assert_eq!(style_of(&buffer, "*  author  me      group/project!42").fg, Some(Color::Green));
        app.on_msg(Msg::ClaudeSessions(vec![claude(true)]));
        assert_eq!(style_of(&draw_buffer(&mut app), "*  author  me      group/project!42").fg, Some(Color::Blue));
        assert!(screen.contains("GitLab MRs (1)"), "{screen}");
        assert!(screen.contains("KEY    STATUS ^  PRIORITY  UPDATED     SUMMARY"), "{screen}");
        assert!(screen.contains("PAY-2  To Do     -         2026-10-10  Summary of PAY-2"), "{screen}");
        assert!(screen.contains("group/project!42"), "{screen}");
        assert!(screen.contains("q: quit"), "{screen}");
    }

    #[test]
    fn renders_placeholder_states() {
        let mut app = App::new(true, false, "/home/me/.config/usine/config.toml".into());

        let screen = draw(&mut app);
        assert!(screen.contains("Loading..."), "{screen}");
        assert!(
            screen.contains("No [gitlab] section in /home/me/.config/usine/config.toml"),
            "{screen}"
        );

        app.on_msg(Msg::Jira(Err("Jira search failed (401 Unauthorized)".into())));
        let screen = draw(&mut app);
        assert!(screen.contains("Jira search failed (401 Unauthorized)"), "{screen}");
    }

    #[test]
    fn shows_refreshing_in_title() {
        let mut app = App::new(true, true, "config.toml".into());
        app.on_msg(Msg::Jira(Ok(vec![issue("PAY-1")])));
        app.start_refresh();

        let screen = draw(&mut app);
        assert!(screen.contains("Jira issues (1) (refreshing)"), "{screen}");
    }

    #[test]
    fn renders_review_preview_of_selected_mr() {
        let mut app = App::new(false, true, "config.toml".into());
        app.on_msg(Msg::Gitlab(Ok(vec![mr(1), mr(2)])));
        app.on_msg(Msg::Reviews(vec![session(1, false)]));
        let lines: Vec<String> = (1..=40).map(|i| format!("claude line {i}")).collect();
        app.on_msg(Msg::Preview { session: session(1, false).name, text: lines.join("\n") });

        let screen = draw(&mut app);
        assert!(screen.contains("Review group/project!1 [running]"), "{screen}");
        assert!(screen.contains("*     author  me      group/project!1"), "{screen}");
        // The end of the session screen is shown.
        assert!(screen.contains("claude line 40"), "{screen}");
        assert!(!screen.contains("claude line 1 "), "{screen}");
    }

    #[test]
    fn claude_pane_is_next_to_the_review_while_the_mr_has_a_session() {
        let mut app = App::new(false, true, "config.toml".into());
        app.on_msg(Msg::Gitlab(Ok(vec![mr(1), mr(2)])));
        assert!(!draw(&mut app).contains("Claude ["));

        let claude = |finished| Session { name: "usine-claude-1".into(), subject: mr(1).reference, finished };
        app.on_msg(Msg::ClaudeSessions(vec![claude(false)]));
        app.on_msg(Msg::Preview { session: "usine-claude-1".into(), text: "working on it".into() });
        let screen = draw(&mut app);
        assert!(!screen.contains("Review"), "{screen}");
        assert!(screen.contains("Claude [running]  c: attach"), "{screen}");
        assert!(screen.contains("working on it"), "{screen}");

        app.on_msg(Msg::ClaudeSessions(vec![claude(true)]));
        assert!(draw(&mut app).contains("Claude [finished]  c: menu"));

        // Another MR: no session, no Claude pane.
        app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        app.on_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert!(!draw(&mut app).contains("working on it"));
    }

    #[test]
    fn renders_the_viewed_issue_and_stops_scrolling_at_its_end() {
        let mut app = App::new(true, false, "config.toml".into());
        let mut viewed = issue("PAY-1");
        viewed.description = (1..=100).map(|n| format!("line {n}")).collect::<Vec<_>>().join("\n");
        app.viewing = Some((Box::new(viewed), 0));
        let screen = draw(&mut app);
        assert!(screen.contains(" PAY-1 "), "{screen}");
        assert!(screen.contains("Summary of PAY-1"), "{screen}");
        assert!(screen.contains("To Do  priority -  Task"), "{screen}");
        assert!(screen.contains("line 1 "), "{screen}");
        assert!(screen.contains("Esc: close"), "{screen}");

        app.viewing.as_mut().unwrap().1 = u16::MAX;
        let screen = draw(&mut app);
        assert!(screen.contains("line 100") && !screen.contains("line 1 "), "{screen}");
        assert!(app.viewing.as_ref().unwrap().1 < 100);

        app.viewing.as_mut().unwrap().0.description.clear();
        assert!(draw(&mut app).contains("No description."));
    }

    #[test]
    fn renders_review_placeholders() {
        let mut app = App::new(false, true, "config.toml".into());
        app.on_msg(Msg::Gitlab(Ok(vec![mr(1)])));
        let screen = draw(&mut app);
        assert!(!screen.contains("Review"), "{screen}");

        app.starting.push("group/project!1".into());
        let screen = draw(&mut app);
        assert!(screen.contains("~     author  me      group/project!1"), "{screen}");
        assert!(screen.contains("Preparing the worktree"), "{screen}");
    }

    #[test]
    fn colors_statuses_priorities_and_markers() {
        let mut app = App::new(true, true, "config.toml".into());
        // Leaves room for every row.
        app.show_agents = false;
        let mut urgent = issue("PAY-1");
        urgent.priority = Some("High".into());
        let mut done = issue("PAY-2");
        done.status = "Done".into();
        done.status_category = StatusCategory::Done;
        let mut dev_done = issue("PAY-3");
        dev_done.status = "Dev OK".into();
        dev_done.status_category = StatusCategory::InProgress;
        app.status_colors.insert("dev ok".into(), Color::Magenta);
        app.on_msg(Msg::Jira(Ok(vec![urgent, done, dev_done])));
        let mut blocked = mr(2);
        blocked.merge_status = "conflict".into();
        blocked.pipeline = Some("failed".into());
        let mut draft = mr(3);
        draft.draft = true;
        draft.title = "Draft: wip".into();
        draft.role = Role::Reviewer;
        app.on_msg(Msg::Gitlab(Ok(vec![mr(1), blocked, draft])));
        app.on_msg(Msg::Reviews(vec![session(1, false), session(2, true)]));

        let buffer = draw_buffer(&mut app);
        assert_eq!(style_of(&buffer, "To Do").fg, Some(Color::Blue));
        assert_eq!(style_of(&buffer, "Done").fg, Some(Color::Green));
        assert_eq!(style_of(&buffer, "Dev OK").fg, Some(Color::Magenta));
        assert_eq!(style_of(&buffer, "High").fg, Some(Color::Red));
        assert_eq!(style_of(&buffer, "mergeable").fg, Some(Color::Green));
        assert_eq!(style_of(&buffer, "conflict").fg, Some(Color::Red));
        assert_eq!(style_of(&buffer, "failed").fg, Some(Color::Red));
        assert_eq!(style_of(&buffer, "Draft: wip").fg, Some(MUTED));
        assert_eq!(style_of(&buffer, "reviewer").fg, Some(Color::LightBlue));
        assert_eq!(style_of(&buffer, "*     author    me      group/project!1").fg, Some(Color::Green));
        assert_eq!(style_of(&buffer, "*     author    me      group/project!2").fg, Some(Color::Blue));
        assert_eq!(style_of(&buffer, "KEY").fg, Some(Color::Yellow));
        // Focused pane title uses the accent color.
        assert_eq!(style_of(&buffer, "Jira issues").fg, Some(ACCENT));
    }

    #[test]
    fn review_preview_keeps_session_colors() {
        let mut app = App::new(false, true, "config.toml".into());
        app.on_msg(Msg::Gitlab(Ok(vec![mr(1)])));
        app.on_msg(Msg::Reviews(vec![session(1, false)]));
        app.on_msg(Msg::Preview {
            session: session(1, false).name,
            text: "plain line\n\x1b[32mgreen claude output\x1b[0m".into(),
        });

        let buffer = draw_buffer(&mut app);
        assert_eq!(style_of(&buffer, "green claude output").fg, Some(Color::Green));
        assert_eq!(style_of(&buffer, "[running]").fg, Some(Color::Green));
    }

    #[test]
    fn shows_sort_column_and_choice() {
        let mut app = App::new(true, true, "config.toml".into());
        app.on_msg(Msg::Jira(Ok(vec![issue("PAY-1"), issue("PAY-2")])));
        app.on_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
        app.on_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));

        let buffer = draw_buffer(&mut app);
        let screen = draw(&mut app);
        assert!(screen.contains("Sort by: h/l: choose column"), "{screen}");
        assert!(style_of(&buffer, "PRIORITY").add_modifier.contains(Modifier::REVERSED));
        assert!(!style_of(&buffer, "STATUS").add_modifier.contains(Modifier::REVERSED));

        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let screen = draw(&mut app);
        assert!(screen.contains("KEY    STATUS  PRIORITY ^  UPDATED"), "{screen}");
        assert!(screen.contains("s: sort"), "{screen}");
        app.on_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(draw(&mut app).contains("PRIORITY v"));
    }

    #[test]
    fn split_view_shows_issues_next_to_their_mrs() {
        let mut app = split_app();
        let screen = draw(&mut app);
        let line = |text: &str| screen.lines().find(|l| l.contains(text)).unwrap_or_default();

        assert!(screen.contains("Jira issues (3)"), "{screen}");
        assert!(screen.contains("GitLab MRs (4)"), "{screen}");
        assert!(!screen.contains("Other"), "{screen}");
        assert!(screen.contains("w: view"), "{screen}");
        assert!(line("PAY-1 ").contains("author  me      group/project!1 "), "{screen}");
        // Second MR of PAY-1: the issue cells are blank.
        assert!(!line("group/project!3").contains("PAY-"), "{screen}");
        assert!(!line("PAY-2 ").contains("group/project"), "{screen}");
        assert!(line("PAY-3 ").contains("group/project!4"), "{screen}");
        // The MR of no listed issue comes last, without issue.
        let lines: Vec<&str> = screen.lines().collect();
        let last_mr = lines.iter().position(|l| l.contains("group/project!2")).unwrap();
        let pay_3 = lines.iter().position(|l| l.contains("PAY-3 ")).unwrap();
        assert!(last_mr > pay_3, "{screen}");
        assert!(!lines[last_mr].contains("PAY-"), "{screen}");

        // Both sides of the selected row are highlighted, the focused one reversed.
        let buffer = draw_buffer(&mut app);
        assert!(style_of(&buffer, "PAY-1").add_modifier.contains(Modifier::REVERSED));
        let mr_style = style_of(&buffer, "group/project!1");
        assert!(mr_style.add_modifier.contains(Modifier::BOLD));
        assert!(!mr_style.add_modifier.contains(Modifier::REVERSED));
    }

    #[test]
    fn api_calls_pane_is_hidden_until_toggled() {
        use std::time::Duration;
        use usine::api_log::ApiCall;

        let mut app = App::new(false, false, "config.toml".into());
        let call = |url: &str, outcome| ApiCall {
            at: chrono::Local::now(),
            method: "GET".into(),
            url: url.into(),
            outcome,
            duration: Duration::from_millis(42),
        };
        app.api_log.record(call("https://gitlab.com/api/v4/user", Ok(200)));
        app.api_log.record(call("https://gitlab.com/api/v4/merge_requests", Ok(401)));
        app.api_log.record(call("https://example.atlassian.net/rest", Err("timed out".into())));
        assert!(!draw(&mut app).contains("API calls"));

        app.on_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
        let buffer = draw_buffer(&mut app);
        let screen = draw(&mut app);
        assert!(screen.contains("API calls (3)  l: hide"), "{screen}");
        assert!(screen.contains("GET   200    42ms  https://gitlab.com/api/v4/user"), "{screen}");
        assert_eq!(style_of(&buffer, "200").fg, Some(Color::Green));
        assert_eq!(style_of(&buffer, "401").fg, Some(Color::Red));
        assert_eq!(style_of(&buffer, "timed out").fg, Some(Color::Red));
    }

    #[test]
    fn notifications_pane_is_hidden_until_toggled() {
        let mut app = App::new(false, false, "config.toml".into());
        app.on_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        assert!(draw(&mut app).contains("No notification yet."));

        let at = chrono::Local::now();
        let text = "PAY-1: To Do -> In Progress".into();
        app.notified.push((at, usine::workflows::changes::Change { text, url: None }));
        let screen = draw(&mut app);
        assert!(screen.contains("Notifications (1)  n: hide"), "{screen}");
        let line = format!("{}  PAY-1: To Do -> In Progress", at.format("%H:%M:%S"));
        assert!(screen.contains(&line), "{screen}");

        app.on_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE));
        assert!(!draw(&mut app).contains("Notifications"));
    }

    #[test]
    fn c_menu_is_drawn_over_the_panes() {
        let mut app = App::new(true, true, "config.toml".into());
        let worktree = Some("/srv/api-feat".into());
        app.on_msg(Msg::Gitlab(Ok(vec![MergeRequest { worktree, ..mr(42) }])));
        app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        let screen = draw(&mut app);
        assert!(screen.contains(" group/project!42 "), "{screen}");
        assert!(screen.contains("1  New Claude session"), "{screen}");
        assert!(screen.contains("3  Review with Claude"), "{screen}");
        assert!(screen.contains("Enter: choose"), "{screen}");

        let mr = Box::new(app.gitlab.items()[0].clone());
        let updated = chrono::Local::now();
        let conversation = Conversation { id: "a".into(), title: "Fix the retry loop".into(), updated };
        app.show_conversations(mr, vec![conversation]);
        let screen = draw(&mut app);
        assert!(screen.contains("Resume in /srv/api-feat"), "{screen}");
        let line = format!("{}  Fix the retry loop", updated.format("%Y-%m-%d %H:%M"));
        assert!(screen.contains(&line), "{screen}");
    }

    #[test]
    fn status_menu_lists_target_statuses() {
        use usine::model::StatusCategory;

        use crate::tui::app::tests::transition;

        let mut app = App::new(true, true, "config.toml".into());
        app.on_msg(Msg::Jira(Ok(vec![issue("PAY-1")])));
        assert!(draw(&mut app).contains("m: status"));
        let same_name = Transition { name: "done".into(), ..transition("31", "Done", StatusCategory::Done) };
        let result = Ok(vec![transition("21", "In Progress", StatusCategory::InProgress), same_name]);
        app.on_msg(Msg::Transitions { key: "PAY-1".into(), result });
        let buffer = draw_buffer(&mut app);
        let screen = draw(&mut app);
        assert!(screen.contains(" Move PAY-1 to "), "{screen}");
        assert!(screen.contains("In Progress  Go In Progress"), "{screen}");
        assert!(screen.contains("Done         "), "{screen}");
        assert!(!screen.contains("done"), "{screen}");
        assert!(screen.contains("Enter: choose"), "{screen}");
        assert_eq!(style_of(&buffer, "Go In Progress").fg, Some(MUTED));
    }

    #[test]
    fn footer_colors_messages_by_level() {
        let mut app = App::new(false, false, "config.toml".into());
        assert_eq!(style_of(&draw_buffer(&mut app), "Tab").fg, Some(ACCENT));

        app.message = Some(Notice::error("Cannot review: no clone"));
        assert_eq!(style_of(&draw_buffer(&mut app), "Cannot review").fg, Some(Color::Red));
        app.message = Some(Notice::info("Review started"));
        assert_eq!(style_of(&draw_buffer(&mut app), "Review started").fg, Some(Color::Green));
    }
}
