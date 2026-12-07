use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use chrono::{Datelike, Days, Local, NaiveDate};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde_json::Value;
use tokio::sync::mpsc::UnboundedSender;

use crate::api::auth::{self, Pkce, School, Session};
use crate::api::browser::{self, Method};
use crate::api::client::KretaClient;
use crate::api::models::{
    self, Absence, DktFile, DktKind, DktSubmission, DktTask, Exam, Grade, Homework, Lesson, Note, Student,
};
use crate::stats::{self, SubjectStats};
use crate::store::{self, RawData};

pub enum Event {
    Key(KeyEvent),
    Resize,
    Tick,
    Msg(Msg),
}

pub enum Msg {
    LoggedIn(Result<Session, String>),
    BrowserCode(Result<String, String>),
    Schools(String, Result<Vec<School>, String>),
    Fetched(Kind, Result<Value, String>),
    Week(NaiveDate, Result<Value, String>),
    /// Submission, teacher's files and own files of an opened DKT task.
    DktDetail(DktKey, Result<(Value, Value, Value), String>),
    /// A DKT action finished; `Ok` carries the status message.
    DktDone(DktKey, Result<String, String>),
}

pub type DktKey = (DktKind, i64);

#[derive(Debug, Clone, Copy)]
pub enum Kind {
    Student,
    Grades,
    Absences,
    Exams,
    Homework,
    Notes,
    DktHomework,
    DktClasswork,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Overview,
    Grades,
    Timetable,
    Absences,
    Tasks,
    Dkt,
    Stats,
}

impl Tab {
    pub const ALL: [Tab; 7] =
        [Tab::Overview, Tab::Grades, Tab::Timetable, Tab::Absences, Tab::Tasks, Tab::Dkt, Tab::Stats];

    pub fn title(self) -> &'static str {
        match self {
            Tab::Overview => "Áttekintés",
            Tab::Grades => "Jegyek",
            Tab::Timetable => "Órarend",
            Tab::Absences => "Hiányzások",
            Tab::Tasks => "Teendők",
            Tab::Dkt => "DKT",
            Tab::Stats => "Statisztika",
        }
    }

    fn index(self) -> usize {
        Tab::ALL.iter().position(|t| *t == self).unwrap()
    }
}

pub struct LoginForm {
    /// School search query, username, password.
    pub fields: [String; 3],
    pub focus: usize,
    pub school: Option<School>,
    pub results: Vec<School>,
    pub result_idx: usize,
    pub searching: bool,
    /// Query of the last search sent, and when the query field was last edited.
    pub query_sent: String,
    edited_at: Option<Instant>,
    pub browser: Option<BrowserLogin>,
    pub error: Option<String>,
    pub busy: bool,
}

pub struct BrowserLogin {
    pub verifier: String,
    pub url: String,
    pub input: String,
    pub method: Method,
    cancel: Arc<AtomicBool>,
}

