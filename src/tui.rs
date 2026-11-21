//! Interactive list of appointments: pick one, type a summary, press Enter to submit.
//!
//! All network calls run on a background worker (see `worker`), so the UI never freezes.
//! Submitting is optimistic: the row moves to Done immediately, and moves back to TODO
//! (with the summary saved) if EAB rejects it.

use crate::client::{Eab, config_dir};
use crate::display;
use crate::form::SummaryForm;
use crate::grid::Appointment;
use crate::worker::{self, Job, Reply};
use anyhow::{Context, Result};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Clear, List, ListState, Paragraph, Row, Table, TableState, Tabs, Wrap,
};
use ratatui::{DefaultTerminal, Frame};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender};
use std::time::Duration;

/// Used when no `defaults.txt` is found.
const BUILT_IN_DEFAULTS: &str = include_str!("../defaults.txt");

const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

fn parse_defaults(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect()
}

/// `EAB_DEFAULTS_FILE`, else `defaults.txt` in the working directory, else in the config directory.
fn defaults_file() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("EAB_DEFAULTS_FILE") {
        return Some(path.into());
    }
    [
        Some(PathBuf::from("defaults.txt")),
        config_dir().map(|d| d.join("defaults.txt")),
    ]
    .into_iter()
    .flatten()
    .find(|p| p.is_file())
}

/// Canned summaries for the `d` key, one per line. Re-read on every use so edits apply immediately.
fn load_defaults() -> Result<Vec<String>> {
    let (text, source) = match defaults_file() {
        Some(path) => (
            std::fs::read_to_string(&path)
                .with_context(|| format!("can't read {}", path.display()))?,
            path.display().to_string(),
        ),
        None => (
            BUILT_IN_DEFAULTS.to_string(),
            "the built-in defaults".into(),
        ),
    };
    let defaults = parse_defaults(&text);
    anyhow::ensure!(!defaults.is_empty(), "{source} has no summaries in it");
    Ok(defaults)
}

pub fn run(eab: Eab) -> Result<()> {
    let (jobs, replies) = worker::spawn(eab);
    let mut terminal = ratatui::init();
    let result = App::new(jobs, replies).run(&mut terminal);
    ratatui::restore();
    result
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Todo = 0,
    Done = 1,
}

impl Tab {
    fn other(self) -> Self {
        match self {
            Tab::Todo => Tab::Done,
            Tab::Done => Tab::Todo,
        }
    }
}

/// The editor's copy of the summary form, fetched in the background while you type.
enum FormState {
    Loading,
    Ready(SummaryForm),
    /// e.g. a date/time mismatch or an unsupported appointment: submitting is blocked.
    Failed(String),
}

enum Mode {
    List,
    /// Writing a summary for the appointment with this key.
    Edit {
        key: String,
        form: FormState,
        text: String,
    },
    /// Choosing a canned summary from `defaults.txt`.
    Pick {
        key: String,
        choices: Vec<String>,
        list: ListState,
    },
    /// Typing a name filter (started with `/`). The filter itself lives in `App::filter`.
    Filter,
    /// Read-only details of a filed appointment (Enter on the Done tab).
    Details {
        key: String,
    },
}

struct App {
    jobs: Sender<Job>,
    replies: Receiver<Reply>,
    appts: Vec<Appointment>,
    tab: Tab,
    /// One cursor per tab, indexed by `Tab as usize`.
    tables: [TableState; 2],
    mode: Mode,
    /// Case-insensitive name filter applied to both tabs; empty means show everything.
    filter: String,
    status: String,
    status_is_error: bool,
    loading: bool,
    /// Keys of appointments whose summary was sent but not yet confirmed. Shown on Done.
    pending: HashSet<String>,
    /// Summaries whose submission failed, restored when that appointment's editor is reopened.
    drafts: HashMap<String, String>,
    /// Quit was requested while submissions were in flight; quit once they finish.
    quit_when_idle: bool,
    quit: bool,
    tick: usize,
}

impl App {
    fn new(jobs: Sender<Job>, replies: Receiver<Reply>) -> Self {
        Self {
            jobs,
            replies,
            appts: Vec::new(),
            tab: Tab::Todo,
            tables: [TableState::default(), TableState::default()],
            mode: Mode::List,
            filter: String::new(),
            status: String::new(),
            status_is_error: false,
            loading: false,
            pending: HashSet::new(),
            drafts: HashMap::new(),
            quit_when_idle: false,
            quit: false,
            tick: 0,
        }
    }

    fn run(mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        self.reload();
        while !self.quit {
            while let Ok(reply) = self.replies.try_recv() {
                self.on_reply(reply);
            }
            if self.quit {
                break;
            }
            terminal.draw(|f| self.draw(f))?;
            if event::poll(Duration::from_millis(100))?
                && let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
            {
                self.on_key(key);
            }
            self.tick = self.tick.wrapping_add(1);
        }
        Ok(())
    }

    fn info(&mut self, msg: impl Into<String>) {
        self.status = msg.into();
        self.status_is_error = false;
    }

    fn error(&mut self, msg: impl Into<String>) {
        self.status = msg.into();
        self.status_is_error = true;
    }

    fn send(&mut self, job: Job) {
        if self.jobs.send(job).is_err() {
            self.error("The background worker stopped; restart the app");
        }
    }

    fn find(&self, key: &str) -> Option<usize> {
        self.appts.iter().position(|a| a.key() == key)
    }

