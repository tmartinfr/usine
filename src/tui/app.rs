//! TUI state and key handling, independent from the terminal.

use std::cmp::Ordering;
use std::collections::HashMap;

use chrono::{DateTime, Local};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Color;
use ratatui::widgets::TableState;
use usine::api_log::ApiLog;
use usine::connectors::claude::{Agent, Conversation, Session};
use usine::model::{Issue, MergeRequest, Transition};
use usine::workflows::changes::{
    Change, agent_changes, finished_reviews, issue_changes, mr_changes,
};
use usine::workflows::links::link;

use super::sort::{
    ISSUE_COLUMNS, ISSUE_DEFAULT_SORT, MR_COLUMNS, MR_DEFAULT_SORT, ReviewState, Sort,
    compare_issues, compare_merge_requests,
};

/// Number of notifications kept in the Notifications pane.
const NOTIFICATIONS_KEPT: usize = 500;

/// Something a pane can list and open in a browser.
pub trait Item {
    fn url(&self) -> &str;
}

impl Item for Issue {
    fn url(&self) -> &str {
        &self.url
    }
}

impl Item for MergeRequest {
    fn url(&self) -> &str {
        &self.url
    }
}

/// Entries of the menu `c` opens, in order.
pub const MENU_ENTRIES: [&str; 3] = ["New Claude session", "Resume a conversation", "Review with Claude"];

/// Menu of what to run on an MR: `MENU_ENTRIES`, or the conversations to resume.
pub struct Menu {
    pub mr: Box<MergeRequest>,
    /// None: the main menu.
    pub conversations: Option<Vec<Conversation>>,
    pub table: TableState,
}

impl Menu {
    fn new(mr: Box<MergeRequest>, conversations: Option<Vec<Conversation>>, row: usize) -> Self {
        Self { mr, conversations, table: TableState::default().with_selected(row) }
    }
}

/// Menu of the statuses the issue `key` can move to, opened by `m`.
pub struct StatusMenu {
    pub key: String,
    pub transitions: Vec<Transition>,
    pub table: TableState,
}

pub enum Content<T> {
    /// The connector has no section in the config file.
    NotConfigured,
    /// First fetch not finished yet.
    Pending,
    Loaded(Vec<T>),
    Failed(String),
}

pub struct Pane<T> {
    pub content: Content<T>,
    /// A fetch is in flight (the previous content stays visible).
    pub loading: bool,
    pub table: TableState,
    /// None: the order of the source.
    pub sort: Option<Sort>,
}

impl<T: Item> Pane<T> {
    fn new(configured: bool, sort: Sort) -> Self {
        Self {
            content: if configured { Content::Pending } else { Content::NotConfigured },
            loading: false,
            table: TableState::default(),
            sort: Some(sort),
        }
    }

    pub fn items(&self) -> &[T] {
        match &self.content {
            Content::Loaded(items) => items,
            _ => &[],
        }
    }

    pub fn selected(&self) -> Option<&T> {
        self.items().get(self.table.selected()?)
    }

    fn start_loading(&mut self) {
        if !matches!(self.content, Content::NotConfigured) {
            self.loading = true;
        }
    }

    fn set_result(&mut self, result: Result<Vec<T>, String>) {
        self.loading = false;
        self.content = match result {
            Ok(items) => Content::Loaded(items),
            Err(err) => Content::Failed(err),
        };
        let len = self.items().len();
        let selected = match len {
            0 => None,
            _ => Some(self.table.selected().unwrap_or(0).min(len - 1)),
        };
        self.table.select(selected);
    }

    /// Sorts on `self.sort` with `compare`, keeping the selected item selected.
    fn sort_items(&mut self, compare: impl Fn(&T, &T, usize) -> Ordering) {
        let Some(sort) = self.sort else { return };
        let selected = self.selected().map(|item| item.url().to_string());
        let Content::Loaded(items) = &mut self.content else { return };
        items.sort_by(|a, b| sort.apply(compare(a, b, sort.column)));
        if let Some(url) = selected {
            self.table.select(items.iter().position(|item| item.url() == url));
        }
    }

    fn select(&mut self, target: impl FnOnce(usize, usize) -> isize) {
        let len = self.items().len();
        move_selection(&mut self.table, len, target);
    }
}

/// Rows moved by PageUp / PageDown, as the issue view scrolls.
const PAGE: isize = 10;

/// Moves the selection of a table of `len` rows to `target(current, len)`, within bounds.
fn move_selection(table: &mut TableState, len: usize, target: impl FnOnce(usize, usize) -> isize) {
    if len == 0 {
        return;
    }
    let current = table.selected().unwrap_or(0);
    let index = target(current, len).clamp(0, len as isize - 1);
    table.select(Some(index as usize));
}

/// Moves the selection of a menu of `len` rows on j/k/g/G, the arrows and PageUp/PageDown;
/// false for other keys.
fn move_in_menu(table: &mut TableState, len: usize, code: KeyCode) -> bool {
    let target: fn(usize, usize) -> isize = match code {
        KeyCode::Char('j') | KeyCode::Down => |current, _| current as isize + 1,
        KeyCode::Char('k') | KeyCode::Up => |current, _| current as isize - 1,
        KeyCode::Char('g') | KeyCode::Home => |_, _| 0,
        KeyCode::Char('G') | KeyCode::End => |_, len| len as isize - 1,
        KeyCode::PageDown => |current, _| current as isize + PAGE,
        KeyCode::PageUp => |current, _| current as isize - PAGE,
        _ => return false,
    };
    move_selection(table, len, target);
    true
}

/// Selects `found`, or keeps the current row within the `len` rows.
fn select_or_clamp(table: &mut TableState, found: Option<usize>, len: usize) {
    let index = match len {
        0 => None,
        _ => Some(found.unwrap_or(table.selected().unwrap_or(0)).min(len - 1)),
    };
    table.select(index);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    /// Jira issues above GitLab MRs.
    Stacked,
    /// Jira issues next to their MRs, then the MRs of no listed issue.
    Split,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Jira,
    /// MRs next to the issues (split view only).
    LinkedMrs,
    /// MRs pane (stacked view only).
    Gitlab,
    /// Claude instances pane, when shown.
    Agents,
    /// Notifications pane, when shown.
    Notifications,
}

/// A row of the split view: indexes of an issue and of an MR in the items of
/// their pane.
pub type LinkedRow = (Option<usize>, Option<usize>);

/// URLs of the issue and MR of the selected row of the split view.
type LinkedSelection = Option<(Option<String>, Option<String>)>;

/// State of the Claude session started with `c` on `mr` (never `Starting`).
pub fn claude_state(sessions: &[Session], mr: &MergeRequest) -> ReviewState {
    match sessions.iter().find(|s| s.subject == mr.reference) {
        Some(session) if session.finished => ReviewState::Finished,
        Some(_) => ReviewState::Running,
        None => ReviewState::Absent,
    }
}

/// Review state of `mr`, given the review sessions and the reviews being set up.
pub fn review_state(reviews: &[Session], starting: &[String], mr: &MergeRequest) -> ReviewState {
    if starting.contains(&mr.reference) {
        return ReviewState::Starting;
    }
    match reviews.iter().find(|s| s.subject == mr.reference) {
        Some(review) if review.finished => ReviewState::Finished,
        Some(_) => ReviewState::Running,
        None => ReviewState::Absent,
    }
}

#[derive(Debug, PartialEq)]
pub enum Action {
    None,
    Quit,
    Refresh,
    Open(String),
    StartReview(Box<MergeRequest>),
    /// Attach the terminal to this tmux session.
    Attach(String),
    /// Attach the terminal to the tmux pane this process runs in.
    AttachProcess(u32),
    /// Kill this tmux session.
    CloseReview(String),
    /// Start Claude in the worktree of this MR, resuming this conversation if
    /// any, then attach to it.
    StartClaude(Box<MergeRequest>, Option<String>),
    /// List the conversations to resume in the worktree of this MR.
    ListConversations(Box<MergeRequest>),
    /// List the statuses this Jira issue can move to.
    ListTransitions(String),
    /// Move this Jira issue through this transition.
    Transition(String, Transition),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Warning,
    Error,
}