impl Drop for BrowserLogin {
    /// Leaving browser mode (or the login screen) stops the background watcher.
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// Everything the UI renders, derived from `RawData`.
#[derive(Default)]
pub struct Data {
    pub student: Student,
    pub grades: Vec<Grade>,
    pub subjects: Vec<SubjectStats>,
    pub absences: Vec<Absence>,
    pub exams: Vec<Exam>,
    pub homework: Vec<Homework>,
    pub notes: Vec<Note>,
    pub dkt: Vec<DktTask>,
    /// Keyed by the Monday of the week.
    pub weeks: BTreeMap<NaiveDate, Vec<Lesson>>,
}

/// One selectable entry of the Tasks tab.
pub enum TaskItem<'a> {
    Exam(&'a Exam),
    Homework(&'a Homework),
    Note(&'a Note),
}

impl Data {
    /// Tasks tab entries in display order: upcoming exams, homework (upcoming
    /// first, then past newest first), notes.
    pub fn task_items(&self) -> Vec<TaskItem<'_>> {
        let today = Local::now().date_naive();
        let (upcoming_hw, past_hw): (Vec<_>, Vec<_>) =
            self.homework.iter().partition(|h| h.deadline.date_naive() >= today);
        self.exams
            .iter()
            .filter(|e| e.date.date_naive() >= today)
            .map(TaskItem::Exam)
            .chain(upcoming_hw.into_iter().chain(past_hw.into_iter().rev()).map(TaskItem::Homework))
            .chain(self.notes.iter().map(TaskItem::Note))
            .collect()
    }

    fn from_raw(raw: &RawData) -> Self {
        let grades = models::grades(&raw.grades);
        Self {
            student: Student::from_json(&raw.student),
            subjects: stats::subjects(&grades),
            grades,
            absences: models::absences(&raw.absences),
            exams: models::exams(&raw.exams),
            homework: models::homework(&raw.homework),
            notes: models::notes(&raw.notes),
            dkt: models::dkt_tasks(&raw.dkt_homework, &raw.dkt_classwork),
            // The API's week range includes the next Monday; keep each lesson in its own week only.
            weeks: raw
                .timetable
                .iter()
                .filter_map(|(k, v)| {
                    let monday: NaiveDate = k.parse().ok()?;
                    let mut lessons = models::lessons(v);
                    lessons.retain(|l| monday_of(l.start.date_naive()) == monday);
                    Some((monday, lessons))
                })
                .collect(),
        }
    }

    /// Lessons on the first day from today onward that still has a lesson to come
    /// (within loaded weeks): once today's last lesson ends, this is the next school day.
    pub fn next_school_day(&self) -> Option<(NaiveDate, Vec<&Lesson>)> {
        let now = Local::now();
        let mut by_day: BTreeMap<NaiveDate, Vec<&Lesson>> = BTreeMap::new();
        for l in self.weeks.values().flatten() {
            let d = l.start.date_naive();
            if d >= now.date_naive() {
                by_day.entry(d).or_default().push(l);
            }
        }
        by_day.into_iter().find(|(_, lessons)| lessons.iter().any(|l| l.end > now))
    }
}

/// An opened DKT task. `submission` is `None` while loading.
pub struct DktDetail {
    pub key: DktKey,
    pub submission: Option<DktSubmission>,
    pub files: Vec<DktFile>,
    pub own_files: Vec<DktFile>,
}

pub enum DktInput {
    /// Answer text being edited.
    Text(String),
    /// Path of a file to attach.
    Path(String),
    ConfirmSubmit,
    ConfirmDelete(DktFile),
}

pub enum Screen {
    Login(Box<LoginForm>),
    Main,
}

pub struct App {
    pub screen: Screen,
    pub tab: Tab,
    pub raw: RawData,
    pub data: Data,
    pub client: Option<KretaClient>,
    pub demo: bool,
    tx: UnboundedSender<Event>,
    pub pending: usize,
    pub status: Option<(String, bool, Instant)>,
    pub show_help: bool,
    pub confirm_logout: bool,
    pub quit: bool,
    pub tick: u64,

    pub subject_idx: usize,
    pub grade_idx: usize,
    pub grades_focus_right: bool,
    pub simulating: bool,
    pub sim_weight: f64,
    pub sim: HashMap<String, Vec<(u8, f64)>>,

    pub week: NaiveDate,
    pub day_idx: usize,
    pub lesson_row: usize,

    pub absence_idx: usize,
    pub tasks_idx: usize,
    /// Scroll offset of the selected entry's text.
    pub tasks_scroll: u16,

    pub dkt_idx: usize,
    pub dkt_open: Option<DktDetail>,
    /// Selection over the opened task's files, teacher's first, then own.
    pub dkt_file_idx: usize,
    pub dkt_input: Option<DktInput>,
}

pub fn monday_of(d: NaiveDate) -> NaiveDate {
    d - Days::new(d.weekday().num_days_from_monday() as u64)
}

impl App {
    pub fn new(tx: UnboundedSender<Event>, demo: bool) -> Self {
        let today = Local::now().date_naive();
        let (screen, raw, client) = if demo {
            (Screen::Main, crate::demo::data(), None)
        } else if let Some(session) = store::load_session() {
            (Screen::Main, store::load_cache(), Some(KretaClient::new(session)))
        } else {
            (Screen::Login(Box::new(Self::empty_login())), RawData::default(), None)
        };
        let mut app = Self {
            screen,
            tab: Tab::Overview,
            data: Data::from_raw(&raw),
            raw,
            client,
            demo,
            tx,
            pending: 0,
            status: None,
            show_help: false,
            confirm_logout: false,
            quit: false,
            tick: 0,
            subject_idx: 0,
            grade_idx: 0,
            grades_focus_right: false,
            simulating: false,
            sim_weight: 100.0,
            sim: HashMap::new(),
            week: monday_of(today),
            day_idx: (today.weekday().num_days_from_monday() as usize).min(4),
            lesson_row: 0,
            absence_idx: 0,
            tasks_idx: 0,
            tasks_scroll: 0,
            dkt_idx: 0,
            dkt_open: None,
            dkt_file_idx: 0,
            dkt_input: None,
        };
        if app.client.is_some() {
            app.refresh();
        }
        app
    }

    pub fn empty_login() -> LoginForm {
        let school = store::load_school();
        LoginForm {
            fields: [school.as_ref().map(|s| s.name.clone()).unwrap_or_default(), String::new(), String::new()],
            focus: 0,
            query_sent: school.as_ref().map(|s| s.name.clone()).unwrap_or_default(),
            school,
            results: Vec::new(),
            result_idx: 0,
            searching: false,
            edited_at: None,
            browser: None,
            error: None,
            busy: false,
        }
    }

    /// Debounced school search while typing in the login form.
    pub fn on_tick(&mut self) {
        let Screen::Login(form) = &mut self.screen else { return };
        let Some(at) = form.edited_at else { return };
        if at.elapsed().as_millis() < 350 {
            return;
        }
        form.edited_at = None;
        let query = form.fields[0].trim().to_owned();
        if query.chars().count() < 3 {
            form.results.clear();
            form.searching = false;
            return;
        }
        if query == form.query_sent {
            return;
        }
        form.query_sent = query.clone();
        form.searching = true;
        self.spawn(async move {
            let res = auth::search_schools(&query).await.map_err(|e| format!("{e:#}"));
            Msg::Schools(query, res)
        });
    }

    pub fn set_status(&mut self, msg: impl Into<String>, error: bool) {
        self.status = Some((msg.into(), error, Instant::now()));
    }

    pub fn loading(&self) -> bool {
        self.pending > 0
    }

    // ---- background work -------------------------------------------------

    fn spawn<F>(&mut self, fut: F)
    where
        F: Future<Output = Msg> + Send + 'static,
    {
        self.pending += 1;
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let _ = tx.send(Event::Msg(fut.await));
        });
    }