    fn name_of(&self, key: &str) -> String {
        self.find(key)
            .map(|i| display::name(&self.appts[i].student_name))
            .unwrap_or_else(|| "appointment".into())
    }

    /// Indices into `appts` shown on a tab, in display order.
    fn visible(&self, tab: Tab) -> Vec<usize> {
        let needle = self.filter.trim().to_lowercase();
        (0..self.appts.len())
            .filter(|&i| self.appts[i].report_filed == (tab == Tab::Done))
            .filter(|&i| {
                let a = &self.appts[i];
                needle.is_empty()
                    || display::name(&a.student_name)
                        .to_lowercase()
                        .contains(&needle)
                    || a.student_name.to_lowercase().contains(&needle)
            })
            .collect()
    }

    /// Change the filter and put both cursors back on the first match.
    fn set_filter(&mut self, filter: String) {
        self.filter = filter;
        for state in &mut self.tables {
            state.select(Some(0));
        }
        self.clamp_selection();
    }

    fn table(&mut self) -> &mut TableState {
        &mut self.tables[self.tab as usize]
    }

    /// Keep each tab's cursor on a real row (or none if the tab is empty).
    fn clamp_selection(&mut self) {
        for tab in [Tab::Todo, Tab::Done] {
            let len = self.visible(tab).len();
            let state = &mut self.tables[tab as usize];
            state.select(match len {
                0 => None,
                _ => Some(state.selected().unwrap_or(0).min(len - 1)),
            });
        }
    }

    /// Index into `appts` of the highlighted row on the current tab.
    fn selected(&self) -> Option<usize> {
        let visible = self.visible(self.tab);
        let row = self.tables[self.tab as usize].selected()?;
        visible.get(row.min(visible.len().checked_sub(1)?)).copied()
    }

    fn reload(&mut self) {
        if self.loading {
            return;
        }
        self.loading = true;
        self.info("Loading appointments…");
        self.send(Job::Load);
    }

    fn request_quit(&mut self) {
        if self.pending.is_empty() || self.quit_when_idle {
            self.quit = true;
        } else {
            self.quit_when_idle = true;
            let n = self.pending.len();
            self.info(format!(
                "Finishing {n} submission{}, then quitting… (Ctrl-C to quit now)",
                if n == 1 { "" } else { "s" }
            ));
        }
    }

    fn on_reply(&mut self, reply: Reply) {
        match reply {
            Reply::Page { first, rows, total } => {
                if first {
                    self.appts.clear();
                }
                for mut a in rows {
                    if self.pending.contains(&a.key()) {
                        a.report_filed = true;
                    }
                    if self.find(&a.key()).is_none() {
                        self.appts.push(a);
                    }
                }
                display::sort(&mut self.appts);
                self.clamp_selection();
                let todo = self.appts.iter().filter(|a| !a.report_filed).count();
                let of = total.map_or(String::new(), |t| format!(" of {t}"));
                self.info(format!(
                    "Loading… {}{of} loaded, {todo} need a summary so far",
                    self.appts.len()
                ));
            }
            Reply::LoadDone(result) => {
                self.loading = false;
                let open = match &self.mode {
                    Mode::Edit { key, .. } | Mode::Pick { key, .. } | Mode::Details { key } => {
                        Some(key.clone())
                    }
                    _ => None,
                };
                if let Some(key) = open
                    && self.find(&key).is_none()
                {
                    self.mode = Mode::List;
                }
                match result {
                    Ok(()) => {
                        let todo = self.appts.iter().filter(|a| !a.report_filed).count();
                        self.info(format!(
                            "{todo} of {} appointments need a summary",
                            self.appts.len()
                        ));
                    }
                    Err(e) => self.error(format!("Loading stopped partway: {e:#}")),
                }
            }
            Reply::Prepared { key, result } => {
                if let Mode::Edit {
                    key: open, form, ..
                } = &mut self.mode
                    && *open == key
                {
                    *form = match result {
                        Ok(f) => FormState::Ready(f),
                        Err(e) => FormState::Failed(format!("{e:#}")),
                    };
                }
            }
            Reply::Notice(msg) => self.info(msg),
            Reply::Submitted { key, text, result } => {
                self.pending.remove(&key);
                let name = self.name_of(&key);
                match result {
                    Ok(msg) => {
                        let left = self.appts.iter().filter(|a| !a.report_filed).count();
                        if !self.quit_when_idle {
                            self.info(format!("✓ {msg}: {name}. {left} left to do."));
                        }
                        if self.quit_when_idle && self.pending.is_empty() {
                            self.quit = true;
                        }
                    }
                    Err(e) => {
                        if let Some(i) = self.find(&key) {
                            self.appts[i].report_filed = false;
                        }
                        self.drafts.insert(key, text);
                        display::sort(&mut self.appts);
                        self.clamp_selection();
                        self.quit_when_idle = false;
                        self.error(format!(
                            "Not submitted for {name}: {e:#}. It's back in TODO with your summary saved."
                        ));
                    }
                }
            }
        }
    }