/// Transient message shown in the footer until the next key press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub level: Level,
    pub text: String,
}

impl Notice {
    pub fn info(text: impl Into<String>) -> Self {
        Self { level: Level::Info, text: text.into() }
    }

    pub fn warning(text: impl Into<String>) -> Self {
        Self { level: Level::Warning, text: text.into() }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self { level: Level::Error, text: text.into() }
    }
}

pub enum Msg {
    Jira(Result<Vec<Issue>, String>),
    Gitlab(Result<Vec<MergeRequest>, String>),
    Reviews(Vec<Session>),
    /// Sessions running Claude in the worktree of an MR.
    ClaudeSessions(Vec<Session>),
    /// Every Claude session running on this machine.
    Agents(Result<Vec<Agent>, String>),
    Preview { session: String, text: String },
    ReviewStarted { mr: String, result: Result<String, String> },
    /// Statuses the issue `key` can move to.
    Transitions { key: String, result: Result<Vec<Transition>, String> },
    /// The issue `key` was moved through `to`, or not.
    Transitioned { key: String, to: Transition, result: Result<(), String> },
    Notice(Notice),
}

pub struct App {
    /// Issues shown: those of `all_issues`, without the Testing ones unless `show_testing`.
    pub jira: Pane<Issue>,
    /// Issues of the last successful Jira fetch.
    pub all_issues: Vec<Issue>,
    pub show_testing: bool,
    pub gitlab: Pane<MergeRequest>,
    pub focus: Focus,
    pub config_path: String,
    /// Colors of Jira statuses by lowercase name, over those of their category.
    pub status_colors: HashMap<String, Color>,
    pub last_update: Option<DateTime<Local>>,
    pub message: Option<Notice>,
    /// Review sessions, running or finished; `subject` is the MR reference.
    pub reviews: Vec<Session>,
    /// MR references whose review is being set up.
    pub starting: Vec<String>,
    /// Sessions running Claude in a worktree; `subject` is the MR reference.
    pub claude_sessions: Vec<Session>,
    /// Every Claude session running on this machine, or why they cannot be listed.
    pub agents: Result<Vec<Agent>, String>,
    pub show_agents: bool,
    /// Selected row and scroll of the Claude instances pane.
    pub agents_table: TableState,
    /// Menu opened by `c`.
    pub menu: Option<Menu>,
    /// Menu opened by `m`.
    pub status_menu: Option<StatusMenu>,
    /// Issue shown by `v`, and how many lines its text is scrolled.
    pub viewing: Option<(Box<Issue>, u16)>,
    /// Last captured screen of the Claude sessions, by session name.
    pub previews: HashMap<String, String>,
    /// Column being chosen to sort the focused pane on.
    pub sorting: Option<usize>,
    /// `q` was pressed, waiting for confirmation.
    pub confirm_quit: bool,
    /// Calls made by the connectors, shown in the API calls pane.
    pub api_log: ApiLog,
    pub show_calls: bool,
    pub view: View,
    /// Split view rows: the issues with their MRs, then the MRs of no listed issue.
    pub linked_rows: Vec<LinkedRow>,
    /// Selected row of `linked_rows`, shared by the issues and the MRs.
    pub linked_table: TableState,
    /// Changes seen since the last refresh, to send as desktop notifications.
    pub notifications: Vec<String>,
    /// Changes already seen, oldest first, shown in the Notifications pane.
    pub notified: Vec<(DateTime<Local>, Change)>,
    pub show_notifications: bool,
    /// Selected row and scroll of the Notifications pane.
    pub notifications_table: TableState,
}

impl App {
    pub fn new(jira_configured: bool, gitlab_configured: bool, config_path: String) -> Self {
        Self {
            jira: Pane::new(jira_configured, ISSUE_DEFAULT_SORT),
            all_issues: Vec::new(),
            show_testing: false,
            gitlab: Pane::new(gitlab_configured, MR_DEFAULT_SORT),
            focus: Focus::Jira,
            config_path,
            status_colors: HashMap::new(),
            last_update: None,
            message: None,
            reviews: Vec::new(),
            starting: Vec::new(),
            claude_sessions: Vec::new(),
            agents: Ok(Vec::new()),
            show_agents: true,
            agents_table: TableState::default(),
            menu: None,
            status_menu: None,
            viewing: None,
            previews: HashMap::new(),
            sorting: None,
            confirm_quit: false,
            api_log: ApiLog::default(),
            show_calls: false,
            view: View::Stacked,
            linked_rows: Vec::new(),
            linked_table: TableState::default(),
            notifications: Vec::new(),
            notified: Vec::new(),
            show_notifications: false,
            notifications_table: TableState::default(),
        }
    }

    pub fn start_refresh(&mut self) {
        self.jira.start_loading();
        self.gitlab.start_loading();
    }

    pub fn agents(&self) -> &[Agent] {
        self.agents.as_deref().unwrap_or_default()
    }

    pub fn review_of(&self, mr_reference: &str) -> Option<&Session> {
        self.reviews.iter().find(|s| s.subject == mr_reference)
    }

    /// Issue and MR of the selected row of the split view.
    pub fn selected_link(&self) -> Option<(Option<&Issue>, Option<&MergeRequest>)> {
        let (issue, mr) = *self.linked_rows.get(self.linked_table.selected()?)?;
        let issue = issue.and_then(|i| self.jira.items().get(i));
        Some((issue, mr.and_then(|m| self.gitlab.items().get(m))))
    }

    /// The focused pane lists issues.
    pub fn on_issues(&self) -> bool {
        self.focus == Focus::Jira
    }

    /// The issue of the focused Jira row, `v` shows it.
    fn selected_issue(&self) -> Option<&Issue> {
        match (self.view, self.focus) {
            (View::Stacked, Focus::Jira) => self.jira.selected(),
            (View::Split, Focus::Jira) => self.selected_link()?.0,
            _ => None,
        }
    }

    /// The MR the review keys and the Review pane act on.
    pub fn selected_mr(&self) -> Option<&MergeRequest> {
        match self.view {
            View::Stacked => self.gitlab.selected(),
            View::Split => self.selected_link()?.1,
        }
    }

    /// Review session of the selected MR.
    pub fn selected_review(&self) -> Option<&Session> {
        self.review_of(&self.selected_mr()?.reference)
    }

    /// Session running Claude in the worktree of the selected MR.
    pub fn selected_claude(&self) -> Option<&Session> {
        let mr = self.selected_mr()?;
        self.claude_sessions.iter().find(|s| s.subject == mr.reference)
    }

    /// Captured screen of `session`, if any.
    pub fn preview_of(&self, session: &str) -> Option<&str> {
        self.previews.get(session).map(String::as_str)
    }