    pub fn refresh(&mut self) {
        if self.client.is_none() {
            if self.demo {
                self.set_status("Demó mód – nincs mit frissíteni", false);
            }
            return;
        }
        for kind in [Kind::Student, Kind::Grades, Kind::Absences, Kind::Exams, Kind::Homework, Kind::Notes] {
            self.fetch(kind);
        }
        self.fetch_dkt();
        let this_week = monday_of(Local::now().date_naive());
        let mut weeks = vec![this_week, this_week + Days::new(7)];
        if !weeks.contains(&self.week) {
            weeks.push(self.week);
        }
        for w in weeks {
            self.fetch_week(w);
        }
    }

    fn fetch(&mut self, kind: Kind) {
        let Some(c) = self.client.clone() else { return };
        let since = Local::now().date_naive() - Days::new(14);
        self.spawn(async move {
            let res = match kind {
                Kind::Student => c.student().await,
                Kind::Grades => c.grades().await,
                Kind::Absences => c.absences().await,
                Kind::Exams => c.exams().await,
                Kind::Homework => c.homework(since).await,
                Kind::Notes => c.notes().await,
                Kind::DktHomework => c.dkt_get("/intezmenyek/tanulok/hazifeladatok").await,
                Kind::DktClasswork => c.dkt_get("/intezmenyek/tanulok/oraifeladatok").await,
            };
            Msg::Fetched(kind, res.map_err(|e| format!("{e:#}")))
        });
    }

    fn fetch_dkt(&mut self) {
        self.fetch(Kind::DktHomework);
        self.fetch(Kind::DktClasswork);
    }

    fn fetch_week(&mut self, monday: NaiveDate) {
        let Some(c) = self.client.clone() else { return };
        self.spawn(async move {
            let res = c.timetable(monday, monday + Days::new(7)).await;
            Msg::Week(monday, res.map_err(|e| format!("{e:#}")))
        });
    }