    fn on_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.request_quit();
            return;
        }
        match &mut self.mode {
            Mode::List => match key.code {
                KeyCode::Esc if !self.filter.is_empty() => {
                    self.set_filter(String::new());
                    self.info("Filter cleared");
                }
                KeyCode::Char('q') | KeyCode::Esc => self.request_quit(),
                KeyCode::Char('/') => {
                    self.mode = Mode::Filter;
                    self.info("Type part of a name, Enter to keep the filter, Esc to clear it");
                }
                KeyCode::Tab | KeyCode::BackTab => self.tab = self.tab.other(),
                KeyCode::Down | KeyCode::Char('j') => self.table().select_next(),
                KeyCode::Up | KeyCode::Char('k') => self.table().select_previous(),
                KeyCode::Home | KeyCode::Char('g') => self.table().select_first(),
                KeyCode::End | KeyCode::Char('G') => self.table().select_last(),
                KeyCode::Char('r') => self.reload(),
                KeyCode::Enter if self.tab == Tab::Done => self.open_details(),
                KeyCode::Enter => self.open_selected(),
                KeyCode::Char('d') if self.tab == Tab::Todo => self.open_defaults(),
                _ => {}
            },
            Mode::Details { .. } => match key.code {
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => self.mode = Mode::List,
                _ => {}
            },
            Mode::Filter => match key.code {
                KeyCode::Esc => {
                    self.set_filter(String::new());
                    self.mode = Mode::List;
                    self.info("Filter cleared");
                }
                KeyCode::Enter => {
                    self.mode = Mode::List;
                    let n = self.visible(self.tab).len();
                    self.info(format!(
                        "{n} match{} on this page; Esc clears the filter",
                        if n == 1 { "" } else { "es" }
                    ));
                }
                KeyCode::Down => self.table().select_next(),
                KeyCode::Up => self.table().select_previous(),
                KeyCode::Tab | KeyCode::BackTab => self.tab = self.tab.other(),
                KeyCode::Backspace => {
                    let mut f = self.filter.clone();
                    f.pop();
                    self.set_filter(f);
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.set_filter(String::new())
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    let f = format!("{}{c}", self.filter);
                    self.set_filter(f);
                }
                _ => {}
            },
            Mode::Pick { list, .. } => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.mode = Mode::List;
                    self.info("Cancelled, nothing submitted");
                }
                KeyCode::Down | KeyCode::Char('j') => list.select_next(),
                KeyCode::Up | KeyCode::Char('k') => list.select_previous(),
                KeyCode::Enter => self.submit_default(),
                _ => {}
            },
            Mode::Edit {
                key: appt_key,
                text,
                ..
            } => match key.code {
                KeyCode::Esc => {
                    if !text.trim().is_empty() {
                        self.drafts.insert(appt_key.clone(), text.clone());
                    }
                    self.mode = Mode::List;
                    self.info("Cancelled, nothing submitted");
                }
                KeyCode::Enter => self.submit_edit(),
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => text.clear(),
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => text.push(c),
                _ => {}
            },
        }
    }

    /// The highlighted appointment's key, if it still needs a summary.
    fn selected_todo(&mut self) -> Option<String> {
        let idx = self.selected()?;
        let a = &self.appts[idx];
        if a.report_filed {
            let msg = if self.pending.contains(&a.key()) {
                "is still being submitted"
            } else {
                "already has a summary"
            };
            let name = display::name(&a.student_name);
            self.error(format!("{name} {msg}"));
            return None;
        }
        Some(a.key())
    }

    fn open_selected(&mut self) {
        let Some(key) = self.selected_todo() else {
            return;
        };
        let appt = self.appts[self.find(&key).expect("selected row exists")].clone();
        let text = self.drafts.get(&key).cloned().unwrap_or_default();
        let restored = !text.is_empty();
        self.mode = Mode::Edit {
            key: key.clone(),
            form: FormState::Loading,
            text,
        };
        self.send(Job::Prepare { key, appt });
        self.info(if restored {
            "Restored your unsent summary. Enter to submit, Esc to cancel"
        } else {
            "Type the summary, Enter to submit, Esc to cancel"
        });
    }

    fn open_details(&mut self) {
        if let Some(idx) = self.selected() {
            self.mode = Mode::Details {
                key: self.appts[idx].key(),
            };
        }
    }

    fn open_defaults(&mut self) {
        let Some(key) = self.selected_todo() else {
            return;
        };
        match load_defaults() {
            Ok(choices) => {
                self.mode = Mode::Pick {
                    key,
                    choices,
                    list: ListState::default().with_selected(Some(0)),
                };
                self.info("Pick a default summary, Enter to submit, Esc to cancel");
            }
            Err(e) => self.error(format!("{e:#}")),
        }
    }

    fn submit_default(&mut self) {
        let Mode::Pick { key, choices, list } = &self.mode else {
            return;
        };
        let Some(text) = list
            .selected()
            .and_then(|i| choices.get(i.min(choices.len() - 1)))
            .cloned()
        else {
            return;
        };
        let key = key.clone();
        self.start_submit(key, None, text);
    }

    fn submit_edit(&mut self) {
        let Mode::Edit { key, form, text } = &self.mode else {
            return;
        };
        if text.trim().is_empty() {
            self.error("Type a summary first (Esc to cancel)");
            return;
        }
        let form = match form {
            FormState::Failed(e) => {
                let e = format!("Can't submit: {e}");
                self.error(e);
                return;
            }
            FormState::Ready(f) => Some(f.clone()),
            FormState::Loading => None,
        };
        let (key, text) = (key.clone(), text.clone());
        self.start_submit(key, form, text);
    }

    /// Queue a submission and optimistically move the appointment to Done.
    fn start_submit(&mut self, key: String, form: Option<SummaryForm>, text: String) {
        self.mode = Mode::List;
        let Some(idx) = self.find(&key) else {
            self.error("That appointment is no longer listed; press r to refresh");
            return;
        };
        let appt = self.appts[idx].clone();
        let name = display::name(&appt.student_name);
        self.appts[idx].report_filed = true;
        self.pending.insert(key.clone());
        self.drafts.remove(&key);
        display::sort(&mut self.appts);
        self.clamp_selection();
        self.send(Job::Submit {
            key,
            appt,
            form,
            text,
        });
        let left = self.visible(Tab::Todo).len();
        self.info(format!("Submitting for {name}… {left} left to do."));
    }

    fn draw(&mut self, f: &mut Frame) {
        let [tabs_area, main, status_area, help] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(3),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(f.area());

        let (todo, done) = (self.visible(Tab::Todo), self.visible(Tab::Done));
        let tabs = Tabs::new([
            format!(" TODO ({}) ", todo.len()),
            format!(" Done ({}) ", done.len()),
        ])
        .select(self.tab as usize)
        .style(Style::new().fg(Color::DarkGray))
        .highlight_style(Style::new().fg(Color::Black).bg(Color::Yellow).bold())
        .padding("", "")
        .divider(" ");
        f.render_widget(tabs, tabs_area);

        let shown = if self.tab == Tab::Todo { todo } else { done };
        let rows = shown.iter().map(|&i| {
            let a = &self.appts[i];
            let (date, time) = display::when(a);
            let mut name = display::name(&a.student_name);
            let sending = self.pending.contains(&a.key());
            if sending {
                name.push_str(" · sending");
            } else if self.drafts.contains_key(&a.key()) {
                name.push_str(" · draft");
            }
            let row = Row::new([name, date, time, display::course(&a.course)]);
            if sending { row.yellow() } else { row }
        });
        let empty = match self.tab {
            _ if self.loading && self.appts.is_empty() => " Loading… ",
            _ if !self.filter.is_empty() => " No matches ",
            Tab::Todo => " All caught up ",
            Tab::Done => " Nothing filed yet ",
        };
        let mut block = Block::bordered().title(if shown.is_empty() { empty } else { "" });
        let typing = matches!(self.mode, Mode::Filter);
        if typing || !self.filter.is_empty() {
            let cursor = if typing { "▏" } else { "" };
            block = block.title_top(
                Line::from(format!(" / {}{cursor} ", self.filter))
                    .yellow()
                    .right_aligned(),
            );
        }
        let widths = [
            Constraint::Length(30),
            Constraint::Length(6),
            Constraint::Length(21),
            Constraint::Fill(1),
        ];
        let table = Table::new(rows, widths)
            .header(Row::new(["Who", "Date", "Time", "Course"]).bold())
            .block(block)
            .row_highlight_style(Style::new().add_modifier(Modifier::REVERSED))
            .highlight_symbol("> ");
        f.render_stateful_widget(table, main, &mut self.tables[self.tab as usize]);

        let activity = match (self.loading, self.pending.len()) {
            (true, _) => format!("{} loading", SPINNER[self.tick % SPINNER.len()]),
            (false, 0) => String::new(),
            (false, n) => format!("{} sending {n}", SPINNER[self.tick % SPINNER.len()]),
        };
        let [status, activity_area] = Layout::horizontal([
            Constraint::Fill(1),
            Constraint::Length(activity.chars().count() as u16),
        ])
        .areas(status_area);
        let style = if self.status_is_error {
            Style::new().fg(Color::Red)
        } else {
            Style::new().fg(Color::Green)
        };
        f.render_widget(Paragraph::new(self.status.as_str()).style(style), status);
        f.render_widget(Paragraph::new(activity).yellow(), activity_area);

        let filter_keys = if self.filter.is_empty() {
            "/ filter   r refresh"
        } else {
            "/ edit filter   Esc clear filter"
        };
        let list_keys = match self.tab {
            Tab::Todo => format!(
                "↑/↓ move   Tab Done page   Enter write summary   d default   {filter_keys}   q quit"
            ),
            Tab::Done => {
                format!("↑/↓ move   Tab TODO page   Enter details   {filter_keys}   q quit")
            }
        };
        let keys = match self.mode {
            Mode::List => list_keys.as_str(),
            Mode::Details { .. } => "Esc / Enter close",
            Mode::Filter => "type to filter by name   ↑/↓ move   Enter keep filter   Esc clear",
            Mode::Edit { .. } => "Enter submit   Backspace delete   Ctrl-U clear   Esc cancel",
            Mode::Pick { .. } => "↑/↓ choose   Enter submit   Esc cancel",
        };
        f.render_widget(Paragraph::new(keys).fg(Color::DarkGray), help);
        self.draw_details(f, main);

        if let Mode::Pick { key, choices, list } = &mut self.mode {
            let Some(appt) = self.appts.iter().find(|a| a.key() == *key) else {
                return;
            };
            let (date, time) = display::when(appt);
            let area = popup(main, 60, choices.len() as u16 + 6);
            let block = Block::bordered()
                .title(format!(
                    " Default summary for {} ",
                    display::name(&appt.student_name)
                ))
                .border_style(Color::Yellow);
            let inner = block.inner(area);
            f.render_widget(Clear, area);
            f.render_widget(block, area);
            let [when_area, list_area] =
                Layout::vertical([Constraint::Length(4), Constraint::Min(1)]).areas(inner);
            let mut header = vec![
                Line::from(format!("{date}  {time}  {}", display::course(&appt.course))).cyan(),
            ];
            if zero_length(appt) {
                header
                    .push(Line::from("Start = end, so 15m will be added to the end time").yellow());
            }
            if appt.time_shift != 0 {
                header.push(Line::from(dst_note(appt.time_shift)).yellow());
            }
            f.render_widget(Paragraph::new(header), when_area);
            let items = List::new(choices.iter().map(String::as_str))
                .highlight_style(Style::new().add_modifier(Modifier::REVERSED))
                .highlight_symbol("> ");
            f.render_stateful_widget(items, list_area, list);
        }

        if let Mode::Edit { key, form, text } = &self.mode {
            let Some(appt) = self.appts.iter().find(|a| a.key() == *key) else {
                return;
            };
            let (date, time) = display::when(appt);
            let when = match form {
                FormState::Ready(form) if form.end_extended => format!(
                    "{date}  {}  (start = end, so 15m added)",
                    display::time_range(&form.start, &form.end, None).unwrap_or_default()
                ),
                _ if zero_length(appt) => format!("{date}  {time}  (15m will be added to the end)"),
                _ => format!("{date}  {time}"),
            };
            let location = match form {
                FormState::Loading => Span::styled("loading…", Style::new().fg(Color::DarkGray)),
                FormState::Ready(form) => Span::raw(form.value("evaluation[location]").to_string()),
                FormState::Failed(_) => Span::styled("unavailable", Style::new().fg(Color::Red)),
            };
            let area = popup(main, 80, 14);
            let label = |s: &'static str| Span::styled(s, Style::new().fg(Color::Cyan));
            let mut lines = vec![
                Line::from(vec![label("When:     "), Span::raw(when)]),
                Line::from(vec![
                    label("Course:   "),
                    Span::raw(display::course(&appt.course)),
                ]),
                Line::from(vec![label("Location: "), location]),
                Line::from(vec![label("Type:     "), Span::raw("In-Person")]),
            ];
            if appt.time_shift != 0 {
                lines.push(Line::from(dst_note(appt.time_shift)).yellow());
            }
            if let FormState::Failed(e) = form {
                lines.push(Line::from(format!("Can't submit this one: {e}")).red());
            }
            lines.push(Line::raw(""));
            lines.push(Line::from(vec![
                Span::raw(text.as_str()),
                Span::styled("▏", Style::new().fg(Color::Yellow)),
            ]));
            let title = format!(" Summary for {} ", display::name(&appt.student_name));
            f.render_widget(Clear, area);
            f.render_widget(
                Paragraph::new(lines)
                    .wrap(Wrap { trim: false })
                    .block(Block::bordered().title(title).border_style(Color::Yellow)),
                area,
            );
        }
    }
}