    pub fn on_msg(&mut self, msg: Msg) {
        let selection = self.linked_selection();
        match msg {
            Msg::Jira(result) => {
                if let Ok(new) = &result {
                    // Hidden issues are compared too: their changes are still notified.
                    if matches!(self.jira.content, Content::Loaded(_)) {
                        let changes = issue_changes(&self.all_issues, new);
                        self.notify(changes);
                    }
                    self.last_update = Some(Local::now());
                    self.all_issues = new.clone();
                }
                let result = result.map(|_| self.visible_issues());
                self.jira.set_result(result);
            }
            Msg::Gitlab(result) => {
                if let (Content::Loaded(old), Ok(new)) = (&self.gitlab.content, &result) {
                    let changes = mr_changes(old, new);
                    self.notify(changes);
                }
                if result.is_ok() {
                    self.last_update = Some(Local::now());
                }
                self.gitlab.set_result(result);
            }
            Msg::Reviews(reviews) => {
                let changes = finished_reviews(&self.reviews, &reviews, self.gitlab.items());
                self.notify(changes);
                self.reviews = reviews;
            }
            Msg::ClaudeSessions(sessions) => self.claude_sessions = sessions,
            Msg::Agents(agents) => {
                let new = agents.as_deref().unwrap_or_default();
                let changes = agent_changes(self.agents(), new);
                let selected = self.agents_table.selected().and_then(|i| self.agents().get(i));
                let found =
                    selected.and_then(|s| new.iter().position(|a| a.session_id == s.session_id));
                let len = new.len();
                select_or_clamp(&mut self.agents_table, found, len);
                self.notify(changes);
                self.agents = agents;
            }
            Msg::Preview { session, text } => {
                self.previews.insert(session, text);
            }
            Msg::ReviewStarted { mr, result } => {
                self.starting.retain(|r| *r != mr);
                match result {
                    Ok(name) => {
                        self.message =
                            Some(Notice::info(format!("Review of {mr} started, press a to attach")));
                        if !self.reviews.iter().any(|s| s.name == name) {
                            self.reviews.push(Session { name, subject: mr, finished: false });
                        }
                    }
                    Err(err) => {
                        self.message = Some(Notice::error(format!("Cannot review {mr}: {err}")));
                    }
                }
            }
            Msg::Transitions { key, result } => match result {
                Ok(transitions) if transitions.is_empty() => {
                    self.message = Some(Notice::warning(format!("No status to move {key} to")));
                }
                Ok(transitions) => {
                    let table = TableState::default().with_selected(0);
                    self.status_menu = Some(StatusMenu { key, transitions, table });
                }
                Err(err) => {
                    self.message = Some(Notice::error(format!("Cannot list the statuses of {key}: {err}")));
                }
            },
            Msg::Transitioned { key, to, result } => match result {
                Ok(()) => {
                    self.message = Some(Notice::info(format!("{key} moved to {}", to.status)));
                    // Updated here so that the next refresh does not notify it.
                    if let Some(issue) = self.all_issues.iter_mut().find(|i| i.key == key) {
                        issue.status = to.status;
                        issue.status_category = to.status_category;
                        self.reload_issues();
                    }
                }
                Err(err) => {
                    self.message = Some(Notice::error(format!("Cannot move {key} to {}: {err}", to.status)));
                }
            },
            Msg::Notice(notice) => self.message = Some(notice),
        }
        // New items, or review states for the R column.
        self.sort_panes();
        self.relink(selection);
    }

    /// Issues of `all_issues` to show, in their fetched order.
    fn visible_issues(&self) -> Vec<Issue> {
        let shown = |i: &&Issue| self.show_testing || !i.status.eq_ignore_ascii_case("testing");
        self.all_issues.iter().filter(shown).cloned().collect()
    }

    /// Shows or hides the Testing issues, keeping the selected issue selected.
    fn toggle_testing(&mut self) {
        self.show_testing = !self.show_testing;
        if !matches!(self.jira.content, Content::Loaded(_)) {
            return;
        }
        let selection = self.linked_selection();
        self.reload_issues();
        self.sort_panes();
        self.relink(selection);
    }

    /// Shows the visible issues of `all_issues` unsorted, keeping the selected
    /// issue selected.
    fn reload_issues(&mut self) {
        let url = self.jira.selected().map(|i| i.url.clone());
        let issues = self.visible_issues();
        let found = url.and_then(|url| issues.iter().position(|i| i.url == url));
        let len = issues.len();
        self.jira.content = Content::Loaded(issues);
        select_or_clamp(&mut self.jira.table, found, len);
    }

    fn notify(&mut self, changes: Vec<Change>) {
        let now = Local::now();
        self.notifications.extend(changes.iter().map(|c| c.text.clone()));
        self.notified.extend(changes.into_iter().map(|c| (now, c)));
        let excess = self.notified.len().saturating_sub(NOTIFICATIONS_KEPT);
        self.notified.drain(..excess);
        // Keep the same notification selected, or the first one when it was dropped.
        let selected = self.notifications_table.selected().map(|i| i.saturating_sub(excess));
        let last = self.notified.len().checked_sub(1);
        self.notifications_table.select(selected.or(last));
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Action {
        self.message = None;
        if self.confirm_quit {
            self.confirm_quit = false;
            return match key.code {
                KeyCode::Char('y' | 'q') => Action::Quit,
                _ => Action::None,
            };
        }
        if let Some(column) = self.sorting {
            return self.on_sort_key(key, column);
        }
        if self.menu.is_some() {
            return self.on_menu_key(key);
        }
        if self.status_menu.is_some() {
            return self.on_status_menu_key(key);
        }
        if self.viewing.is_some() {
            return self.on_view_key(key);
        }
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => {
                self.confirm_quit = true;
                self.message = Some(Notice::warning("Quit usine? y: yes, any other key: no"));
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return Action::Quit;
            }
            KeyCode::Char('r') => return Action::Refresh,
            KeyCode::Char('l') => self.show_calls = !self.show_calls,
            KeyCode::Char('t') => self.toggle_testing(),
            KeyCode::Char('n') => {
                self.show_notifications = !self.show_notifications;
                if self.show_notifications {
                    self.focus = Focus::Notifications;
                    self.notifications_table.select(self.notified.len().checked_sub(1));
                } else if self.focus == Focus::Notifications {
                    self.focus = Focus::Jira;
                }
            }
            KeyCode::Char('i') => {
                self.show_agents = !self.show_agents;
                if self.show_agents {
                    self.focus = Focus::Agents;
                } else if self.focus == Focus::Agents {
                    self.focus = Focus::Jira;
                }
            }
            KeyCode::Char('w') => {
                (self.view, self.focus) = match (self.view, self.focus) {
                    (View::Stacked, Focus::Gitlab) => (View::Split, Focus::LinkedMrs),
                    (View::Stacked, focus) => (View::Split, focus),
                    (View::Split, _) => (View::Stacked, Focus::Jira),
                };
            }
            KeyCode::Tab => self.cycle_focus(true),
            KeyCode::BackTab => self.cycle_focus(false),
            KeyCode::Enter | KeyCode::Char('a') if self.focus == Focus::Agents => {
                let agent = self.agents_table.selected().and_then(|i| self.agents().get(i));
                return agent.and_then(|a| a.pid).map_or(Action::None, Action::AttachProcess);
            }
            KeyCode::Enter => {
                let url = match (self.view, self.focus) {
                    (_, Focus::Notifications) => self
                        .notifications_table
                        .selected()
                        .and_then(|i| self.notified.get(i)?.1.url.as_deref()),
                    (View::Stacked, Focus::Jira) => self.jira.selected().map(Item::url),
                    (View::Split, Focus::Jira) => {
                        self.selected_link().and_then(|(issue, _)| issue).map(Item::url)
                    }
                    _ => self.selected_mr().map(Item::url),
                };
                let url = url.map(str::to_string);
                return url.map_or(Action::None, Action::Open);
            }
            KeyCode::Char('j') | KeyCode::Down => self.select(|current, _| current as isize + 1),
            KeyCode::Char('k') | KeyCode::Up => self.select(|current, _| current as isize - 1),
            KeyCode::Char('g') | KeyCode::Home => self.select(|_, _| 0),
            KeyCode::Char('G') | KeyCode::End => self.select(|_, len| len as isize - 1),
            KeyCode::PageDown => self.select(|current, _| current as isize + PAGE),
            KeyCode::PageUp => self.select(|current, _| current as isize - PAGE),
            KeyCode::Char('s') if matches!(self.focus, Focus::Agents | Focus::Notifications) => {}
            KeyCode::Char('s') if self.focus == Focus::LinkedMrs => {
                self.message = Some(Notice::warning(
                    "MRs follow their issue: sort the issues, or the MRs in the stacked view",
                ));
            }
            KeyCode::Char('s') => {
                self.sorting = Some(self.focused_sort().map_or(0, |sort| sort.column));
            }
            KeyCode::Char('v') => match self.selected_issue() {
                Some(issue) => self.viewing = Some((Box::new(issue.clone()), 0)),
                None => self.message = Some(Notice::warning("Select a Jira issue to view it")),
            },
            KeyCode::Char('m') => match self.selected_issue() {
                Some(issue) => return Action::ListTransitions(issue.key.clone()),
                None => self.message = Some(Notice::warning("Select a Jira issue to change its status")),
            },
            // Review keys act on the MR panes.
            KeyCode::Char('c') if self.on_mrs() => {
                let Some(mr) = self.selected_mr().cloned() else { return Action::None };
                let running =
                    self.claude_sessions.iter().find(|s| s.subject == mr.reference && !s.finished);
                if let Some(session) = running {
                    return Action::Attach(session.name.clone());
                }
                self.menu = Some(Menu::new(Box::new(mr), None, 0));
            }
            KeyCode::Char('a') if self.on_mrs() => {
                return match self.selected_review() {
                    Some(review) => Action::Attach(review.name.clone()),
                    None => {
                        self.message =
                            Some(Notice::warning("No review for this MR, press c to start one"));
                        Action::None
                    }
                };
            }
            KeyCode::Char(c @ ('x' | 'X')) if self.on_mrs() => {
                return match self.selected_review() {
                    Some(review) if review.finished || c == 'X' => {
                        Action::CloseReview(review.name.clone())
                    }
                    Some(_) => {
                        self.message =
                            Some(Notice::warning("Review still running: press X to close it anyway"));
                        Action::None
                    }
                    None => Action::None,
                };
            }
            _ => {}
        }
        Action::None
    }