    pub fn on_msg(&mut self, msg: Msg) {
        match msg {
            Msg::LoggedIn(res) => {
                self.pending = self.pending.saturating_sub(1);
                match res {
                    Ok(session) => {
                        if let Err(e) = store::save_session(&session) {
                            self.set_status(format!("A munkamenet mentése nem sikerült: {e}"), true);
                        }
                        self.client = Some(KretaClient::new(session));
                        self.screen = Screen::Main;
                        self.refresh();
                    }
                    Err(e) => {
                        if let Screen::Login(f) = &mut self.screen {
                            f.busy = false;
                            f.browser = None;
                            f.error = Some(e);
                        }
                    }
                }
                return;
            }
            Msg::BrowserCode(res) => {
                self.pending = self.pending.saturating_sub(1);
                let Screen::Login(form) = &mut self.screen else { return };
                let Some(b) = &form.browser else { return };
                if b.cancel.load(Ordering::Relaxed) {
                    return;
                }
                match res {
                    Ok(code) => {
                        let verifier = b.verifier.clone();
                        form.busy = true;
                        form.error = None;
                        self.spawn(async move {
                            Msg::LoggedIn(auth::exchange_code(&code, &verifier).await.map_err(|e| format!("{e:#}")))
                        });
                    }
                    Err(e) => form.error = Some(e),
                }
                return;
            }
            Msg::Schools(query, res) => {
                self.pending = self.pending.saturating_sub(1);
                let Screen::Login(form) = &mut self.screen else { return };
                if form.fields[0].trim() != query {
                    return; // stale
                }
                form.searching = false;
                match res {
                    Ok(list) => {
                        form.result_idx = 0;
                        if list.len() == 1 {
                            Self::pick_school(form, list[0].clone());
                        } else {
                            form.results = list;
                        }
                    }
                    Err(e) => form.error = Some(format!("Iskolakeresés: {e}")),
                }
                return;
            }
            Msg::DktDetail(key, res) => {
                self.pending = self.pending.saturating_sub(1);
                let Some(open) = self.dkt_open.as_mut().filter(|o| o.key == key) else { return };
                match res {
                    Ok((sub, files, own)) => {
                        open.submission = Some(DktSubmission::from_json(&sub));
                        open.files = models::dkt_files(&files);
                        open.own_files = models::dkt_files(&own);
                        self.dkt_file_idx = self.dkt_file_idx.min(self.dkt_file_count().saturating_sub(1));
                    }
                    Err(e) => {
                        self.dkt_open = None;
                        self.set_status(format!("DKT: {e}"), true);
                    }
                }
                return;
            }
            Msg::DktDone(key, res) => {
                self.pending = self.pending.saturating_sub(1);
                match res {
                    Ok(msg) => self.set_status(msg, false),
                    Err(e) => self.set_status(format!("DKT: {e}"), true),
                }
                if self.dkt_open.as_ref().is_some_and(|o| o.key == key) {
                    self.load_dkt_detail(key);
                }
                self.fetch_dkt();
                return;
            }
            Msg::Fetched(kind, res) => match res {
                Ok(v) => {
                    let slot = match kind {
                        Kind::Student => &mut self.raw.student,
                        Kind::Grades => &mut self.raw.grades,
                        Kind::Absences => &mut self.raw.absences,
                        Kind::Exams => &mut self.raw.exams,
                        Kind::Homework => &mut self.raw.homework,
                        Kind::Notes => &mut self.raw.notes,
                        Kind::DktHomework => &mut self.raw.dkt_homework,
                        Kind::DktClasswork => &mut self.raw.dkt_classwork,
                    };
                    *slot = v;
                }
                Err(e) => self.set_status(format!("Hiba: {e}"), true),
            },
            Msg::Week(monday, res) => match res {
                Ok(v) => {
                    self.raw.timetable.insert(monday.to_string(), v);
                }
                Err(e) => self.set_status(format!("Órarend: {e}"), true),
            },
        }
        self.pending = self.pending.saturating_sub(1);
        self.data = Data::from_raw(&self.raw);
        self.clamp_selection();
        if self.pending == 0 {
            self.raw.fetched_at = Some(Local::now());
            if let Err(e) = store::save_cache(&self.raw) {
                self.set_status(format!("Gyorsítótár mentése sikertelen: {e}"), true);
            } else if !self.status.as_ref().is_some_and(|s| s.2.elapsed().as_secs() < 5) {
                self.set_status("Frissítve", false);
            }
        }
    }

    fn clamp_selection(&mut self) {
        self.subject_idx = self.subject_idx.min(self.data.subjects.len().saturating_sub(1));
        self.absence_idx = self.absence_idx.min(self.data.absences.len().saturating_sub(1));
        self.dkt_idx = self.dkt_idx.min(self.data.dkt.len().saturating_sub(1));
    }

    // ---- input -----------------------------------------------------------