impl App {
    fn draw_details(&self, f: &mut Frame, main: Rect) {
        let Mode::Details { key } = &self.mode else {
            return;
        };
        let Some(appt) = self.appts.iter().find(|a| a.key() == *key) else {
            return;
        };
        let (date, time) = display::when(appt);
        let label = |s: &'static str| Span::styled(s, Style::new().fg(Color::Cyan));
        let mut lines = vec![
            Line::from(vec![
                label("Student:  "),
                Span::raw(display::name(&appt.student_name)),
            ]),
            Line::from(vec![
                label("When:     "),
                Span::raw(format!("{date}  {time}")),
            ]),
            Line::from(vec![label("Course:   "), Span::raw(appt.course.clone())]),
            Line::from(vec![label("Service:  "), Span::raw(appt.service.clone())]),
        ];
        if self.pending.contains(key) {
            lines.push(Line::from(vec![label("Status:   "), "sending…".yellow()]));
        }
        if let Some(id) = &appt.evaluation_id {
            lines.push(Line::from(vec![
                label("Report:   "),
                Span::styled(format!("#{id}"), Style::new().fg(Color::DarkGray)),
            ]));
        }
        let area = popup(main, 80, lines.len() as u16 + 2);
        f.render_widget(Clear, area);
        f.render_widget(
            Paragraph::new(lines).wrap(Wrap { trim: false }).block(
                Block::bordered()
                    .title(" Session details ")
                    .border_style(Color::Yellow),
            ),
            area,
        );
    }
}