    /// The focused pane lists MRs.
    pub fn on_mrs(&self) -> bool {
        !matches!(self.focus, Focus::Jira | Focus::Agents | Focus::Notifications)
    }

    /// Shows the conversations to resume, or the main menu when there is none.
    pub fn show_conversations(&mut self, mr: Box<MergeRequest>, conversations: Vec<Conversation>) {
        if conversations.is_empty() {
            self.message = Some(Notice::warning("No conversation to resume in this worktree"));
            self.menu = Some(Menu::new(mr, None, 1));
        } else {
            self.menu = Some(Menu::new(mr, Some(conversations), 0));
        }
    }

    /// Keys while an issue is shown: scroll, open it, close it.
    fn on_view_key(&mut self, key: KeyEvent) -> Action {
        let Some((issue, scroll)) = &mut self.viewing else { return Action::None };
        // Rendering stops the scroll at the end of the text.
        match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return Action::Quit;
            }
            KeyCode::Char('j') | KeyCode::Down => *scroll = scroll.saturating_add(1),
            KeyCode::Char('k') | KeyCode::Up => *scroll = scroll.saturating_sub(1),
            KeyCode::Char(' ') | KeyCode::PageDown => *scroll = scroll.saturating_add(10),
            KeyCode::PageUp => *scroll = scroll.saturating_sub(10),
            KeyCode::Char('g') | KeyCode::Home => *scroll = 0,
            KeyCode::Enter => return Action::Open(issue.url.clone()),
            KeyCode::Char('q' | 'v') | KeyCode::Esc => self.viewing = None,
            _ => {}
        }
        Action::None
    }

    /// Keys while the menu is open: Enter (or 1-3 in the main menu) chooses,
    /// Esc goes back.
    fn on_menu_key(&mut self, key: KeyEvent) -> Action {
        let Some(menu) = &mut self.menu else { return Action::None };
        let len = menu.conversations.as_ref().map_or(MENU_ENTRIES.len(), Vec::len);
        if move_in_menu(&mut menu.table, len, key.code) {
            return Action::None;
        }
        let choice = match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return Action::Quit;
            }
            KeyCode::Char(c @ '1'..='3') if menu.conversations.is_none() => c as usize - '1' as usize,
            KeyCode::Enter => menu.table.selected().unwrap_or(0),
            KeyCode::Char('q') | KeyCode::Esc if menu.conversations.is_some() => {
                menu.conversations = None;
                menu.table.select(Some(1));
                return Action::None;
            }
            KeyCode::Char('q') | KeyCode::Esc => {
                self.menu = None;
                return Action::None;
            }
            _ => return Action::None,
        };
        let Some(Menu { mr, conversations, .. }) = self.menu.take() else { return Action::None };
        if let Some(conversations) = conversations {
            return Action::StartClaude(mr, Some(conversations[choice].id.clone()));
        }
        match choice {
            0 | 1 if mr.worktree.is_none() => {
                self.message = Some(Notice::warning("No local worktree for this MR"));
                Action::None
            }
            0 => Action::StartClaude(mr, None),
            1 => Action::ListConversations(mr),
            _ => self.start_review(*mr),
        }
    }

    /// Keys while the status menu is open: Enter moves the issue, Esc closes.
    fn on_status_menu_key(&mut self, key: KeyEvent) -> Action {
        let Some(menu) = &mut self.status_menu else { return Action::None };
        if move_in_menu(&mut menu.table, menu.transitions.len(), key.code) {
            return Action::None;
        }
        match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => Action::Quit,
            KeyCode::Enter => {
                let Some(StatusMenu { key, mut transitions, table }) = self.status_menu.take() else {
                    return Action::None;
                };
                let to = transitions.swap_remove(table.selected().unwrap_or(0));
                Action::Transition(key, to)
            }
            KeyCode::Char('q' | 'm') | KeyCode::Esc => {
                self.status_menu = None;
                Action::None
            }
            _ => Action::None,
        }
    }

    fn start_review(&mut self, mr: MergeRequest) -> Action {
        if self.review_of(&mr.reference).is_some() {
            self.message = Some(Notice::warning("This MR already has a review, press a to attach"));
            return Action::None;
        }
        if self.starting.contains(&mr.reference) {
            self.message = Some(Notice::warning("Review already starting"));
            return Action::None;
        }
        self.starting.push(mr.reference.clone());
        self.resort();
        Action::StartReview(Box::new(mr))
    }

    /// Keys while choosing the sort column: Enter sorts on it, or reverses the
    /// order when the pane is already sorted on it.
    fn on_sort_key(&mut self, key: KeyEvent, column: usize) -> Action {
        let last = match self.focus {
            Focus::Jira => ISSUE_COLUMNS.len() - 1,
            _ => MR_COLUMNS.len() - 1,
        };
        match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return Action::Quit;
            }
            KeyCode::Char('h') | KeyCode::Left => self.sorting = Some(column.saturating_sub(1)),
            KeyCode::Char('l') | KeyCode::Right => self.sorting = Some((column + 1).min(last)),
            KeyCode::Enter => {
                let sort = match self.focus {
                    Focus::Jira => &mut self.jira.sort,
                    _ => &mut self.gitlab.sort,
                };
                let descending = matches!(sort, Some(s) if s.column == column && !s.descending);
                *sort = Some(Sort { column, descending });
                self.sorting = None;
                self.resort();
            }
            KeyCode::Char('s' | 'q') | KeyCode::Esc => self.sorting = None,
            _ => {}
        }
        Action::None
    }

    pub fn focused_sort(&self) -> Option<Sort> {
        match self.focus {
            Focus::Jira => self.jira.sort,
            _ => self.gitlab.sort,
        }
    }

    fn cycle_focus(&mut self, forward: bool) {
        let mut order = match self.view {
            View::Stacked => vec![Focus::Jira, Focus::Gitlab],
            View::Split => vec![Focus::Jira, Focus::LinkedMrs],
        };
        if self.show_agents {
            order.push(Focus::Agents);
        }
        if self.show_notifications {
            order.push(Focus::Notifications);
        }
        let len = order.len();
        let current = order.iter().position(|f| *f == self.focus).unwrap_or(0);
        self.focus = order[if forward { (current + 1) % len } else { (current + len - 1) % len }];
    }

    /// Sorts the panes, keeping the selection of the split view.
    fn resort(&mut self) {
        let selection = self.linked_selection();
        self.sort_panes();
        self.relink(selection);
    }

    fn sort_panes(&mut self) {
        self.jira.sort_items(compare_issues);
        let (reviews, starting, claude) = (&self.reviews, &self.starting, &self.claude_sessions);
        self.gitlab.sort_items(|a, b, column| {
            let review = |mr: &MergeRequest| review_state(reviews, starting, mr);
            compare_merge_requests(a, b, column, review, |mr| claude_state(claude, mr))
        });
    }

    fn linked_selection(&self) -> LinkedSelection {
        let (issue, mr) = self.selected_link()?;
        Some((issue.map(|i| i.url.clone()), mr.map(|m| m.url.clone())))
    }

    /// Recomputes the split view rows from the panes, keeping `selection`
    /// selected when it is still listed, or else its issue.
    fn relink(&mut self, selection: LinkedSelection) {
        let (issues, mrs) = (self.jira.items(), self.gitlab.items());
        let links = link(issues, mrs);
        let others = links.others.into_iter().map(|m| (None, Some(m)));
        self.linked_rows =
            links.rows.into_iter().map(|(i, m)| (Some(i), m)).chain(others).collect();
        let issue_url = |i: Option<usize>| i.map(|i| issues[i].url.as_str());
        let mr_url = |m: Option<usize>| m.map(|m| mrs[m].url.as_str());
        let rows = &self.linked_rows;
        let found = selection.and_then(|(issue, mr)| {
            rows.iter()
                .position(|&(i, m)| issue_url(i) == issue.as_deref() && mr_url(m) == mr.as_deref())
                .or_else(|| rows.iter().position(|&(i, _)| issue_url(i) == issue.as_deref()))
        });
        select_or_clamp(&mut self.linked_table, found, self.linked_rows.len());
    }

    fn select(&mut self, target: impl FnOnce(usize, usize) -> isize) {
        match (self.view, self.focus) {
            (_, Focus::Agents) => {
                let len = self.agents().len();
                move_selection(&mut self.agents_table, len, target)
            }
            (_, Focus::Notifications) => {
                move_selection(&mut self.notifications_table, self.notified.len(), target)
            }
            (View::Stacked, Focus::Jira) => self.jira.select(target),
            (View::Stacked, _) => self.gitlab.select(target),
            (View::Split, _) => {
                move_selection(&mut self.linked_table, self.linked_rows.len(), target)
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use chrono::DateTime;
    use usine::model::{Role, Source, StatusCategory};

    use super::*;

    pub fn issue(key: &str) -> Issue {
        Issue {
            source: Source::Jira,
            key: key.into(),
            title: format!("Summary of {key}"),
            status_category: usine::model::StatusCategory::Todo,
            status: "To Do".into(),
            priority: None,
            project: "PAY".into(),
            kind: "Task".into(),
            description: String::new(),
            updated: DateTime::parse_from_rfc3339("2026-10-10T12:00:00+02:00").unwrap(),
            url: format!("https://example.atlassian.net/browse/{key}"),
        }
    }

    pub fn mr(iid: u32) -> MergeRequest {
        MergeRequest {
            source: Source::Gitlab,
            reference: format!("group/project!{iid}"),
            project: "group/project".into(),
            iid: iid.into(),
            title: format!("MR {iid}"),
            description: String::new(),
            draft: false,
            merge_status: "mergeable".into(),
            pipeline: None,
            role: Role::Author,
            source_branch: "feat".into(),
            target_branch: "main".into(),
            author: "me".into(),
            created: DateTime::parse_from_rfc3339("2026-10-01T12:00:00Z").unwrap(),
            updated: DateTime::parse_from_rfc3339("2026-10-10T12:00:00Z").unwrap(),
            url: format!("https://gitlab.com/group/project/-/merge_requests/{iid}"),
            worktree: None,
        }
    }

    /// An MR whose branch refers to the issue `key`.
    pub fn linked_mr(iid: u32, key: &str) -> MergeRequest {
        MergeRequest { source_branch: format!("{key}-work"), ..mr(iid) }
    }

    /// Split view of PAY-1 (MRs 1 and 3), PAY-2 (no MR), PAY-3 (MR 4); MR 2 is linked to no issue.
    pub fn split_app() -> App {
        let mut app = App::new(true, true, "config.toml".into());
        app.on_msg(Msg::Jira(Ok(vec![issue("PAY-1"), issue("PAY-2"), issue("PAY-3")])));
        app.on_msg(Msg::Gitlab(Ok(vec![
            linked_mr(1, "PAY-1"),
            mr(2),
            linked_mr(3, "PAY-1"),
            linked_mr(4, "PAY-3"),
        ])));
        app.on_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE));
        app
    }

    pub fn session(iid: u32, finished: bool) -> Session {
        Session {
            name: format!("usine-review-group-project-{iid}"),
            subject: format!("group/project!{iid}"),
            finished,
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// Starts a review from the `c` menu.
    fn review(app: &mut App) -> Action {
        app.on_key(key(KeyCode::Char('c')));
        app.on_key(key(KeyCode::Char('3')))
    }

    fn loaded_app() -> App {
        let mut app = App::new(true, true, "config.toml".into());
        app.on_msg(Msg::Jira(Ok(vec![issue("PAY-1"), issue("PAY-2"), issue("PAY-3")])));
        app.on_msg(Msg::Gitlab(Ok(vec![mr(1), mr(2)])));
        app
    }

    #[test]
    fn testing_issues_hidden_until_t() {
        let mut app = App::new(true, true, "config.toml".into());
        let testing = Issue { status: "Testing".into(), ..issue("PAY-2") };
        app.on_msg(Msg::Jira(Ok(vec![issue("PAY-1"), testing.clone(), issue("PAY-3")])));
        let keys = |app: &App| app.jira.items().iter().map(|i| i.key.clone()).collect::<Vec<_>>();
        assert_eq!(keys(&app), ["PAY-1", "PAY-3"]);
        app.on_key(key(KeyCode::Char('j')));
        app.on_key(key(KeyCode::Char('t')));
        assert_eq!(keys(&app).len(), 3);
        assert_eq!(app.jira.selected().unwrap().key, "PAY-3");
        app.on_key(key(KeyCode::Char('t')));
        // A hidden issue leaving Testing is notified and shown.
        let done = Issue { status: "Done".into(), ..testing };
        app.on_msg(Msg::Jira(Ok(vec![issue("PAY-1"), done, issue("PAY-3")])));
        assert_eq!(keys(&app).len(), 3);
        assert_eq!(app.notified.len(), 1);
    }

    pub fn agent(pid: u32, status: &str) -> Agent {
        Agent {
            session_id: format!("session-{pid}"),
            pid: Some(pid),
            cwd: "/work/api".into(),
            name: format!("Task {pid}"),
            status: status.into(),
            ..Agent::default()
        }
    }

    #[test]
    fn instances_pane_attaches_and_keeps_the_selected_session() {
        let mut app = loaded_app();
        app.on_msg(Msg::Agents(Ok(vec![agent(1, "idle"), agent(2, "busy")])));
        // Shown at start; hidden, then shown again and focused.
        app.on_key(key(KeyCode::Char('i')));
        assert!(!app.show_agents);
        app.on_key(key(KeyCode::Char('i')));
        assert_eq!(app.focus, Focus::Agents);
        app.on_key(key(KeyCode::Char('j')));
        assert_eq!(app.on_key(key(KeyCode::Enter)), Action::AttachProcess(2));

        // Session 1 ended, session 2 is done.
        app.on_msg(Msg::Agents(Ok(vec![agent(2, "idle"), agent(3, "busy")])));
        assert_eq!(app.on_key(key(KeyCode::Char('a'))), Action::AttachProcess(2));
        assert_eq!(app.notifications, ["Claude is done: Task 2"]);
        // MR keys do not act on this pane.
        app.on_key(key(KeyCode::Char('c')));
        assert!(app.menu.is_none());

        app.on_msg(Msg::Agents(Err("cannot run claude".into())));
        assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
        app.on_key(key(KeyCode::Char('i')));
        assert_eq!(app.focus, Focus::Jira);
    }

    #[test]
    fn panes_start_pending_or_not_configured() {
        let app = App::new(true, false, "config.toml".into());
        assert!(matches!(app.jira.content, Content::Pending));
        assert!(matches!(app.gitlab.content, Content::NotConfigured));
    }

    #[test]
    fn first_load_selects_first_row() {
        let app = loaded_app();
        assert_eq!(app.jira.table.selected(), Some(0));
        assert_eq!(app.gitlab.table.selected(), Some(0));
        assert!(app.last_update.is_some());
    }

    #[test]
    fn moves_selection_within_bounds() {
        let mut app = loaded_app();
        app.on_key(key(KeyCode::Up));
        assert_eq!(app.jira.table.selected(), Some(0));
        app.on_key(key(KeyCode::Char('j')));
        app.on_key(key(KeyCode::Down));
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.jira.table.selected(), Some(2));
        app.on_key(key(KeyCode::Char('g')));
        assert_eq!(app.jira.table.selected(), Some(0));
        app.on_key(key(KeyCode::Char('G')));
        assert_eq!(app.jira.table.selected(), Some(2));
        app.on_key(key(KeyCode::PageUp));
        assert_eq!(app.jira.table.selected(), Some(0));
        app.on_key(key(KeyCode::PageDown));
        assert_eq!(app.jira.table.selected(), Some(2));
    }

    #[test]
    fn tab_switches_focus_and_moves_only_focused_pane() {
        let mut app = loaded_app();
        assert_eq!(app.on_key(key(KeyCode::Tab)), Action::None);
        assert_eq!(app.focus, Focus::Gitlab);
        app.on_key(key(KeyCode::Char('j')));
        assert_eq!(app.gitlab.table.selected(), Some(1));
        assert_eq!(app.jira.table.selected(), Some(0));
        app.on_key(key(KeyCode::BackTab));
        assert_eq!(app.focus, Focus::Jira);
    }

    #[test]
    fn enter_opens_selected_item_of_focused_pane() {
        let mut app = loaded_app();
        app.on_key(key(KeyCode::Char('j')));
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Action::Open("https://example.atlassian.net/browse/PAY-2".into())
        );
        app.on_key(key(KeyCode::Tab));
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Action::Open("https://gitlab.com/group/project/-/merge_requests/1".into())
        );
    }

    #[test]
    fn enter_on_empty_pane_does_nothing() {
        let mut app = App::new(false, false, "config.toml".into());
        assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
        app.on_key(key(KeyCode::Down));
        assert_eq!(app.jira.table.selected(), None);
    }

    #[test]
    fn quit_and_refresh_keys() {
        let mut app = loaded_app();
        assert_eq!(app.on_key(key(KeyCode::Char('q'))), Action::None);
        assert!(app.message.as_ref().unwrap().text.starts_with("Quit usine?"));
        assert_eq!(app.on_key(key(KeyCode::Char('y'))), Action::Quit);
        app.on_key(key(KeyCode::Esc));
        assert_eq!(app.on_key(key(KeyCode::Char('q'))), Action::Quit);
        assert_eq!(
            app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Action::Quit
        );
        assert_eq!(app.on_key(key(KeyCode::Char('r'))), Action::Refresh);
    }

    #[test]
    fn any_other_key_cancels_quit() {
        let mut app = loaded_app();
        app.on_key(key(KeyCode::Char('q')));
        assert_eq!(app.on_key(key(KeyCode::Char('n'))), Action::None);
        assert!(!app.confirm_quit);
        assert_eq!(app.message, None);
        // The cancelling key is not acted upon.
        app.on_key(key(KeyCode::Char('q')));
        assert_eq!(app.on_key(key(KeyCode::Char('j'))), Action::None);
        assert_eq!(app.jira.table.selected(), Some(0));
        app.on_key(key(KeyCode::Esc));
        assert_eq!(app.on_key(key(KeyCode::Esc)), Action::None);
        assert!(!app.confirm_quit);
    }

    #[test]
    fn refresh_keeps_content_and_clamps_selection() {
        let mut app = loaded_app();
        app.on_key(key(KeyCode::Char('G')));
        app.start_refresh();
        assert!(app.jira.loading);
        assert_eq!(app.jira.items().len(), 3);

        app.on_msg(Msg::Jira(Ok(vec![issue("PAY-1")])));
        assert!(!app.jira.loading);
        assert_eq!(app.jira.table.selected(), Some(0));

        app.on_msg(Msg::Jira(Err("boom".into())));
        assert!(matches!(app.jira.content, Content::Failed(_)));
        assert_eq!(app.jira.table.selected(), None);
    }

    #[test]
    fn refresh_skips_unconfigured_panes() {
        let mut app = App::new(true, false, "config.toml".into());
        app.start_refresh();
        assert!(app.jira.loading);
        assert!(!app.gitlab.loading);
    }

    #[test]
    fn review_keys_only_act_on_gitlab_pane() {
        let mut app = loaded_app();
        assert_eq!(review(&mut app), Action::None);
        assert_eq!(app.on_key(key(KeyCode::Char('a'))), Action::None);
        assert!(app.starting.is_empty());
    }

    #[test]
    fn menu_starts_a_review_once() {
        let mut app = loaded_app();
        app.on_key(key(KeyCode::Tab));
        app.on_key(key(KeyCode::Char('j')));

        assert_eq!(review(&mut app), Action::StartReview(Box::new(mr(2))));
        assert_eq!(app.starting, ["group/project!2"]);
        assert_eq!(review(&mut app), Action::None);
        assert_eq!(app.message.as_ref().map(|m| m.text.as_str()), Some("Review already starting"));

        app.on_msg(Msg::ReviewStarted {
            mr: "group/project!2".into(),
            result: Ok("usine-review-group-project-2".into()),
        });
        assert!(app.starting.is_empty());
        assert_eq!(app.selected_review(), Some(&session(2, false)));
        assert_eq!(review(&mut app), Action::None);
        assert!(app.message.as_ref().map(|m| m.text.as_str()).unwrap().contains("press a to attach"));
    }

    #[test]
    fn failed_start_is_reported() {
        let mut app = loaded_app();
        app.on_key(key(KeyCode::Tab));
        review(&mut app);
        app.on_msg(Msg::ReviewStarted {
            mr: "group/project!1".into(),
            result: Err("no local clone".into()),
        });
        assert!(app.starting.is_empty());
        assert_eq!(app.selected_review(), None);
        assert_eq!(app.message.as_ref().map(|m| m.text.as_str()), Some("Cannot review group/project!1: no local clone"));
    }

    #[test]
    fn v_shows_the_selected_issue() {
        let mut app = loaded_app();
        app.on_key(key(KeyCode::Char('j')));
        app.on_key(key(KeyCode::Char('v')));
        let (viewed, scroll) = app.viewing.as_ref().unwrap();
        assert_eq!((viewed.key.as_str(), *scroll), ("PAY-2", 0));
        app.on_key(key(KeyCode::Char('j')));
        assert_eq!(app.viewing.as_ref().unwrap().1, 1);
        assert_eq!(app.on_key(key(KeyCode::Enter)), Action::Open(issue("PAY-2").url));
        // Keys act on the view until it is closed.
        assert_eq!(app.jira.table.selected(), Some(1));
        app.on_key(key(KeyCode::Esc));
        assert!(app.viewing.is_none() && !app.confirm_quit);

        app.on_key(key(KeyCode::Tab));
        app.on_key(key(KeyCode::Char('v')));
        assert!(app.viewing.is_none() && app.message.is_some());
    }

    pub fn transition(id: &str, status: &str, status_category: StatusCategory) -> Transition {
        Transition { id: id.into(), name: format!("Go {status}"), status: status.into(), status_category }
    }

    #[test]
    fn m_moves_the_selected_issue_to_a_chosen_status() {
        let mut app = loaded_app();
        app.on_key(key(KeyCode::Char('j')));
        assert_eq!(app.on_key(key(KeyCode::Char('m'))), Action::ListTransitions("PAY-2".into()));

        let result = Err("timeout".into());
        app.on_msg(Msg::Transitions { key: "PAY-2".into(), result });
        assert_eq!(app.message.as_ref().unwrap().text, "Cannot list the statuses of PAY-2: timeout");
        app.on_msg(Msg::Transitions { key: "PAY-2".into(), result: Ok(vec![]) });
        assert_eq!(app.message.as_ref().unwrap().text, "No status to move PAY-2 to");
        assert!(app.status_menu.is_none());

        let started = transition("21", "In Progress", StatusCategory::InProgress);
        let testing = transition("31", "Testing", StatusCategory::InProgress);
        let result = Ok(vec![started.clone(), testing.clone()]);
        app.on_msg(Msg::Transitions { key: "PAY-2".into(), result: result.clone() });
        // Keys act on the menu until it is closed.
        app.on_key(key(KeyCode::Char('G')));
        assert_eq!(app.jira.table.selected(), Some(1));
        assert_eq!(app.on_key(key(KeyCode::Esc)), Action::None);
        assert!(app.status_menu.is_none() && !app.confirm_quit);

        app.on_msg(Msg::Transitions { key: "PAY-2".into(), result });
        app.on_key(key(KeyCode::Char('j')));
        app.on_key(key(KeyCode::Char('k')));
        assert_eq!(app.on_key(key(KeyCode::Enter)), Action::Transition("PAY-2".into(), started.clone()));
        assert!(app.status_menu.is_none());

        let result = Err("forbidden".into());
        app.on_msg(Msg::Transitioned { key: "PAY-2".into(), to: started.clone(), result });
        assert_eq!(app.message.as_ref().unwrap().text, "Cannot move PAY-2 to In Progress: forbidden");
        assert_eq!(app.jira.selected().unwrap().status, "To Do");

        // Done: shown at once, sorted, and not notified at the next refresh.
        app.on_msg(Msg::Transitioned { key: "PAY-2".into(), to: started, result: Ok(()) });
        assert_eq!(app.message.as_ref().unwrap().text, "PAY-2 moved to In Progress");
        let moved = app.jira.selected().unwrap();
        assert_eq!((moved.key.as_str(), moved.status.as_str()), ("PAY-2", "In Progress"));
        assert_eq!(app.jira.table.selected(), Some(2));
        let refreshed = Issue {
            status: "In Progress".into(),
            status_category: StatusCategory::InProgress,
            ..issue("PAY-2")
        };
        app.on_msg(Msg::Jira(Ok(vec![issue("PAY-1"), refreshed, issue("PAY-3")])));
        assert!(app.notified.is_empty());

        // Moved to Testing: hidden like the other Testing issues.
        app.on_msg(Msg::Transitioned { key: "PAY-2".into(), to: testing, result: Ok(()) });
        assert_eq!(app.jira.items().len(), 2);

        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.on_key(key(KeyCode::Char('m'))), Action::None);
        assert!(app.message.is_some());
    }

    #[test]
    fn attach_and_close_selected_review() {
        let mut app = loaded_app();
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.on_key(key(KeyCode::Char('a'))), Action::None);
        assert!(app.message.is_some());

        app.on_msg(Msg::Reviews(vec![session(1, false)]));
        let name = session(1, false).name;
        assert_eq!(app.on_key(key(KeyCode::Char('a'))), Action::Attach(name.clone()));
        // A running review needs X to be closed.
        assert_eq!(app.on_key(key(KeyCode::Char('x'))), Action::None);
        assert_eq!(app.on_key(key(KeyCode::Char('X'))), Action::CloseReview(name.clone()));

        app.on_msg(Msg::Reviews(vec![session(1, true)]));
        assert_eq!(app.on_key(key(KeyCode::Char('x'))), Action::CloseReview(name));
    }

    #[test]
    fn s_chooses_the_sort_column_of_the_focused_pane() {
        let mut app = loaded_app();
        app.on_key(key(KeyCode::Char('j')));
        assert_eq!(app.jira.selected().map(|i| i.key.as_str()), Some("PAY-2"));

        // Starts on the current sort column.
        app.on_key(key(KeyCode::Char('s')));
        assert_eq!(app.sorting, Some(1));
        // Navigation keys move the column, not the row.
        app.on_key(key(KeyCode::Left));
        app.on_key(key(KeyCode::Left));
        assert_eq!(app.sorting, Some(0));
        app.on_key(key(KeyCode::Char('l')));
        app.on_key(key(KeyCode::Char('l')));
        app.on_key(key(KeyCode::Char('h')));
        assert_eq!(app.on_key(key(KeyCode::Char('j'))), Action::None);
        assert_eq!(app.sorting, Some(1));
        assert_eq!(app.jira.table.selected(), Some(1));

        app.on_key(key(KeyCode::Char('h')));
        assert_eq!(app.on_key(key(KeyCode::Enter)), Action::None);
        assert_eq!(app.sorting, None);
        assert_eq!(app.jira.sort, Some(Sort { column: 0, descending: false }));
        assert_eq!(app.gitlab.sort, Some(MR_DEFAULT_SORT));

        // Same column again: reversed, and the selected issue stays selected.
        app.on_key(key(KeyCode::Char('s')));
        assert_eq!(app.sorting, Some(0));
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.jira.sort, Some(Sort { column: 0, descending: true }));
        let keys: Vec<&str> = app.jira.items().iter().map(|i| i.key.as_str()).collect();
        assert_eq!(keys, ["PAY-3", "PAY-2", "PAY-1"]);
        assert_eq!(app.jira.selected().map(|i| i.key.as_str()), Some("PAY-2"));
    }

    #[test]
    fn panes_are_sorted_by_status_and_role_by_default() {
        let mut app = App::new(true, true, "config.toml".into());
        let with_status = |key: &str, category: StatusCategory| Issue {
            status_category: category,
            ..issue(key)
        };
        app.on_msg(Msg::Jira(Ok(vec![
            with_status("PAY-1", StatusCategory::Done),
            with_status("PAY-2", StatusCategory::Todo),
            with_status("PAY-3", StatusCategory::InProgress),
            with_status("PAY-4", StatusCategory::Todo),
        ])));
        let keys: Vec<&str> = app.jira.items().iter().map(|i| i.key.as_str()).collect();
        // Same status: the source order is kept.
        assert_eq!(keys, ["PAY-2", "PAY-4", "PAY-3", "PAY-1"]);

        let reviewer = |iid| MergeRequest { role: Role::Reviewer, ..mr(iid) };
        app.on_msg(Msg::Gitlab(Ok(vec![reviewer(1), mr(2), reviewer(3), mr(4)])));
        let iids: Vec<u64> = app.gitlab.items().iter().map(|m| m.iid).collect();
        assert_eq!(iids, [2, 4, 1, 3]);
    }

    #[test]
    fn l_toggles_the_api_calls_pane() {
        let mut app = loaded_app();
        assert!(!app.show_calls);
        assert_eq!(app.on_key(key(KeyCode::Char('l'))), Action::None);
        assert!(app.show_calls);
        app.on_key(key(KeyCode::Char('l')));
        assert!(!app.show_calls);
    }

    #[test]
    fn escape_cancels_sort_without_quitting() {
        let mut app = loaded_app();
        app.on_key(key(KeyCode::Char('s')));
        app.on_key(key(KeyCode::Char('l')));
        assert_eq!(app.on_key(key(KeyCode::Esc)), Action::None);
        assert_eq!(app.sorting, None);
        assert_eq!(app.jira.sort, Some(ISSUE_DEFAULT_SORT));
    }

    #[test]
    fn sort_is_kept_across_refreshes_and_review_changes() {
        let mut app = loaded_app();
        app.on_key(key(KeyCode::Tab));
        app.on_key(key(KeyCode::Char('s')));
        app.on_key(key(KeyCode::Char('h')));
        app.on_key(key(KeyCode::Char('h')));
        app.on_key(key(KeyCode::Enter));
        assert_eq!(app.gitlab.sort, Some(Sort { column: 0, descending: false }));

        app.on_msg(Msg::Gitlab(Ok(vec![mr(1), mr(2), mr(3)])));
        app.on_msg(Msg::Reviews(vec![session(3, false)]));
        let iids = |app: &App| app.gitlab.items().iter().map(|m| m.iid).collect::<Vec<_>>();
        assert_eq!(iids(&app), [3, 1, 2]);

        app.on_msg(Msg::Reviews(vec![session(3, true), session(2, false)]));
        assert_eq!(iids(&app), [2, 3, 1]);
    }

    #[test]
    fn w_toggles_the_split_view_and_tab_cycles_its_panes() {
        let mut app = split_app();
        assert_eq!(app.view, View::Split);
        // The MR of no listed issue comes last.
        assert_eq!(
            app.linked_rows,
            [(Some(0), Some(0)), (Some(0), Some(2)), (Some(1), None), (Some(2), Some(3)), (None, Some(1))]
        );

        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.focus, Focus::LinkedMrs);
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.focus, Focus::Agents);
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.focus, Focus::Jira);
        app.on_key(key(KeyCode::BackTab));
        assert_eq!(app.focus, Focus::Agents);
        app.on_key(key(KeyCode::Tab));

        // w toggles the split and stacked views; each has its own MRs pane.
        let w = |app: &mut App| {
            app.on_key(key(KeyCode::Char('w')));
            (app.view, app.focus)
        };
        assert_eq!(w(&mut app), (View::Stacked, Focus::Jira));
        app.on_key(key(KeyCode::Tab));
        assert_eq!(w(&mut app), (View::Split, Focus::LinkedMrs));
    }

    #[test]
    fn c_attaches_to_running_claude_or_opens_the_menu() {
        let mut app = loaded_app();
        assert_eq!(app.on_key(key(KeyCode::Char('c'))), Action::None);
        assert!(app.menu.is_none());
        app.on_key(key(KeyCode::Tab));

        // No worktree: only the review can start.
        app.on_key(key(KeyCode::Char('c')));
        assert_eq!(app.on_key(key(KeyCode::Char('1'))), Action::None);
        assert_eq!(app.message.as_ref().unwrap().text, "No local worktree for this MR");
        assert!(app.menu.is_none());

        let with_worktree = MergeRequest { worktree: Some("/srv/api".into()), ..mr(1) };
        app.on_msg(Msg::Gitlab(Ok(vec![with_worktree.clone(), mr(2)])));
        let boxed = || Box::new(with_worktree.clone());
        app.on_key(key(KeyCode::Char('c')));
        assert_eq!(app.on_key(key(KeyCode::Enter)), Action::StartClaude(boxed(), None));
        app.on_key(key(KeyCode::Char('c')));
        app.on_key(key(KeyCode::Char('j')));
        assert_eq!(app.on_key(key(KeyCode::Enter)), Action::ListConversations(boxed()));

        // Back to the main menu when there is nothing to resume.
        app.show_conversations(boxed(), Vec::new());
        assert_eq!(app.message.as_ref().unwrap().text, "No conversation to resume in this worktree");
        assert_eq!(app.menu.as_ref().unwrap().table.selected(), Some(1));

        let conversation = |id: &str| Conversation {
            id: id.into(),
            title: format!("about {id}"),
            updated: Local::now(),
        };
        app.show_conversations(boxed(), vec![conversation("a"), conversation("b")]);
        app.on_key(key(KeyCode::Char('G')));
        assert_eq!(app.on_key(key(KeyCode::Enter)), Action::StartClaude(boxed(), Some("b".into())));

        // Esc goes back from the conversations, then closes the menu.
        app.show_conversations(boxed(), vec![conversation("a")]);
        app.on_key(key(KeyCode::Esc));
        assert!(app.menu.as_ref().unwrap().conversations.is_none());
        app.on_key(key(KeyCode::Esc));
        assert!(app.menu.is_none());
        assert!(!app.confirm_quit);

        let claude = |finished| Session { name: "usine-claude-x".into(), subject: mr(1).reference, finished };
        app.on_msg(Msg::ClaudeSessions(vec![claude(true)]));
        app.on_key(key(KeyCode::Char('c')));
        assert!(app.menu.take().is_some());
        app.on_msg(Msg::ClaudeSessions(vec![claude(false)]));
        assert_eq!(app.on_key(key(KeyCode::Char('c'))), Action::Attach("usine-claude-x".into()));
    }

    #[test]
    fn split_rows_are_shared_and_enter_opens_the_focused_side() {
        let mut app = split_app();
        app.on_key(key(KeyCode::Char('j')));
        assert_eq!(app.linked_table.selected(), Some(1));
        let open = |app: &mut App| app.on_key(key(KeyCode::Enter));
        assert_eq!(open(&mut app), Action::Open(issue("PAY-1").url));

        app.on_key(key(KeyCode::Tab));
        assert_eq!(open(&mut app), Action::Open(mr(3).url));
        assert_eq!(app.selected_mr().map(|m| m.iid), Some(3));
        // An issue without MR has nothing to open on the right.
        app.on_key(key(KeyCode::Char('j')));
        assert_eq!(open(&mut app), Action::None);
        assert_eq!(app.selected_mr(), None);

        // An MR of no listed issue has nothing to open on the left.
        app.on_key(key(KeyCode::Char('G')));
        assert_eq!(open(&mut app), Action::Open(mr(2).url));
        app.on_key(key(KeyCode::Tab));
        assert_eq!(open(&mut app), Action::None);
        assert_eq!(app.selected_mr().map(|m| m.iid), Some(2));
    }

    #[test]
    fn review_keys_act_on_the_linked_mrs() {
        let mut app = split_app();
        assert_eq!(review(&mut app), Action::None);

        app.on_key(key(KeyCode::Tab));
        let action = review(&mut app);
        assert_eq!(action, Action::StartReview(Box::new(linked_mr(1, "PAY-1"))));

        app.on_key(key(KeyCode::Char('s')));
        assert_eq!(app.sorting, None);
        assert!(app.message.as_ref().unwrap().text.contains("MRs follow their issue"));
    }

    #[test]
    fn split_selection_is_kept_across_refreshes() {
        let mut app = split_app();
        for _ in 0..3 {
            app.on_key(key(KeyCode::Char('j')));
        }
        let selected_key = |app: &App| app.selected_link().and_then(|(i, _)| i).map(|i| i.key.clone());
        assert_eq!(selected_key(&app).as_deref(), Some("PAY-3"));

        let issues = vec![issue("PAY-9"), issue("PAY-1"), issue("PAY-2"), issue("PAY-3")];
        app.on_msg(Msg::Jira(Ok(issues)));
        assert_eq!(app.linked_table.selected(), Some(4));
        assert_eq!(selected_key(&app).as_deref(), Some("PAY-3"));

        // PAY-3 is gone: its MR joins the MRs of no listed issue.
        app.on_msg(Msg::Jira(Ok(vec![issue("PAY-1")])));
        assert_eq!(app.linked_rows.len(), 4);
        assert_eq!(app.linked_table.selected(), Some(3));
    }

    #[test]
    fn changes_are_notified_after_the_first_load() {
        let mut app = loaded_app();
        app.on_msg(Msg::Reviews(vec![session(1, false)]));
        assert!(app.notifications.is_empty());

        app.on_msg(Msg::Jira(Err("timeout".into())));
        app.on_msg(Msg::Jira(Ok(vec![issue("PAY-1")])));
        app.on_msg(Msg::Gitlab(Ok(vec![mr(1)])));
        app.on_msg(Msg::Reviews(vec![session(1, true)]));

        // Jira failed in between: nothing to compare with.
        let expected = ["group/project!2 is no longer listed", "Review of group/project!1 finished"];
        assert_eq!(app.notifications, expected);
        let notified: Vec<&str> = app.notified.iter().map(|(_, c)| c.text.as_str()).collect();
        assert_eq!(notified, expected);

        app.notifications.clear();
        for _ in 0..NOTIFICATIONS_KEPT {
            app.on_msg(Msg::Reviews(vec![session(1, false)]));
            app.on_msg(Msg::Reviews(vec![session(1, true)]));
        }
        assert_eq!(app.notified.len(), NOTIFICATIONS_KEPT);
        assert_eq!(app.notified[0].1.text, "Review of group/project!1 finished");
    }

    #[test]
    fn notifications_pane_is_browsable_and_opens_items() {
        let mut app = loaded_app();
        app.on_msg(Msg::Jira(Ok(vec![issue("PAY-1"), issue("PAY-2")])));
        app.on_msg(Msg::Gitlab(Ok(vec![mr(1)])));

        app.on_key(key(KeyCode::Char('n')));
        assert_eq!(app.focus, Focus::Notifications);
        // The latest notification is selected.
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Action::Open("https://gitlab.com/group/project/-/merge_requests/2".into())
        );
        app.on_key(key(KeyCode::Char('k')));
        assert_eq!(
            app.on_key(key(KeyCode::Enter)),
            Action::Open("https://example.atlassian.net/browse/PAY-3".into())
        );
        // Review keys do not act on the MRs from there.
        assert_eq!(review(&mut app), Action::None);
        assert!(app.starting.is_empty());
        app.on_key(key(KeyCode::Tab));
        assert_eq!(app.focus, Focus::Jira);
        app.on_key(key(KeyCode::BackTab));
        app.on_key(key(KeyCode::Char('n')));
        assert_eq!(app.focus, Focus::Jira);
    }

    #[test]
    fn preview_is_matched_by_session() {
        let mut app = loaded_app();
        app.on_msg(Msg::Preview { session: "a".into(), text: "screen".into() });
        assert_eq!(app.preview_of("a"), Some("screen"));
        assert_eq!(app.preview_of("b"), None);
    }
}