    pub fn on_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if matches!(self.screen, Screen::Login(_)) {
            self.login_key(key);
            return;
        }
        if self.show_help {
            self.show_help = false;
            return;
        }
        if self.confirm_logout {
            self.confirm_logout = false;
            if matches!(key.code, KeyCode::Char('i' | 'I' | 'y' | 'Y') | KeyCode::Enter) {
                self.logout();
            }
            return;
        }
        if self.simulating {
            self.sim_key(key);
            return;
        }
        if self.dkt_input.is_some() {
            self.dkt_input_key(key);
            return;
        }
        match key.code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('?') => self.show_help = true,
            KeyCode::Char('r') => self.refresh(),
            KeyCode::Char('L') => self.confirm_logout = true,
            KeyCode::Tab => self.tab = Tab::ALL[(self.tab.index() + 1) % Tab::ALL.len()],
            KeyCode::BackTab => self.tab = Tab::ALL[(self.tab.index() + Tab::ALL.len() - 1) % Tab::ALL.len()],
            KeyCode::Char(c @ '1'..='7') => self.tab = Tab::ALL[c as usize - '1' as usize],
            _ => match self.tab {
                Tab::Grades => self.grades_key(key),
                Tab::Timetable => self.timetable_key(key),
                Tab::Absences => self.absences_key(key),
                Tab::Tasks => self.tasks_key(key),
                Tab::Dkt => self.dkt_key(key),
                Tab::Overview | Tab::Stats => {}
            },
        }
    }

    fn login_key(&mut self, key: KeyEvent) {
        let Screen::Login(form) = &mut self.screen else { return };
        if form.busy {
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('b') {
            if form.browser.take().is_none() {
                self.start_browser_login();
            }
            return;
        }
        if let Some(b) = &mut form.browser {
            match key.code {
                KeyCode::Esc => form.browser = None,
                KeyCode::Backspace => {
                    b.input.pop();
                }
                KeyCode::Char('u') if ctrl => b.input.clear(),
                KeyCode::Char(c) if !ctrl => b.input.push(c),
                KeyCode::Enter => {
                    let Some(code) = auth::code_from_redirect(b.input.trim()) else {
                        form.error = Some("Nem található kód a beillesztett címben".into());
                        return;
                    };
                    let verifier = b.verifier.clone();
                    b.cancel.store(true, Ordering::Relaxed);
                    form.busy = true;
                    form.error = None;
                    self.spawn(async move {
                        Msg::LoggedIn(auth::exchange_code(&code, &verifier).await.map_err(|e| format!("{e:#}")))
                    });
                }
                _ => {}
            }
            return;
        }

        // Focus 0 is the "log in with browser" button, 1..=3 the password form fields.
        let field = form.focus.checked_sub(1);
        let dropdown = form.focus == 1 && form.school.is_none() && !form.results.is_empty();
        if form.focus == 1 && matches!(key.code, KeyCode::Backspace | KeyCode::Char(_)) {
            // A picked school shows its full name; editing it starts a fresh search.
            if form.school.take().is_some() {
                form.fields[0].clear();
                form.query_sent.clear();
            }
            form.results.clear();
            form.edited_at = Some(Instant::now());
        }
        match key.code {
            KeyCode::Esc if dropdown => form.results.clear(),
            KeyCode::Esc => self.quit = true,
            KeyCode::Down if dropdown => form.result_idx = (form.result_idx + 1).min(form.results.len() - 1),
            KeyCode::Up if dropdown => form.result_idx = form.result_idx.saturating_sub(1),
            KeyCode::Tab | KeyCode::Enter if dropdown => {
                let s = form.results[form.result_idx].clone();
                Self::pick_school(form, s);
                form.focus = 2;
            }
            KeyCode::Enter if form.focus == 0 => self.start_browser_login(),
            KeyCode::Tab | KeyCode::Down => form.focus = (form.focus + 1) % 4,
            KeyCode::BackTab | KeyCode::Up => form.focus = (form.focus + 3) % 4,
            KeyCode::Backspace => {
                if let Some(i) = field {
                    form.fields[i].pop();
                }
            }
            KeyCode::Char('u') if ctrl => {
                if let Some(i) = field {
                    form.fields[i].clear();
                }
            }
            KeyCode::Char(c) if !ctrl => {
                if let Some(i) = field {
                    form.fields[i].push(c);
                }
            }
            KeyCode::Enter if form.focus < 3 => form.focus += 1,
            KeyCode::Enter => {
                let [_, user, pass] = form.fields.clone().map(|s| s.trim().to_owned());
                let Some(school) = form.school.clone() else {
                    form.error = Some("Válaszd ki az iskolát (OM azonosító vagy név alapján)".into());
                    form.focus = 1;
                    return;
                };
                if user.is_empty() || pass.is_empty() {
                    form.error = Some("Minden mezőt ki kell tölteni".into());
                    return;
                }
                let _ = store::save_school(&school);
                let inst = school.code;
                form.busy = true;
                form.error = None;
                self.spawn(async move {
                    Msg::LoggedIn(auth::login(&inst.to_lowercase(), &user, &pass).await.map_err(|e| format!("{e:#}")))
                });
            }
            _ => {}
        }
    }

    /// Open the login page in a browser and wait for the OAuth code in the background.
    fn start_browser_login(&mut self) {
        let Screen::Login(form) = &mut self.screen else { return };
        let pkce = Pkce::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let (url, watcher_cancel) = (pkce.authorize_url.clone(), cancel.clone());
        form.error = None;
        form.browser = Some(BrowserLogin {
            verifier: pkce.verifier,
            url: pkce.authorize_url,
            input: String::new(),
            method: browser::method(),
            cancel,
        });
        self.spawn(
            async move { Msg::BrowserCode(browser::login(url, watcher_cancel).await.map_err(|e| format!("{e:#}"))) },
        );
    }

    fn pick_school(form: &mut LoginForm, school: School) {
        form.fields[0] = school.name.clone();
        form.query_sent = school.name.clone();
        form.results.clear();
        form.school = Some(school);
        form.error = None;
    }

    fn logout(&mut self) {
        if self.demo {
            self.quit = true;
            return;
        }
        if let Some(c) = self.client.take() {
            tokio::spawn(async move { auth::revoke(&c.session().await).await });
        }
        store::clear();
        self.raw = RawData::default();
        self.data = Data::default();
        self.screen = Screen::Login(Box::new(Self::empty_login()));
    }

    fn grades_key(&mut self, key: KeyEvent) {
        let n_subjects = self.data.subjects.len();
        let n_grades = self.selected_subject().map_or(0, |s| s.grades.len());
        match key.code {
            KeyCode::Char('j') | KeyCode::Down if self.grades_focus_right => {
                self.grade_idx = (self.grade_idx + 1).min(n_grades.saturating_sub(1))
            }
            KeyCode::Char('k') | KeyCode::Up if self.grades_focus_right => {
                self.grade_idx = self.grade_idx.saturating_sub(1)
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.subject_idx = (self.subject_idx + 1).min(n_subjects.saturating_sub(1));
                self.grade_idx = 0;
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.subject_idx = self.subject_idx.saturating_sub(1);
                self.grade_idx = 0;
            }
            KeyCode::Char('l') | KeyCode::Right | KeyCode::Enter => self.grades_focus_right = true,
            KeyCode::Char('h') | KeyCode::Left | KeyCode::Esc => self.grades_focus_right = false,
            KeyCode::Char('s') if n_subjects > 0 => self.simulating = true,
            _ => {}
        }
    }

    fn sim_key(&mut self, key: KeyEvent) {
        let Some(name) = self.selected_subject().map(|s| s.name.clone()) else {
            self.simulating = false;
            return;
        };
        match key.code {
            KeyCode::Char(c @ '1'..='5') => {
                let w = self.sim_weight;
                self.sim.entry(name).or_default().push((c as u8 - b'0', w));
            }
            KeyCode::Char('w') => {
                self.sim_weight = match self.sim_weight as u32 {
                    100 => 200,
                    200 => 50,
                    _ => 100,
                } as f64
            }
            KeyCode::Backspace => {
                if let Some(v) = self.sim.get_mut(&name) {
                    v.pop();
                }
            }
            KeyCode::Char('c') => {
                self.sim.remove(&name);
            }
            KeyCode::Esc | KeyCode::Char('s') | KeyCode::Enter => self.simulating = false,
            KeyCode::Char('j') | KeyCode::Down => {
                self.subject_idx = (self.subject_idx + 1).min(self.data.subjects.len().saturating_sub(1))
            }
            KeyCode::Char('k') | KeyCode::Up => self.subject_idx = self.subject_idx.saturating_sub(1),
            _ => {}
        }
    }

    pub fn selected_subject(&self) -> Option<&SubjectStats> {
        self.data.subjects.get(self.subject_idx)
    }

    fn timetable_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('h') | KeyCode::Left => self.day_idx = self.day_idx.saturating_sub(1),
            KeyCode::Char('l') | KeyCode::Right => self.day_idx = (self.day_idx + 1).min(self.week_days() - 1),
            KeyCode::Char('j') | KeyCode::Down => self.lesson_row += 1,
            KeyCode::Char('k') | KeyCode::Up => self.lesson_row = self.lesson_row.saturating_sub(1),
            KeyCode::Char('n') | KeyCode::Char(']') | KeyCode::PageDown => self.change_week(7),
            KeyCode::Char('p') | KeyCode::Char('[') | KeyCode::PageUp => self.change_week(-7),
            KeyCode::Char('t') => {
                let today = Local::now().date_naive();
                self.week = monday_of(today);
                self.day_idx = (today.weekday().num_days_from_monday() as usize).min(4);
                self.ensure_week();
            }
            _ => {}
        }
    }

    fn change_week(&mut self, days: i64) {
        self.week = self.week.checked_add_signed(chrono::Duration::days(days)).unwrap_or(self.week);
        self.day_idx = self.day_idx.min(self.week_days() - 1);
        self.ensure_week();
    }

    fn ensure_week(&mut self) {
        if !self.raw.timetable.contains_key(&self.week.to_string()) {
            self.fetch_week(self.week);
        }
    }

    /// 5 on normal weeks, 6–7 if there are weekend lessons.
    pub fn week_days(&self) -> usize {
        let weekend = self
            .data
            .weeks
            .get(&self.week)
            .map(|ls| ls.iter().map(|l| l.start.weekday().num_days_from_monday() as usize + 1).max().unwrap_or(5))
            .unwrap_or(5);
        weekend.max(5)
    }

    fn absences_key(&mut self, key: KeyEvent) {
        let n = self.data.absences.len();
        match key.code {
            KeyCode::Char('j') | KeyCode::Down => self.absence_idx = (self.absence_idx + 1).min(n.saturating_sub(1)),
            KeyCode::Char('k') | KeyCode::Up => self.absence_idx = self.absence_idx.saturating_sub(1),
            KeyCode::Char('g') | KeyCode::Home => self.absence_idx = 0,
            KeyCode::Char('G') | KeyCode::End => self.absence_idx = n.saturating_sub(1),
            _ => {}
        }
    }

    fn tasks_key(&mut self, key: KeyEvent) {
        let last = self.data.task_items().len().saturating_sub(1);
        let idx = match key.code {
            KeyCode::Char('j') | KeyCode::Down => (self.tasks_idx + 1).min(last),
            KeyCode::Char('k') | KeyCode::Up => self.tasks_idx.saturating_sub(1),
            KeyCode::Char('g') | KeyCode::Home => 0,
            KeyCode::Char('G') | KeyCode::End => last,
            KeyCode::Char('J') | KeyCode::PageDown => {
                self.tasks_scroll = self.tasks_scroll.saturating_add(5);
                return;
            }
            KeyCode::Char('K') | KeyCode::PageUp => {
                self.tasks_scroll = self.tasks_scroll.saturating_sub(5);
                return;
            }
            _ => return,
        };
        if idx != self.tasks_idx {
            self.tasks_idx = idx;
            self.tasks_scroll = 0;
        }
    }

    // ---- DKT -------------------------------------------------------------

    /// The opened task, or else the selected one.
    pub fn dkt_task(&self) -> Option<&DktTask> {
        match &self.dkt_open {
            Some(o) => self.data.dkt.iter().find(|t| (t.kind, t.id) == o.key),
            None => self.data.dkt.get(self.dkt_idx),
        }
    }

    pub fn dkt_file_count(&self) -> usize {
        self.dkt_open.as_ref().map_or(0, |o| o.files.len() + o.own_files.len())
    }

    /// The selected file of the opened task, and whether it's one of the student's own.
    pub fn dkt_selected_file(&self) -> Option<(&DktFile, bool)> {
        let o = self.dkt_open.as_ref()?;
        match o.files.get(self.dkt_file_idx) {
            Some(f) => Some((f, false)),
            None => o.own_files.get(self.dkt_file_idx - o.files.len()).map(|f| (f, true)),
        }
    }

    fn load_dkt_detail(&mut self, key: DktKey) {
        let Some(c) = self.client.clone() else { return };
        let (kind, id) = key;
        self.spawn(async move {
            let res = async {
                let sub = c.dkt_submission(kind, id).await?;
                let sub_id = sub.get("id").and_then(Value::as_i64).unwrap_or_default();
                let files = c.dkt_task_files(kind, id).await?;
                let own = c.dkt_submission_files(kind, sub_id).await?;
                Ok::<_, anyhow::Error>((sub, files, own))
            };
            Msg::DktDetail(key, res.await.map_err(|e| format!("{e:#}")))
        });
    }

    fn dkt_key(&mut self, key: KeyEvent) {
        if self.dkt_open.is_none() {
            let n = self.data.dkt.len();
            match key.code {
                KeyCode::Char('j') | KeyCode::Down => self.dkt_idx = (self.dkt_idx + 1).min(n.saturating_sub(1)),
                KeyCode::Char('k') | KeyCode::Up => self.dkt_idx = self.dkt_idx.saturating_sub(1),
                KeyCode::Char('g') | KeyCode::Home => self.dkt_idx = 0,
                KeyCode::Char('G') | KeyCode::End => self.dkt_idx = n.saturating_sub(1),
                KeyCode::Enter | KeyCode::Char('l') | KeyCode::Right => {
                    let Some(t) = self.data.dkt.get(self.dkt_idx) else { return };
                    if self.client.is_none() {
                        self.set_status("Demó módban a DKT feladatok nem nyithatók meg", false);
                        return;
                    }
                    let key = (t.kind, t.id);
                    self.dkt_open = Some(DktDetail { key, submission: None, files: Vec::new(), own_files: Vec::new() });
                    self.dkt_file_idx = 0;
                    self.load_dkt_detail(key);
                }
                _ => {}
            }
            return;
        }
        let ready = self.dkt_open.as_ref().is_some_and(|o| o.submission.is_some());
        match key.code {
            KeyCode::Esc | KeyCode::Char('h') | KeyCode::Left => self.dkt_open = None,
            KeyCode::Char('j') | KeyCode::Down => {
                self.dkt_file_idx = (self.dkt_file_idx + 1).min(self.dkt_file_count().saturating_sub(1))
            }
            KeyCode::Char('k') | KeyCode::Up => self.dkt_file_idx = self.dkt_file_idx.saturating_sub(1),
            KeyCode::Enter | KeyCode::Char('d') => self.dkt_download(),
            KeyCode::Char('e') if ready => {
                let text = self.dkt_open.as_ref().and_then(|o| o.submission.as_ref()).map(|s| s.text.clone());
                self.dkt_input = Some(DktInput::Text(text.unwrap_or_default()));
            }
            KeyCode::Char('a') if ready => {
                if self.dkt_task().is_some_and(|t| t.attachments_allowed) {
                    self.dkt_input = Some(DktInput::Path("~/".into()));
                } else {
                    self.set_status("Ehhez a feladathoz nem lehet fájlt csatolni", true);
                }
            }
            KeyCode::Char('x') if ready => match self.dkt_selected_file() {
                Some((f, true)) => self.dkt_input = Some(DktInput::ConfirmDelete(f.clone())),
                _ => self.set_status("Csak a saját csatolmányod törölheted", true),
            },
            KeyCode::Char('b') if ready => self.dkt_input = Some(DktInput::ConfirmSubmit),
            _ => {}
        }
    }

    fn dkt_input_key(&mut self, key: KeyEvent) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let Some(input) = &mut self.dkt_input else { return };
        let multiline = matches!(input, DktInput::Text(_));
        match input {
            DktInput::ConfirmSubmit | DktInput::ConfirmDelete(_) => {
                let yes = matches!(key.code, KeyCode::Char('i' | 'I' | 'y' | 'Y') | KeyCode::Enter);
                match self.dkt_input.take() {
                    Some(DktInput::ConfirmSubmit) if yes => self.dkt_action(|c, kind, _, sub| async move {
                        c.dkt_submit(kind, sub).await.map(|_| "Beküldve".to_owned())
                    }),
                    Some(DktInput::ConfirmDelete(f)) if yes => self.dkt_action(move |c, kind, _, sub| async move {
                        c.dkt_delete_file(kind, sub, f.id).await.map(|_| format!("Törölve: {}", f.name))
                    }),
                    _ => {}
                }
            }
            // ponytail: append-only editing (no cursor movement); a real editor widget if people need it.
            DktInput::Text(text) | DktInput::Path(text) => match key.code {
                KeyCode::Esc => self.dkt_input = None,
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char('u') if ctrl => text.clear(),
                KeyCode::Char('s') if ctrl => self.dkt_finish_input(),
                KeyCode::Char(c) if !ctrl => text.push(c),
                KeyCode::Enter if multiline => text.push('\n'),
                KeyCode::Enter => self.dkt_finish_input(),
                _ => {}
            },
        }
    }

    fn dkt_finish_input(&mut self) {
        match self.dkt_input.take() {
            Some(DktInput::Text(text)) => {
                let html = models::to_html(text.trim_end());
                self.dkt_action(move |c, kind, _, sub| async move {
                    c.dkt_save_text(kind, sub, &html).await.map(|_| "Válasz elmentve (még nincs beküldve)".to_owned())
                });
            }
            Some(DktInput::Path(raw)) => {
                let path = match raw.trim().strip_prefix("~/") {
                    Some(rest) => dirs::home_dir().unwrap_or_default().join(rest),
                    None => std::path::PathBuf::from(raw.trim()),
                };
                if !path.is_file() {
                    self.set_status(format!("Nincs ilyen fájl: {}", path.display()), true);
                    self.dkt_input = Some(DktInput::Path(raw));
                    return;
                }
                self.dkt_action(move |c, kind, task, sub| async move {
                    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    c.dkt_attach(kind, task, sub, &path).await.map(|_| format!("Csatolva: {name}"))
                });
            }
            _ => {}
        }
    }

    /// Runs `f(client, kind, task id, submission id)` for the opened task, then reloads it.
    fn dkt_action<F, Fut>(&mut self, f: F)
    where
        F: FnOnce(KretaClient, DktKind, i64, i64) -> Fut,
        Fut: Future<Output = anyhow::Result<String>> + Send + 'static,
    {
        let (Some(c), Some(open)) = (self.client.clone(), &self.dkt_open) else { return };
        let Some(sub) = &open.submission else { return };
        let (key, sub_id) = (open.key, sub.id);
        let fut = f(c, key.0, key.1, sub_id);
        self.spawn(async move { Msg::DktDone(key, fut.await.map_err(|e| format!("{e:#}"))) });
    }

    fn dkt_download(&mut self) {
        let (Some(c), Some(open)) = (self.client.clone(), &self.dkt_open) else { return };
        let Some((file, own)) = self.dkt_selected_file() else { return };
        let (kind, task) = open.key;
        let api_path = match (own, &open.submission) {
            (false, _) => format!("/intezmenyek/tanulok/{}/{task}/fajlok/{}", kind.segment(), file.id),
            (true, Some(s)) => format!("/intezmenyek/tanulok/{}/beadasok/{}/fajlok/{}", kind.segment(), s.id, file.id),
            (true, None) => return,
        };
        let dir = dirs::download_dir().or_else(dirs::home_dir).unwrap_or_default();
        let target = unique_path(&dir, &file.name);
        self.spawn(async move {
            let res = async {
                let bytes = c.dkt_download(&api_path).await?;
                std::fs::write(&target, bytes)?;
                Ok::<_, anyhow::Error>(format!("Letöltve: {}", target.display()))
            };
            Msg::DktDone((kind, task), res.await.map_err(|e| format!("{e:#}")))
        });
    }
}

/// `dir/name`, or `dir/name (n).ext` if that already exists.
fn unique_path(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    let name = std::path::Path::new(name).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_owned(), format!(".{e}")),
        _ => (name.clone(), String::new()),
    };
    (0..)
        .map(|n| dir.join(if n == 0 { name.clone() } else { format!("{stem} ({n}){ext}") }))
        .find(|p| !p.exists())
        .unwrap()
}

#[cfg(test)]
mod tests {
    #[test]
    fn download_names_do_not_overwrite_or_escape() {
        let dir = std::env::temp_dir().join(format!("kreta-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.pdf"), "").unwrap();
        assert_eq!(super::unique_path(&dir, "a.pdf"), dir.join("a (1).pdf"));
        assert_eq!(super::unique_path(&dir, "../b"), dir.join("b"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