fn dst_note(minutes: i32) -> String {
    format!("Time corrected {minutes:+}m for EAB's daylight-saving bug")
}

fn zero_length(a: &Appointment) -> bool {
    a.times().is_some_and(|(_, s, e)| s == e)
}

/// A rect `width_pct`% wide and `height` rows tall, centered in `area`.
fn popup(area: Rect, width_pct: u16, height: u16) -> Rect {
    let w = area.width * width_pct / 100;
    let h = height.min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};
    use std::sync::mpsc;

    fn appt(name: &str, kiosk: &str, when: &str, filed: bool) -> Appointment {
        Appointment {
            student_id: "1".into(),
            student_name: name.into(),
            calendar_instance_id: "-2".into(),
            kiosk_visit_id: Some(kiosk.into()),
            care_unit_id: Some("51".into()),
            when: when.into(),
            course: "CSAS-1114 Intro to Program Design I".into(),
            report_filed: filed,
            service: String::new(),
            evaluation_id: None,
            time_shift: 0,
        }
    }

    fn fixtures() -> Vec<Appointment> {
        vec![
            appt(
                "Student, Alpha",
                "1",
                "11/19/2026 7:28pm - 7:52pm ET (24m)",
                true,
            ),
            appt(
                "Student, Bravo",
                "2",
                "11/19/2026 5:05pm - 5:36pm ET (31m)",
                false,
            ),
            appt(
                "Student, Charlie",
                "3",
                "11/09/2026 5:12pm - 7:36pm ET (144m)",
                false,
            ),
        ]
    }

    /// An app wired to fake worker channels: the test sees queued jobs and plays the worker's replies.
    struct Harness {
        app: App,
        jobs: mpsc::Receiver<Job>,
    }

    fn harness() -> Harness {
        let (job_tx, jobs) = mpsc::channel();
        let (_reply_tx, reply_rx) = mpsc::channel();
        let mut app = App::new(job_tx, reply_rx);
        load(&mut app, vec![fixtures()]);
        Harness { app, jobs }
    }

    /// Play a whole load: one Page reply per page, then LoadDone.
    fn load(app: &mut App, pages: Vec<Vec<Appointment>>) {
        let total = pages.iter().map(Vec::len).sum();
        for (i, rows) in pages.into_iter().enumerate() {
            app.on_reply(Reply::Page {
                first: i == 0,
                rows,
                total: Some(total),
            });
        }
        app.on_reply(Reply::LoadDone(Ok(())));
    }

    fn form() -> SummaryForm {
        SummaryForm {
            action: "/x".into(),
            csrf_token: "t".into(),
            fields: vec![("evaluation[location]".into(), "Math Learning Lab".into())],
            date: "11/19/2026".into(),
            start: "5:05pm".into(),
            end: "5:36pm".into(),
            in_person_id: "366".into(),
            end_extended: false,
            time_shift: 0,
        }
    }

    fn render(app: &mut App) -> String {
        let mut t = Terminal::new(TestBackend::new(100, 12)).unwrap();
        t.draw(|f| app.draw(f)).unwrap();
        let buf = t.backend().buffer().clone();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Table rows only (not the status line, which also names students).
    fn table_rows(screen: &str) -> Vec<&str> {
        screen.lines().filter(|l| l.starts_with('│')).collect()
    }

    /// Background color of the first cell of a tab label on the top row.
    fn tab_bg(app: &mut App, label: &str) -> Option<Color> {
        let mut t = Terminal::new(TestBackend::new(100, 12)).unwrap();
        t.draw(|f| app.draw(f)).unwrap();
        let buf = t.backend().buffer();
        let row: String = (0..buf.area.width).map(|x| buf[(x, 0)].symbol()).collect();
        let x = row.find(label)? as u16;
        Some(buf[(x, 0)].bg)
    }

    fn names_on(app: &App, tab: Tab) -> Vec<String> {
        app.visible(tab)
            .iter()
            .map(|&i| display::name(&app.appts[i].student_name))
            .collect()
    }

    fn key_for(app: &App, name: &str) -> String {
        app.appts
            .iter()
            .find(|a| display::name(&a.student_name) == name)
            .unwrap()
            .key()
    }

    fn press(app: &mut App, code: KeyCode) {
        app.on_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn type_text(app: &mut App, s: &str) {
        s.chars().for_each(|c| press(app, KeyCode::Char(c)));
    }

    #[test]
    fn tabs_split_todo_and_done() {
        let Harness { mut app, .. } = harness();
        let todo = render(&mut app);
        println!("{todo}");
        assert!(todo.contains("TODO (2)") && todo.contains("Done (1)"));
        assert_eq!(tab_bg(&mut app, "TODO"), Some(Color::Yellow));
        assert_ne!(tab_bg(&mut app, "Done"), Some(Color::Yellow));
        assert!(todo.contains("> Bravo Student"));
        assert!(!todo.contains("Alpha"));

        press(&mut app, KeyCode::Tab);
        let done = render(&mut app);
        assert!(done.contains("> Alpha Student"));
        assert_eq!(tab_bg(&mut app, "Done"), Some(Color::Yellow));
        assert!(!done.contains("Bravo"));
    }

    #[test]
    fn editor_opens_instantly_and_fills_in_form_details() {
        let Harness { mut app, jobs } = harness();
        press(&mut app, KeyCode::Enter);
        let bravo = key_for(&app, "Bravo Student");
        assert!(matches!(jobs.try_recv(), Ok(Job::Prepare { key, .. }) if key == bravo));
        assert!(render(&mut app).contains("loading…"));

        app.on_reply(Reply::Prepared {
            key: bravo,
            result: Ok(form()),
        });
        type_text(&mut app, "Worked through recursion practice");
        let edit = render(&mut app);
        println!("{edit}");
        assert!(edit.contains("Summary for Bravo Student"));
        assert!(edit.contains("Nov 19  5:05-5:36p (31m)"));
        assert!(edit.contains("Math Learning Lab"));
        assert!(edit.contains("Worked through recursion practice▏"));
    }

    #[test]
    fn submit_is_optimistic_then_confirmed() {
        let Harness { mut app, jobs } = harness();
        let bravo = key_for(&app, "Bravo Student");
        press(&mut app, KeyCode::Enter);
        app.on_reply(Reply::Prepared {
            key: bravo.clone(),
            result: Ok(form()),
        });
        type_text(&mut app, "Recursion");
        press(&mut app, KeyCode::Enter);

        assert!(matches!(app.mode, Mode::List));
        assert_eq!(names_on(&app, Tab::Todo), ["Charlie Student"]);
        assert_eq!(
            names_on(&app, Tab::Done),
            ["Alpha Student", "Bravo Student"]
        );
        assert_eq!(
            display::name(&app.appts[app.selected().unwrap()].student_name),
            "Charlie Student"
        );
        assert!(app.pending.contains(&bravo));
        let _prepare = jobs.try_recv().unwrap();
        match jobs.try_recv() {
            Ok(Job::Submit {
                key, form, text, ..
            }) => {
                assert_eq!(key, bravo);
                assert!(form.is_some(), "uses the already-fetched form");
                assert_eq!(text, "Recursion");
            }
            _ => panic!("expected a Submit job"),
        }
        let screen = render(&mut app);
        assert!(screen.contains("sending 1"));
        press(&mut app, KeyCode::Tab);
        assert!(render(&mut app).contains("Bravo Student · sending"));

        app.on_reply(Reply::Submitted {
            key: bravo.clone(),
            text: "Recursion".into(),
            result: Ok("Report Created".into()),
        });
        assert!(app.pending.is_empty());
        assert!(app.status.contains("Report Created: Bravo Student"));
        let done = render(&mut app);
        assert!(done.contains("Bravo Student") && !done.contains("sending"));
    }

    #[test]
    fn failed_submit_moves_back_to_todo_with_summary_saved() {
        let Harness { mut app, jobs } = harness();
        let bravo = key_for(&app, "Bravo Student");
        app.start_submit(bravo.clone(), None, "Recursion".into());
        assert!(matches!(
            jobs.try_recv(),
            Ok(Job::Submit { form: None, .. })
        ));

        app.on_reply(Reply::Submitted {
            key: bravo.clone(),
            text: "Recursion".into(),
            result: Err(anyhow::anyhow!("HTTP 500")),
        });
        assert!(app.status_is_error && app.status.contains("HTTP 500"));
        assert_eq!(
            names_on(&app, Tab::Todo),
            ["Bravo Student", "Charlie Student"]
        );
        assert!(render(&mut app).contains("Bravo Student · draft"));

        app.tables[Tab::Todo as usize].select(Some(0));
        press(&mut app, KeyCode::Enter);
        assert!(matches!(&app.mode, Mode::Edit { text, .. } if text == "Recursion"));
    }

    #[test]
    fn editor_blocks_submit_when_form_check_fails() {
        let Harness { mut app, jobs } = harness();
        let bravo = key_for(&app, "Bravo Student");
        press(&mut app, KeyCode::Enter);
        app.on_reply(Reply::Prepared {
            key: bravo,
            result: Err(anyhow::anyhow!("date/time mismatch")),
        });
        type_text(&mut app, "x");
        press(&mut app, KeyCode::Enter);
        assert!(matches!(app.mode, Mode::Edit { .. }), "stays in the editor");
        assert!(app.status_is_error && app.status.contains("date/time mismatch"));
        let _prepare = jobs.try_recv().unwrap();
        assert!(jobs.try_recv().is_err(), "nothing submitted");
        assert!(render(&mut app).contains("Can't submit this one"));
    }

    #[test]
    fn reload_keeps_in_flight_rows_on_done() {
        let Harness { mut app, .. } = harness();
        let bravo = key_for(&app, "Bravo Student");
        app.start_submit(bravo, None, "x".into());
        load(&mut app, vec![fixtures()]);
        assert_eq!(
            names_on(&app, Tab::Done),
            ["Alpha Student", "Bravo Student"]
        );
    }

    #[test]
    fn quit_waits_for_in_flight_submissions() {
        let Harness { mut app, .. } = harness();
        let bravo = key_for(&app, "Bravo Student");
        app.start_submit(bravo.clone(), None, "x".into());
        press(&mut app, KeyCode::Char('q'));
        assert!(!app.quit && app.status.contains("Finishing 1 submission"));
        app.on_reply(Reply::Submitted {
            key: bravo,
            text: "x".into(),
            result: Ok("Report Created".into()),
        });
        assert!(app.quit);

        let Harness { mut app, .. } = harness();
        let bravo = key_for(&app, "Bravo Student");
        app.start_submit(bravo, None, "x".into());
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        app.on_key(ctrl_c);
        assert!(!app.quit);
        app.on_key(ctrl_c);
        assert!(app.quit);
    }

    #[test]
    fn default_picker_submits_choice() {
        let Harness { mut app, jobs } = harness();
        let bravo = key_for(&app, "Bravo Student");
        app.mode = Mode::Pick {
            key: bravo.clone(),
            choices: parse_defaults("Worked on Aliens Attack\nWorked on homework problems\n"),
            list: ListState::default().with_selected(Some(0)),
        };
        press(&mut app, KeyCode::Down);
        let pick = render(&mut app);
        println!("{pick}");
        assert!(pick.contains("Default summary for Bravo Student"));
        assert!(pick.contains("> Worked on homework problems"));

        press(&mut app, KeyCode::Enter);
        assert!(
            matches!(jobs.try_recv(), Ok(Job::Submit { key, text, .. }) if key == bravo && text == "Worked on homework problems")
        );
        assert_eq!(names_on(&app, Tab::Todo), ["Charlie Student"]);
    }

    #[test]
    fn filter_by_name_on_both_tabs() {
        let Harness { mut app, .. } = harness();
        press(&mut app, KeyCode::Char('/'));
        type_text(&mut app, "CHAR");
        assert_eq!(names_on(&app, Tab::Todo), ["Charlie Student"]);
        assert!(names_on(&app, Tab::Done).is_empty());
        let screen = render(&mut app);
        assert!(screen.contains("/ CHAR▏"));
        assert!(screen.contains("> Charlie Student"));
        assert!(!table_rows(&screen).iter().any(|l| l.contains("Bravo")));

        app.set_filter("student, a".into());
        assert_eq!(names_on(&app, Tab::Done), ["Alpha Student"]);
        assert!(app.selected().is_none());
        assert!(render(&mut app).contains("No matches"));

        app.set_filter("bravo".into());
        let bravo = key_for(&app, "Bravo Student");
        app.start_submit(bravo, None, "x".into());
        assert!(names_on(&app, Tab::Todo).is_empty());
        assert_eq!(names_on(&app, Tab::Done), ["Bravo Student"]);
        assert!(render(&mut app).contains("No matches"));
    }

    #[test]
    fn last_todo_filed_shows_all_caught_up() {
        let Harness { mut app, .. } = harness();
        for name in ["Bravo Student", "Charlie Student"] {
            let key = key_for(&app, name);
            app.start_submit(key, None, "x".into());
        }
        assert!(app.visible(Tab::Todo).is_empty());
        assert_eq!(app.selected(), None);
        assert!(render(&mut app).contains("All caught up"));
    }

    #[test]
    fn pages_show_up_as_they_arrive() {
        let (job_tx, _jobs) = mpsc::channel();
        let (_reply_tx, reply_rx) = mpsc::channel();
        let mut app = App::new(job_tx, reply_rx);
        app.reload();
        assert!(render(&mut app).contains("Loading…"));
        let mut all = fixtures();
        let page2 = all.split_off(2);

        app.on_reply(Reply::Page {
            first: true,
            rows: all,
            total: Some(3),
        });
        assert!(app.loading);
        assert_eq!(names_on(&app, Tab::Todo), ["Bravo Student"]);
        assert!(app.status.contains("2 of 3 loaded"));

        app.on_reply(Reply::Page {
            first: false,
            rows: page2,
            total: Some(3),
        });
        app.on_reply(Reply::LoadDone(Ok(())));
        assert!(!app.loading);
        assert_eq!(
            names_on(&app, Tab::Todo),
            ["Bravo Student", "Charlie Student"]
        );
        assert!(app.status.contains("2 of 3 appointments need a summary"));

        load(&mut app, vec![fixtures()]);
        assert_eq!(app.appts.len(), 3);
    }

    #[test]
    fn help_line_matches_the_page() {
        let Harness { mut app, .. } = harness();
        let todo = render(&mut app);
        assert!(todo.contains("Enter write summary") && todo.contains("d default"));
        press(&mut app, KeyCode::Tab);
        let done = render(&mut app);
        assert!(done.contains("Enter details"));
        assert!(!done.contains("write summary") && !done.contains("d default"));
    }

    #[test]
    fn done_tab_details() {
        let Harness { mut app, .. } = harness();
        let bravo = key_for(&app, "Bravo Student");
        app.start_submit(bravo.clone(), None, "Worked on homework problems".into());
        app.on_reply(Reply::Submitted {
            key: bravo,
            text: "x".into(),
            result: Ok("Report Created".into()),
        });

        press(&mut app, KeyCode::Tab);
        let done = render(&mut app);
        assert!(!done.contains("Summary"));
        assert!(
            table_rows(&done)
                .iter()
                .any(|l| l.contains("Bravo Student"))
        );

        press(&mut app, KeyCode::Char('d'));
        assert!(matches!(app.mode, Mode::List));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        assert!(matches!(app.mode, Mode::Details { .. }));
        let details = render(&mut app);
        println!("{details}");
        assert!(details.contains("Session details"));
        assert!(details.contains("CSAS-1114 Intro to Program Design I"));
        assert!(!details.contains("Worked on homework problems"));
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.mode, Mode::List));
    }

    #[test]
    fn corrected_times_are_flagged() {
        let Harness { mut app, .. } = harness();
        let mut october = appt(
            "Student, Delta",
            "4",
            "10/28/2026 5:00pm - 6:00pm ET (60m)",
            false,
        );
        october.shift_times(crate::dst::correction("10/28/2026", (2026, 11, 21)));
        assert_eq!(october.when, "10/28/2026 6:00pm - 7:00pm ET (60m)");
        let key = october.key();
        app.appts.push(october);
        display::sort(&mut app.appts);
        app.mode = Mode::Pick {
            key,
            choices: vec!["x".into()],
            list: ListState::default().with_selected(Some(0)),
        };
        let pick = render(&mut app);
        println!("{pick}");
        assert!(pick.contains("Oct 28  6:00-7:00p (60m)"));
        assert!(pick.contains("corrected +60m for EAB's daylight-saving bug"));
    }

    #[test]
    fn shipped_defaults_file() {
        let defaults = load_defaults().unwrap();
        assert!(!defaults.is_empty() && defaults.iter().all(|d| !d.trim().is_empty()));
        assert_eq!(parse_defaults("  a \n\n\nb\n  \n"), ["a", "b"]);
    }
}
