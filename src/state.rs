//! The whole app's state, and everything that changes it.
//!
//! Rune re-runs the views when this changes. `portfolio_rs` runs on Tokio, so a change that
//! needs it goes through [`State::run`]: the work runs off the UI thread, and its result lands
//! here in `poll`.

use std::{
    collections::HashMap,
    fs,
    io::Read,
    mem,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        mpsc::{Receiver, Sender, channel},
    },
    time::{Duration, Instant},
};

use chrono::Local;
use portfolio_rs::{
    config::ThemeMode,
    doctor::WorkspaceHealth,
    mcp::dto::Finding,
    policy::Policy,
    position::parse_purchase_date,
    review::Review,
    simulate::RebalanceSimulation,
    state::{
        AllocationItemDto, AppConfigDto, CreatePositionRequest, CreatePurchaseRequest,
        GeneratedDocument, PerformanceDto, PortfolioSummaryDto, PositionDto, UpdatePositionRequest,
    },
    validate::ValidationReport,
};
use rune::{ClipboardContent, Color, FileDialogOptions, Live, LiveText, TextEdit, Tx, Waker};
use rune_kit::shell::PaneState;

use crate::{
    backend::{
        self, Backend, BackendResult, Briefing, History, OpenDocument, OpenedFolder, Period, Quote,
        Snapshot, WorkspaceField, WorkspaceProblem,
    },
    facts, format,
    intake::{
        self,
        apply::{self as intake_apply, Choice},
        reconcile::{self, Bought, Holding, Ledger},
        rules::SetAside,
        text::Sheet,
    },
    matters::MattersPage,
    outlook,
    records::Record,
    statement::{self, Change, Facts, Seen, Since, Statement},
    update::{self, Installed, Release, Updater},
};

/// How long a chart takes to draw itself in.
pub const DRAW_IN: f64 = 0.9;
/// How long a new plate takes to be set onto the wall and catch the light once.
pub const RECORD_ARRIVAL_FOR: f64 = 2.4;
/// How far (points) a page is pulled past its top before letting go refreshes the prices.
pub const PULL_TO_REFRESH: f32 = 72.0;
/// How far a holding's row slides on a phone to show its actions.
pub const SWIPE_ACTIONS: f32 = 152.0;

/// A page pulled down past its top on a phone, in live values, so the pull moves the door that
/// shows it without a re-render.
#[derive(Clone)]
pub struct Pull {
    pub distance: Live<f32>,
    /// 0 to 1 as the pull nears what refreshes.
    pub shown: Live<f32>,
    pub scale: Live<f32>,
}

impl Pull {
    fn new() -> Pull {
        Pull {
            distance: Live::new(0.0),
            shown: Live::new(0.0),
            scale: Live::new(0.6),
        }
    }

    /// The page's scroll offset, negative while it's pulled past its top.
    pub fn track(&self, offset: f32) {
        let distance = (-offset).max(0.0);
        let near = (distance / PULL_TO_REFRESH).min(1.0);
        self.distance.set(distance);
        self.shown.set(near);
        self.scale.set(0.6 + 0.4 * near);
    }

    /// Whether letting go now refreshes.
    pub fn past(&self) -> bool {
        self.distance.get() >= PULL_TO_REFRESH
    }
}

/// How far each holding's row is slid open on a phone, which its scroller reports, and the row a
/// finger moved last.
#[derive(Default)]
pub struct SwipeRows {
    pub offsets: HashMap<usize, f32>,
    pub last: Option<usize>,
}

pub type Swipes = Arc<Mutex<SwipeRows>>;

/// The key of a holding's sliding row on a phone.
pub fn swipe_key(id: usize) -> String {
    format!("swipe-{id}")
}
/// Refresh prices on returning to the app, if the last refresh is older than this.
const STALE_AFTER: Duration = Duration::from_secs(15 * 60);
/// How long the door's opening takes, as on the landing page.
pub const OPENING_FOR: f64 = 1.8;

/// The door's opening when a portfolio first shows: the landing page's sequence, played over the
/// page. The compositor draws it from these few numbers, so no view is rebuilt while it runs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Opening {
    /// When it started, on the runtime's clock.
    pub started: f64,
    /// The door's centre and radius at rest, in points. A centre x below zero means the window's
    /// middle, which is where a launch straight into a portfolio begins.
    pub center: [f32; 2],
    pub radius: f32,
}

const TOAST_FOR: Duration = Duration::from_millis(2600);
/// Longer, because the Undo beside it is worth a moment's thought.
const UNDO_FOR: Duration = Duration::from_secs(6);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page {
    Ask,
    Overview,
    Holdings,
    Allocation,
    Performance,
    Review,
    Rebalance,
    Policy,
    Documents,
    Briefing,
    Records,
    Health,
    Settings,
}

impl Page {
    /// Every page, in the order the sidebar lists them.
    pub const ALL: [Page; 13] = [
        Page::Ask,
        Page::Overview,
        Page::Holdings,
        Page::Allocation,
        Page::Performance,
        Page::Review,
        Page::Rebalance,
        Page::Policy,
        Page::Documents,
        Page::Briefing,
        Page::Records,
        Page::Health,
        Page::Settings,
    ];
    pub const PORTFOLIO: [Page; 4] = [
        Page::Overview,
        Page::Holdings,
        Page::Allocation,
        Page::Performance,
    ];
    pub const PLAN: [Page; 4] = [Page::Review, Page::Rebalance, Page::Policy, Page::Documents];
    pub const INSIGHTS: [Page; 3] = [Page::Briefing, Page::Records, Page::Health];
    /// The pages with a tab of their own on a phone. Everything else is under More.
    pub const TABS: [Page; 3] = [Page::Overview, Page::Holdings, Page::Performance];

    pub fn label(self) -> &'static str {
        match self {
            Page::Ask => "Counsel",
            Page::Overview => "Overview",
            Page::Holdings => "Holdings",
            Page::Allocation => "Allocation",
            Page::Performance => "Performance",
            Page::Review => "Review",
            Page::Rebalance => "Rebalance",
            Page::Policy => "Policy",
            Page::Documents => "Documents",
            Page::Briefing => "Briefing",
            Page::Records => "Records",
            Page::Health => "Data Health",
            Page::Settings => "Settings",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Page::Ask => "nav-ask",
            Page::Overview => "nav-overview",
            Page::Holdings => "nav-holdings",
            Page::Allocation => "nav-allocation",
            Page::Performance => "nav-performance",
            Page::Review => "nav-review",
            Page::Rebalance => "nav-rebalance",
            Page::Policy => "nav-policy",
            Page::Documents => "nav-documents",
            Page::Briefing => "nav-briefing",
            Page::Records => "nav-records",
            Page::Health => "nav-health",
            Page::Settings => "nav-settings",
        }
    }

    pub fn needs_workspace(self) -> bool {
        Self::PLAN.contains(&self)
    }

    /// Its digit with the main modifier, for the pages that have one. Records is reached through
    /// the sidebar and the command palette.
    pub fn shortcut(self) -> Option<char> {
        Some(match self {
            Page::Ask => return None,
            Page::Overview => '1',
            Page::Holdings => '2',
            Page::Allocation => '3',
            Page::Performance => '4',
            Page::Review => '5',
            Page::Rebalance => '6',
            Page::Policy => '7',
            Page::Documents => '8',
            Page::Briefing => '9',
            Page::Health => '0',
            Page::Records => return None,
            Page::Settings => ',',
        })
    }

    pub fn from_shortcut(key: char) -> Option<Page> {
        Self::PORTFOLIO
            .into_iter()
            .chain(Self::PLAN)
            .chain(Self::INSIGHTS)
            .chain([Page::Settings])
            .find(|page| page.shortcut() == Some(key))
    }

    /// A page by the name a block or a prompt uses: "rebalance", "Data Health".
    pub fn from_name(name: &str) -> Option<Page> {
        let name = name.trim().to_lowercase().replace([' ', '_'], "-");
        Self::ALL
            .into_iter()
            .filter(|page| *page != Page::Ask)
            .find(|page| page.label().to_lowercase().replace(' ', "-") == name)
            .or(match name.as_str() {
                "health" | "data-health" => Some(Page::Health),
                "docs" => Some(Page::Documents),
                "settings" | "preferences" => Some(Page::Settings),
                // Counsel is reached only through the AI switch, never by name.
                _ => None,
            })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SortBy {
    Name,
    Class,
    Value,
    Pnl,
    Day,
    /// How much of the portfolio's move today came from the holding.
    Impact,
}

/// A span measured on the value chart. The band and the readout are live, so a drag does not
/// rebuild the view on every move. `span` is what stays after the pointer lifts.
pub struct ChartMeasure {
    pub span: Option<(usize, usize)>,
    /// Set for the gesture, so hover doesn't rebuild the view underneath it. The view doesn't read it.
    pub dragging: bool,
    pub band: Live<[f32; 4]>,
    pub shown: Live<f32>,
    pub pin: Live<[f32; 2]>,
    pub ink: Live<Color>,
    pub dates: LiveText,
    pub change: LiveText,
    pub detail: LiveText,
}

impl Default for ChartMeasure {
    fn default() -> Self {
        Self::new()
    }
}

impl ChartMeasure {
    pub fn new() -> Self {
        Self {
            span: None,
            dragging: false,
            band: Live::new([0.0, 0.0, 0.0, 0.0]),
            shown: Live::new(0.0),
            pin: Live::new([0.0, 0.0]),
            ink: Live::new(Color::TRANSPARENT),
            dates: LiveText::new(""),
            change: LiveText::new(""),
            detail: LiveText::new(""),
        }
    }

    pub fn clear(&mut self) {
        self.span = None;
        self.dragging = false;
        self.shown.set(0.0);
    }
}

/// Data a page fetches when it opens. A failed reload keeps the last result.
pub struct Loadable<T> {
    pub data: Option<T>,
    pub loading: bool,
    pub error: Option<String>,
}

impl<T> Default for Loadable<T> {
    fn default() -> Self {
        Self {
            data: None,
            loading: false,
            error: None,
        }
    }
}

impl<T> Loadable<T> {
    fn finish(&mut self, result: BackendResult<T>) {
        self.loading = false;
        match result {
            Ok(data) => {
                self.data = Some(data);
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
    }
}

/// The add/edit position form.
pub struct PositionForm {
    pub existing: Option<usize>,
    /// Purchases on the position being edited. If it has any, their total is its amount.
    pub purchases: usize,
    pub name: TextEdit,
    pub ticker: TextEdit,
    pub asset_class: TextEdit,
    pub amount: TextEdit,
    pub quantity: TextEdit,
    pub price: TextEdit,
    pub error: Option<FieldError>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FormField {
    Amount,
    Quantity,
    Price,
}

impl FormField {
    fn label(self) -> &'static str {
        match self {
            FormField::Amount => "Amount",
            FormField::Quantity => "Quantity",
            FormField::Price => "Price",
        }
    }
}

/// What's wrong with a form, and which field to mark.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct FieldError {
    pub field: FormField,
    pub message: String,
}

impl PositionForm {
    fn new(existing: Option<&PositionDto>) -> PositionForm {
        let edit = |text: String| TextEdit::new(&text);
        let mut name = edit(existing.and_then(|p| p.name.clone()).unwrap_or_default());
        name.focused = true;
        PositionForm {
            existing: existing.map(|p| p.id),
            purchases: existing.map_or(0, |p| p.purchases.len()),
            name,
            ticker: edit(existing.and_then(|p| p.ticker.clone()).unwrap_or_default()),
            asset_class: edit(
                // As the policy templates spell it: Review matches asset classes by exact name.
                existing.map_or_else(|| "Stocks".to_string(), |p| p.asset_class.clone()),
            ),
            amount: edit(existing.map_or_else(|| "0".to_string(), |p| editable_number(p.amount))),
            quantity: TextEdit::new(""),
            price: TextEdit::new(""),
            error: None,
        }
    }

    fn number(&self, field: FormField) -> Result<Option<f64>, FieldError> {
        let text = match field {
            FormField::Amount => &self.amount.text,
            FormField::Quantity => &self.quantity.text,
            FormField::Price => &self.price.text,
        };
        let label = field.label();
        parse_number(text).map_err(|error| FieldError {
            field,
            message: match error {
                BadNumber::NotANumber => format!(
                    "{label} \"{}\" isn't a number. Use digits, like 1234.50, without a currency symbol.",
                    text.trim()
                ),
                BadNumber::Ambiguous { thousands, decimal } => format!(
                    "{label} \"{}\" could mean {thousands} or {decimal}. Write {thousands}, or {decimal}0 for the smaller number.",
                    text.trim()
                ),
            },
        })
    }

    /// A purchase can't have a negative quantity or price.
    fn purchase_number(&self, field: FormField) -> Result<Option<f64>, FieldError> {
        match self.number(field)? {
            Some(number) if number < 0.0 => Err(FieldError {
                field,
                message: format!("{} can't be negative.", field.label()),
            }),
            number => Ok(number),
        }
    }

    /// `portfolio_rs` takes the amount from the purchases, so an edit to it would have no effect.
    pub fn amount_from_purchases(&self) -> bool {
        self.purchases > 0
    }

    /// Amount, quantity and price. Quantity and price only exist on a new position.
    fn numbers(&self) -> Result<(f64, Option<f64>, Option<f64>), FieldError> {
        let amount = self.number(FormField::Amount)?.ok_or(FieldError {
            field: FormField::Amount,
            message: "Amount is required.".to_string(),
        })?;
        if self.existing.is_some() {
            return Ok((amount, None, None));
        }
        Ok((
            amount,
            self.purchase_number(FormField::Quantity)?,
            self.purchase_number(FormField::Price)?,
        ))
    }
}

/// What the owner did with one change a broker's file proposes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Decision {
    /// Still to decide.
    Pending,
    /// Recorded.
    Accepted,
    /// Not taken.
    Left,
}

/// A broker's file, read and compared with the positions: what it asks for, or why it can't be
/// used. The review sheet is drawn from this and nothing else.
pub struct IntakeReview {
    /// The file's name, as the owner knows it.
    pub file: String,
    /// The rows it was read from, so each change can show the file's own line.
    pub sheet: Option<Sheet>,
    /// What the file means for the record. `None` when it can't be read.
    pub ledger: Option<Ledger>,
    /// Why the file can't be used, in plain words.
    pub problem: Option<String>,
    /// One decision per proposal in `ledger`.
    pub decided: Vec<Decision>,
    /// The lines the reader set aside, and why. Nothing is recorded from them.
    pub aside: Vec<SetAside>,
    /// Which sheet this is, so an undo only puts back rows of the sheet that took them.
    pub serial: u64,
    /// A change is being written, so a second press mustn't start another.
    pub busy: bool,
}

impl IntakeReview {
    fn problem(file: String, why: String) -> IntakeReview {
        IntakeReview {
            file,
            sheet: None,
            ledger: None,
            problem: Some(why),
            decided: Vec::new(),
            aside: Vec::new(),
            serial: 0,
            busy: false,
        }
    }
}

/// The positions as they were before an import, so the toast's Undo can put them back.
pub struct IntakeUndo {
    /// The positions before the import.
    json: String,
    /// The positions as the import left them. The undo only applies while they still are.
    left: String,
    dirty: bool,
    /// The sheet it took proposals from, and which, to put them back to undecided.
    serial: u64,
    taken: Vec<usize>,
}

/// The New Workspace form.
pub struct NewWorkspaceForm {
    pub name: TextEdit,
    pub location: TextEdit,
    /// Copy the positions of the open file, when there is one to copy.
    pub keep_positions: bool,
    pub problem: Option<WorkspaceProblem>,
    /// Creating one is under way, so a second press mustn't start another.
    pub busy: bool,
}

/// Replacing the open portfolio, held until unsaved edits are saved or dropped.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum PendingOpen {
    /// Show the positions-file dialog.
    File,
    /// Show the workspace dialog.
    Workspace,
    /// Open this file, or this folder as a workspace.
    Path(String),
    /// Back to the welcome screen.
    Close,
    /// Create the workspace the open form describes.
    CreateWorkspace,
    /// Turn this existing folder into a workspace and open it.
    StartIn(String),
    /// Read the file again from disk.
    Reload,
    /// Finish launching: the command line, or the portfolio remembered from last time.
    Startup,
}

/// The chosen folder is not a workspace. Shown instead of whatever was open, until they decide.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct FolderPrompt {
    pub dir: String,
    pub empty: bool,
    pub error: Option<String>,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Confirm {
    Delete {
        id: usize,
        name: String,
    },
    Quit,
    /// Save, drop, or keep the edits before [`PendingOpen`] replaces the portfolio.
    Unsaved(PendingOpen),
}

/// What the command palette can do.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Go(Page),
    Reveal(usize),
    Refresh,
    Save,
    OpenFile,
    OpenWorkspace,
    NewWorkspace,
    Guide,
    Privacy,
    Theme,
    Sidebar,
    AddPosition,
    Import,
    CopyBriefing,
    CheckForUpdates,
    /// Ask Counsel this question, from the palette.
    Ask(String),
    Close,
}

pub struct Palette {
    pub query: TextEdit,
    pub selected: usize,
}

/// The one-time question before a question goes to a provider the owner hasn't allowed yet.
pub struct Consent {
    /// The question, to put back if they change their mind.
    pub question: String,
    /// The request as it will go, so nothing is rebuilt after they say yes.
    pub request: crate::ask::Request,
    pub model: String,
    pub host: String,
    /// The exact body: what "Show exactly what is sent" shows.
    pub body: String,
    pub show: bool,
    /// Drops the request if the prompt is abandoned.
    pub cancel: tokio::sync::oneshot::Sender<()>,
}

pub struct SettingsForm {
    pub currency: TextEdit,
    pub provider_url: TextEdit,
    pub api_key: TextEdit,
    pub model: TextEdit,
    pub message: Option<String>,
    pub error: Option<String>,
}

/// What the plan on the Rebalance page follows.
#[derive(Clone, Debug, PartialEq)]
pub enum RebalancePlan {
    /// Every class part of the way from what it holds toward its target, at
    /// [`RebalancePage::fraction`].
    Blend,
    /// Set by hand, one class against cash. `names` says which classes `values` belong to,
    /// so a portfolio that changed under the plan isn't read against the wrong classes.
    Adjusted {
        names: Vec<String>,
        values: Vec<f64>,
    },
    /// New money, or a withdrawal, placed by buying or selling only.
    Flow(f64),
}

/// The plan being played with on the Rebalance page. Live values move the rows and the bars
/// without rebuilding the view; the view must not read `step`, `painted` or `press_values`.
pub struct RebalancePage {
    pub plan: RebalancePlan,
    /// Where the blend slider sits, 0 to 1. Kept while a row is adjusted by hand, so Reset
    /// comes back to it.
    pub fraction: f64,
    /// New money, or a withdrawal. Parsed with [`parse_number`].
    pub amount: TextEdit,
    pub amount_error: Option<String>,
    /// A pointer is on the slider or a row's thumb. Everything follows it on a quicker spring.
    pub dragging: bool,
    /// The controls have been measured, so their thumbs can follow live values.
    pub placed: bool,
    /// The widths of the slider, one row's track, and the plot bar, in points.
    pub rail_width: f32,
    pub rail_height: f32,
    pub track_width: f32,
    pub bar_width: f32,
    /// The plan's values when a drag started, and the share it started at for a row.
    pub press_values: Vec<f64>,
    pub press_at: f64,
    /// The row the pointer took, if it took one.
    pub row: Option<usize>,
    /// The grain the figures last committed at, so a drag rebuilds the view only when what
    /// it shows would change.
    pub step: i64,
    /// What the controls last drew, so a change from anywhere else glides them there.
    pub painted: u64,
    /// The slider's filled part and its thumb.
    pub rail_fill: Live<[f32; 4]>,
    pub rail_thumb: Live<[f32; 4]>,
    /// Each row's thumb, today's slice of the plot and the plan's.
    pub thumbs: Vec<Live<[f32; 2]>>,
    pub ghosts: Vec<Live<[f32; 4]>>,
    pub bars: Vec<Live<[f32; 4]>>,
}

impl RebalancePage {
    fn new() -> Self {
        Self {
            plan: RebalancePlan::Blend,
            fraction: 0.0,
            amount: TextEdit::new(""),
            amount_error: None,
            dragging: false,
            placed: false,
            rail_width: 0.0,
            rail_height: 0.0,
            track_width: 0.0,
            bar_width: 0.0,
            press_values: Vec::new(),
            press_at: 0.0,
            row: None,
            step: 0,
            painted: 0,
            rail_fill: Live::new([0.0; 4]),
            rail_thumb: Live::new([0.0; 4]),
            thumbs: Vec::new(),
            ghosts: Vec::new(),
            bars: Vec::new(),
        }
    }

    /// Live values for at least `count` classes. The ones there are keep their place.
    pub fn reserve(&mut self, count: usize) {
        if self.thumbs.len() < count {
            self.thumbs.resize_with(count, || Live::new([0.0; 2]));
            self.ghosts.resize_with(count, || Live::new([0.0; 4]));
            self.bars.resize_with(count, || Live::new([0.0; 4]));
        }
    }
}

pub struct PolicyPage {
    pub policy: Option<Policy>,
    pub editor: TextEdit,
    pub loading: bool,
    pub message: Option<String>,
    pub error: Option<String>,
}

/// The Performance page's outlook: how far out to look, what is added every month, and the
/// goal the owner is aiming at. The assumptions come from the policy, or from `outlook`'s
/// table when it has none.
pub struct OutlookPage {
    pub years: u32,
    pub monthly: f64,
    pub goal: TextEdit,
    /// The goal once it reads as a number, so a view never parses text.
    pub goal_amount: Option<f64>,
    pub assumptions: outlook::Assumptions,
    /// How far the biggest class is assumed to fall in year 2, in percent. 0 is no fall.
    pub shock: u32,
    /// The fan for these inputs, computed when they change rather than in the view.
    pub simulated: outlook::Outlook,
}

impl OutlookPage {
    /// The falls the page offers, in percent. The first is none.
    pub const SHOCKS: [u32; 4] = [0, 20, 30, 50];
    /// The year the fall happens in.
    pub const SHOCK_YEAR: u32 = 2;
}

impl OutlookPage {
    fn new() -> Self {
        Self {
            years: 10,
            monthly: 500.0,
            goal: TextEdit::new(""),
            goal_amount: None,
            assumptions: outlook::Assumptions::default(),
            shock: 0,
            simulated: outlook::Outlook::default(),
        }
    }
}

pub struct DocumentsPage {
    pub title: TextEdit,
    pub generated: Option<GeneratedDocument>,
    pub loading: bool,
    pub message: Option<String>,
    pub error: Option<String>,
}

/// How far installing an update has got.
#[derive(Clone, PartialEq, Debug)]
pub enum UpdatePhase {
    Idle,
    Installing,
    /// The new version is in place, and starts on the next launch.
    Installed,
    /// A verified package is here, for someone with the rights to install it.
    Saved(PathBuf),
    Failed(String),
}

pub struct Updates {
    pub updater: Updater,
    /// The newest release this copy could move to.
    pub available: Option<Release>,
    /// Asked not to hear about it again until the next launch.
    pub dismissed: bool,
    pub dialog: bool,
    pub phase: UpdatePhase,
    pub checking: bool,
    /// Nobody asked for the check that's running, so it only speaks up about a new version.
    pub check_is_quiet: bool,
    /// The update worked, but the restart didn't.
    pub restart_error: Option<String>,
}

type Job = Box<dyn FnOnce(&mut State) + Send>;

/// What a picker is for: an existing file, or an existing folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PickKind {
    File,
    Folder,
}

/// What to do with a picked path.
type PickThen = Box<dyn FnOnce(&mut State, String)>;

/// A question for the platform's own picker, where it shows one in place of Rune's dialogs (iOS,
/// whose embedded views can't show those). The platform answers with [`State::picked`].
pub struct Pick {
    pub kind: PickKind,
    pub title: String,
    asked: bool,
    then: PickThen,
}

pub struct State {
    pub backend: Backend,
    /// Whether AI features are on: Counsel, its questions, and the provider. Off until the owner
    /// turns them on; the saved choice is read at startup.
    pub ai: bool,
    jobs_tx: Sender<Job>,
    jobs_rx: Receiver<Job>,
    pending: usize,
    /// Work landed outside `poll`, so the next `poll` must report a change.
    settled: bool,
    waker: Option<Waker>,
    /// Reopens the window after a close with unsaved changes.
    pub reopen: Option<Box<dyn Fn() + Send + Sync>>,
    initial_file: Option<String>,
    started: bool,

    // What's open.
    pub config: Option<AppConfigDto>,
    pub open: OpenDocument,
    pub summary: Option<PortfolioSummaryDto>,
    pub positions: Vec<PositionDto>,
    /// What [`Self::positions`] leaves out, at the index that is the position's id.
    pub quotes: Vec<Quote>,
    pub allocation: Vec<AllocationItemDto>,
    pub performance: Option<PerformanceDto>,
    pub findings: Vec<Finding>,
    /// connected | partial | offline | fixture
    pub network: String,
    pub has_policy: bool,
    /// Position changes not written to disk yet.
    pub dirty: bool,
    pub loading: bool,
    pub starting: bool,
    pub error: Option<String>,
    pub updated_at: Option<String>,
    /// How many times prices have landed, to mark the moment on screen.
    pub price_updates: u64,
    /// One full turn when a portfolio's door first appears: as it opens, or on its own when the
    /// app opened straight into a portfolio. Not a price refresh, and not replayed by one.
    pub door_arrivals: u64,
    /// The compositor draws this window, so views paint the door with the shader rather than the
    /// picture. The compositor sets it on the first frame it renders: false in tests, which never
    /// draw, and on iOS, which keeps the picture.
    pub shaders: bool,
    /// Something is being composed for the owner: the sidebar's door turns its tumblers slowly
    /// and breathes until this goes false, and then settles as it does after a refresh. Another
    /// part of the app sets it; it is false by default.
    pub door_busy: bool,
    /// How far the owner has turned a door's dial by hand, in radians, on top of the turns that
    /// refreshes and arrivals have made. It stays where it was left.
    pub dial_hand: f32,
    /// While a door is being dragged, the pointer's last angle around its centre, so each move
    /// adds the short way round.
    pub dial_drag: Option<f32>,
    /// Where the sidebar's (or the phone's) mark was last laid out, so a refresh's pulse of
    /// light can leave it.
    pub door_mark: Option<[f32; 4]>,
    /// When the last refresh landed on the animation clock, so one pulse crosses the page.
    pub pulse_started: Option<f64>,
    /// When the total first beat its record today, so light runs along it once.
    pub high_flourish: Option<f64>,
    /// The day the record was celebrated, so it happens once a day and not on every visit.
    high_day: Option<chrono::NaiveDate>,
    /// The view has been built since `shaders` turned true.
    shader_view: bool,
    /// The opening has played for the portfolio now open: it never replays on a refresh or a page
    /// change.
    opening_seen: bool,
    /// The opening door is waived for this whole run, including while no portfolio is open yet.
    /// A recording that should start on the page sets this. The running app never does.
    opening_waived: bool,
    /// The door's opening, while it is playing.
    pub opening: Option<Opening>,
    /// Show the welcome screen until this time even with a portfolio open, so a scene can paint
    /// the large door before the shell mounts and the door opens over it. `None` in the running
    /// app.
    pub hold_welcome_until: Option<f64>,
    /// Where the welcome screen's door was last laid out, in window points: where the opening
    /// starts when a portfolio opens from the welcome screen.
    pub welcome_door: Option<[f32; 4]>,
    /// The welcome screen was showing at the last poll.
    welcome_showing: bool,
    /// What the last refresh moved: each position (by id) whose price changed, and by how much,
    /// as a fraction. Empty when it moved nothing.
    pub price_moves: Vec<(usize, f64)>,
    refreshed: Option<Instant>,

    // The window.
    pub page: Page,
    /// The page before this one, so the way between them can show which way the owner went.
    pub previous_page: Page,
    /// The phone layout: a tab bar instead of the sidebar, one column, the details in place of the
    /// table. The platform decides (on iOS, UIKit's horizontal size class), not the window's width.
    pub compact: bool,
    /// In the phone layout, the More tab's list of pages is showing instead of a page.
    pub more: bool,
    /// Quarter turns of the door in the phone's top bar. Four seal the vault.
    pub door_turns: u32,
    /// A page pulled past its top on a phone, and whether letting go started the refresh running.
    pub pull: Pull,
    pub pull_refreshing: bool,
    /// Holdings' rows slid open on a phone to show their actions.
    pub swipes: Swipes,
    /// Whether opening the app asks for Face ID first: `None` where there's no such lock.
    pub lock: Option<bool>,
    /// What the platform calls its lock: "Face ID", "Touch ID" or "Passcode".
    pub lock_name: String,
    /// A software keyboard covers the bottom of the screen: the phone layout hides its tab bar.
    pub keyboard: bool,
    /// The platform shows its own picker for files and folders: see [`Pick`].
    pub platform_picker: bool,
    pub pick: Option<Pick>,
    pub privacy: bool,
    pub sidebar: PaneState,
    pub inspector: PaneState,
    pub drop_hover: bool,
    pub palette: Option<Palette>,
    pub form: Option<PositionForm>,
    /// A broker's file waiting for the owner's approval.
    pub intake: Option<IntakeReview>,
    /// The imports whose Undo is offered, oldest first. The last is undone first.
    pub intake_undo: Vec<IntakeUndo>,
    /// Counts the sheets opened, so an undo knows which sheet's rows it put back.
    intake_serial: u64,
    pub new_workspace: Option<NewWorkspaceForm>,
    pub guide: bool,
    /// Set when a folder was opened and it is not a workspace. The previous portfolio stays in
    /// memory, and is not drawn, until this is cleared.
    pub folder_prompt: Option<FolderPrompt>,
    pub confirm: Option<Confirm>,
    /// Runs once a save or a revert of unsaved edits has finished.
    resume: Option<PendingOpen>,
    pub toast: Option<(String, Instant)>,
    toast_armed: bool,
    title_shown: Option<String>,
    quit_requested: bool,

    // Charts.
    pub now: f64,
    pub draw_started: f64,
    restart_draw: bool,
    pub period: Period,
    pub history: Option<History>,
    pub history_error: Option<String>,
    /// The newest request. Answers to older ones are for a period nobody is looking at.
    history_request: u64,
    pub chart_hover: Option<f32>,
    /// The chart's point nearest the pointer or finger, for a tick as it passes each one.
    pub chart_point: Option<usize>,
    /// A span dragged out on the value chart, kept until dismissed.
    pub measure: ChartMeasure,
    pub donut_hover: Option<usize>,

    // Pages.
    pub search: TextEdit,
    /// Holdings drawn as a treemap instead of the table.
    pub holdings_map: bool,
    pub sort: SortBy,
    pub ascending: bool,
    pub selected: Option<usize>,
    pub review: Loadable<Review>,
    pub simulation: Loadable<RebalanceSimulation>,
    /// The allocation the Rebalance page is being played with.
    pub rebalance: RebalancePage,
    /// The Performance page's fan: its horizon, its monthly amount and its goal.
    pub outlook: OutlookPage,
    pub briefing: Loadable<Briefing>,
    /// The records room's wall, newest plate first.
    pub records: Loadable<Vec<Record>>,
    /// Plates the owner hasn't been shown yet: the sidebar's small mark.
    pub records_unseen: usize,
    /// The plate whose arrival is being shown, and when it started.
    pub record_arrival: Option<(String, f64)>,
    /// The plate opened on the Records page.
    pub record_plate: Option<String>,
    pub validation: Loadable<ValidationReport>,
    pub doctor: Loadable<WorkspaceHealth>,
    pub policy: PolicyPage,
    pub documents: DocumentsPage,
    /// What the bank has prepared for signature, and what was decided.
    pub matters: MattersPage,
    pub settings: SettingsForm,
    pub has_api_key: bool,
    pub updates: Updates,
    /// The session's Counsel conversation, and the model answering it.
    pub ask: crate::ask::Conversation,
    /// What the model has sent so far, read on the UI thread.
    ask_events: Receiver<crate::ask::Event>,
    ask_events_tx: Sender<crate::ask::Event>,
    /// The model that answers questions.
    pub model: Arc<dyn crate::ask::Model>,
    /// A question waiting for the owner's yes before it leaves the machine.
    pub consent: Option<Consent>,
    /// Frames still to rebuild after an answer finished, so measured blocks settle.
    ask_settle: u8,

    // Since the last look.
    /// The portfolio this session's look was noted for, so reopening it doesn't count again.
    seen_for: Option<String>,
    /// When the owner last looked before this time: `None` until it's known.
    pub since: Option<Since>,
    /// The portfolio since then, from the stored valuations.
    pub change: Option<Change>,
    /// Where the owner is in time: today, or a recorded day in the past.
    pub time: crate::time::Time,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum BadNumber {
    NotANumber,
    /// `1.000` is one to some readers and a thousand to others. Holds both readings.
    Ambiguous {
        thousands: String,
        decimal: String,
    },
}

/// Long lines broken at spaces, so a request reads as a page rather than one endless line.
fn wrap_lines(text: &str, width: usize) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let mut at = 0;
        let mut rest = line;
        while rest.chars().count() > width {
            let cut = rest
                .char_indices()
                .take(width + 1)
                .filter(|(_, character)| *character == ' ')
                .map(|(index, _)| index)
                .last()
                .unwrap_or_else(|| {
                    rest.char_indices()
                        .nth(width)
                        .map_or(rest.len(), |(index, _)| index)
                });
            out.push_str(&rest[..cut]);
            out.push('\n');
            rest = rest[cut..].trim_start();
            at += 1;
            if at > 10_000 {
                break;
            }
        }
        out.push_str(rest);
        out.push('\n');
    }
    out
}

/// Marks that only ever separate thousands: `1 000`, `1'000`, and the spaces locales format with.
fn is_group_mark(mark: char) -> bool {
    matches!(mark, ' ' | '\u{a0}' | '\u{202f}' | '\'' | '\u{2019}')
}

/// A blank field is `None`; anything else must be a finite number, in digits.
///
/// Both `.` and `,` work as the decimal mark, because the app can't know which one someone means.
/// This is financial data, so a mark is only ever read one way when no other reading is possible:
///
/// - With two different marks, the last one is the decimal: `1,000.50` and `1.000,50`.
/// - A mark that repeats separates thousands: `1.000.000`. So does a space or an apostrophe.
/// - A lone `.` or `,` is the decimal, like `1,5`, `0.125` or `1234.567`, unless exactly three
///   digits follow up to three others. `1.000` and `12,345` could each be off by a thousand, so
///   those are refused rather than guessed. Leading zeros don't count: the form's default `0` can
///   turn a typed `1.000` into `01.000`.
pub fn parse_number(text: &str) -> Result<Option<f64>, BadNumber> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    let (sign, body) = match text.strip_prefix('-') {
        Some(body) => ("-", body),
        None => ("", text.strip_prefix('+').unwrap_or(text)),
    };
    let marks: Vec<char> = body.chars().filter(|c| !c.is_ascii_digit()).collect();
    let is_mark = |mark: &char| matches!(mark, '.' | ',') || is_group_mark(*mark);
    if !body.contains(|c: char| c.is_ascii_digit()) || !marks.iter().all(is_mark) {
        return Err(BadNumber::NotANumber);
    }

    let decimal = match marks.as_slice() {
        [] => None,
        [only] => (!is_group_mark(*only)).then_some(*only),
        [first, .., last] => (first != last).then_some(*last),
    };
    if decimal.is_some_and(is_group_mark) {
        return Err(BadNumber::NotANumber);
    }
    let (whole, fraction) = decimal
        .and_then(|mark| body.rsplit_once(mark))
        .unwrap_or((body, ""));

    // Whatever is left in the whole part separates groups of three, and is one kind of mark.
    let mut group_marks = whole.chars().filter(|c| !c.is_ascii_digit());
    let digits = match group_marks.next() {
        None => whole.to_string(),
        Some(mark) => {
            let mut groups = whole.split(mark);
            let first = groups.next().unwrap_or_default();
            let well_formed = group_marks.all(|other| other == mark)
                && !first.is_empty()
                && first.trim_start_matches('0').len() <= 3
                && groups.all(|group| group.len() == 3);
            if !well_formed {
                return Err(BadNumber::NotANumber);
            }
            whole.chars().filter(char::is_ascii_digit).collect()
        }
    };
    let digits = digits.trim_start_matches('0');

    if marks.len() == 1 && fraction.len() == 3 && (1..=3).contains(&digits.len()) {
        return Err(BadNumber::Ambiguous {
            thousands: format!("{sign}{digits}{fraction}"),
            decimal: format!("{sign}{digits}.{fraction}"),
        });
    }
    match format!("{sign}0{digits}.{fraction}0").parse::<f64>() {
        Ok(number) if number.is_finite() => Ok(Some(number)),
        _ => Err(BadNumber::NotANumber),
    }
}

/// A number as the form shows it, so that [`parse_number`] reads back exactly that number.
fn editable_number(number: f64) -> String {
    let text = number.to_string();
    match parse_number(&text) {
        // An extra digit takes `12.345` out of the range that could mean thousands.
        Err(BadNumber::Ambiguous { .. }) => text + "0",
        _ => text,
    }
}

/// Whether applying `request` would leave `position` any different.
fn changes(request: &UpdatePositionRequest, position: &PositionDto) -> bool {
    request
        .name
        .as_ref()
        .is_some_and(|name| position.name.as_ref() != Some(name))
        || request
            .ticker
            .as_ref()
            .is_some_and(|ticker| position.ticker.as_ref() != Some(ticker))
        || request
            .asset_class
            .as_ref()
            .is_some_and(|class| *class != position.asset_class)
        || request
            .amount
            .is_some_and(|amount| amount != position.amount)
}

fn text_or_none(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

impl State {
    pub fn new(backend: Backend, initial_file: Option<String>) -> State {
        let (jobs_tx, jobs_rx) = channel();
        let (ask_events_tx, ask_events) = channel();
        let ai = backend.ai_features();
        State {
            ai,
            backend,
            jobs_tx,
            jobs_rx,
            pending: 0,
            settled: false,
            waker: None,
            reopen: None,
            initial_file,
            started: false,
            config: None,
            open: OpenDocument::default(),
            summary: None,
            positions: Vec::new(),
            quotes: Vec::new(),
            allocation: Vec::new(),
            performance: None,
            findings: Vec::new(),
            network: String::new(),
            has_policy: false,
            dirty: false,
            loading: false,
            starting: true,
            error: None,
            updated_at: None,
            price_updates: 0,
            door_arrivals: 0,
            shaders: false,
            door_busy: false,
            dial_hand: 0.0,
            dial_drag: None,
            door_mark: None,
            pulse_started: None,
            high_flourish: None,
            high_day: None,
            shader_view: false,
            opening_seen: false,
            opening_waived: false,
            opening: None,
            hold_welcome_until: None,
            welcome_door: None,
            welcome_showing: false,
            price_moves: Vec::new(),
            refreshed: None,
            page: Page::Overview,
            previous_page: Page::Overview,
            compact: false,
            more: false,
            door_turns: 0,
            pull: Pull::new(),
            pull_refreshing: false,
            swipes: Swipes::default(),
            lock: None,
            lock_name: String::new(),
            keyboard: false,
            platform_picker: false,
            pick: None,
            privacy: false,
            sidebar: PaneState::new(224.0).range(170.0, 340.0),
            inspector: PaneState::new(320.0).range(260.0, 460.0).collapsed(),
            drop_hover: false,
            palette: None,
            form: None,
            intake: None,
            intake_undo: Vec::new(),
            intake_serial: 0,
            new_workspace: None,
            guide: false,
            folder_prompt: None,
            confirm: None,
            resume: None,
            toast: None,
            toast_armed: false,
            title_shown: None,
            quit_requested: false,
            now: 0.0,
            draw_started: f64::NEG_INFINITY,
            restart_draw: false,
            period: Period::default(),
            history: None,
            history_error: None,
            history_request: 0,
            chart_hover: None,
            chart_point: None,
            measure: ChartMeasure::new(),
            donut_hover: None,
            search: TextEdit::new(""),
            holdings_map: false,
            sort: SortBy::Value,
            ascending: false,
            selected: None,
            review: Loadable::default(),
            simulation: Loadable::default(),
            rebalance: RebalancePage::new(),
            outlook: OutlookPage::new(),
            briefing: Loadable::default(),
            records: Loadable::default(),
            records_unseen: 0,
            record_arrival: None,
            record_plate: None,
            validation: Loadable::default(),
            doctor: Loadable::default(),
            policy: PolicyPage {
                policy: None,
                editor: TextEdit::new(""),
                loading: false,
                message: None,
                error: None,
            },
            documents: DocumentsPage {
                title: TextEdit::new(""),
                generated: None,
                loading: false,
                message: None,
                error: None,
            },
            matters: MattersPage::default(),
            settings: SettingsForm {
                currency: TextEdit::new(""),
                provider_url: TextEdit::new(""),
                api_key: TextEdit::new("").secure(),
                model: TextEdit::new(""),
                message: None,
                error: None,
            },
            has_api_key: false,
            ask: crate::ask::Conversation::new(),
            ask_events,
            ask_events_tx,
            model: Arc::new(crate::ask::Builtin),
            consent: None,
            ask_settle: 0,
            updates: Updates {
                updater: Updater::disabled(),
                available: None,
                dismissed: false,
                dialog: false,
                phase: UpdatePhase::Idle,
                checking: false,
                check_is_quiet: false,
                restart_error: None,
            },
            seen_for: None,
            since: None,
            change: None,
            time: crate::time::Time::default(),
        }
    }

    /// Off by default, so only the app itself ever reaches GitHub or replaces anything.
    pub fn with_updater(mut self, updater: Updater) -> State {
        self.updates.updater = updater;
        self
    }

    pub fn set_waker(&mut self, waker: Waker) {
        self.waker = Some(waker);
    }

    // --- Running work off the UI thread ---

    pub(crate) fn run<T, F>(
        &mut self,
        work: impl FnOnce(Backend) -> F,
        done: impl FnOnce(&mut State, BackendResult<T>) + Send + 'static,
    ) where
        T: Send + 'static,
        F: Future<Output = BackendResult<T>> + Send + 'static,
    {
        self.pending += 1;
        let backend = self.backend.clone();
        let task = backend.run(work(backend.clone()));
        let jobs = self.jobs_tx.clone();
        let waker = self.waker.clone();
        backend.spawn(async move {
            let result = task.await;
            // The window may be gone by now, and then nobody wants the answer.
            let _ = jobs.send(Box::new(move |state: &mut State| done(state, result)));
            if let Some(waker) = waker {
                waker();
            }
        });
    }

    /// Apply finished work. True when any landed.
    pub fn drain(&mut self) -> bool {
        let mut landed = false;
        while let Ok(job) = self.jobs_rx.try_recv() {
            self.pending -= 1;
            job(self);
            landed = true;
        }
        landed
    }

    /// Wait for all work in flight, for headless runs that need the result now.
    pub fn settle(&mut self) {
        while self.pending > 0 {
            match self.jobs_rx.recv_timeout(Duration::from_secs(30)) {
                Ok(job) => {
                    self.pending -= 1;
                    job(self);
                    self.settled = true;
                }
                Err(_) => break,
            }
        }
        if self.settled {
            crate::view::rebalance::reserve(self);
        }
    }

    /// Runs at the start of every frame. True when something on screen changed.
    pub fn poll(&mut self, now: f64, tx: &mut Tx) -> bool {
        self.now = now;
        let from_welcome = self.welcome_showing;
        crate::view::rebalance::sync(self);
        let mut changed = self.drain() || mem::take(&mut self.settled);
        if changed {
            crate::view::rebalance::reserve(self);
        }
        changed |= self.drain_ask();
        changed |= self.ask_advance(now);
        changed |= self.ask_reveal(now);
        if let Some((at, _)) = self.ask.queued.front() {
            tx.wake_at(*at);
        }
        if let Some(reveal) = self.ask.reveal.as_ref().filter(|reveal| !reveal.done()) {
            tx.wake_at(reveal.next_at());
        }
        // A block that has just landed shows what it says for a beat, then moves to what the
        // shock leaves or counts its figures up. The frames keep coming until it has.
        if let Some(landed) = self
            .ask
            .turns
            .last()
            .and_then(|turn| turn.landed.last())
            .copied()
            && now < landed + crate::ask::PLAY_HOLD
        {
            tx.wake_at(landed + crate::ask::PLAY_HOLD);
            changed = true;
        }
        if self.ask_settle > 0 {
            self.ask_settle -= 1;
            changed = true;
        }
        // The compositor found the shader door on its first frame: build the view that uses it.
        if self.shaders && !self.shader_view {
            self.shader_view = true;
            changed = true;
        }
        changed |= self.opening_arrives(now, from_welcome, tx);
        // A record beaten today: one run of light along the total, the first time it is seen.
        let today = chrono::Local::now().date_naive();
        if self.page == Page::Overview
            && self.has_portfolio()
            && self.high_day != Some(today)
            && self
                .change
                .as_ref()
                .is_some_and(|change| crate::statement::is_record(change, today))
        {
            self.high_day = Some(today);
            self.high_flourish = Some(now);
            changed = true;
        }
        // The refresh's pulse is over: its slot leaves the tree so nothing is left to draw.
        if self
            .pulse_started
            .is_some_and(|started| now - started >= crate::fx::PULSE_LIFE)
        {
            self.pulse_started = None;
            changed = true;
        }
        // While the light runs, the view follows it; after it, nothing is left to draw.
        let running = self
            .high_flourish
            .is_some_and(|started| now - started < crate::fx::FLOURISH + 0.1);
        if !running {
            self.high_flourish = None;
        }
        changed |= running || self.high_flourish.is_some();
        self.welcome_showing = self.on_welcome();
        if self.quit_requested {
            tx.quit();
        }
        if self.restart_draw {
            self.restart_draw = false;
            self.draw_started = now;
            changed = true;
        }
        // One frame past the end, or the last rebuild can land just short of finished.
        if now - self.draw_started < DRAW_IN + 0.1 {
            changed = true;
        }
        if self.toast_armed {
            self.toast_armed = false;
            let shown_for = self.toast_for();
            tx.wake_after(shown_for + Duration::from_millis(50));
        }
        // A new plate's arrival plays once: after it, the plate is simply on the wall.
        if let Some((_, started)) = &self.record_arrival {
            if now >= started + RECORD_ARRIVAL_FOR {
                self.record_arrival = None;
                changed = true;
            } else {
                tx.wake_at(started + RECORD_ARRIVAL_FOR);
            }
        }
        // A hold on a Sign control fills its ring; only letting go after its time signs.
        changed |= self.matters_tick();
        if self
            .toast
            .as_ref()
            .is_some_and(|(_, shown)| shown.elapsed() >= self.toast_for())
        {
            self.toast = None;
            self.intake_undo.clear();
            changed = true;
        }
        // A save or revert asked for from the unsaved-changes dialog finishes in `drain`, above.
        if self.resume.is_some() && !self.loading {
            let next = self.resume.take().expect("resume is set");
            if self.error.is_none() && !self.dirty {
                self.perform(next, tx);
                changed = true;
            }
        }
        let title = if self.dirty {
            "Stahl Capital — Edited"
        } else {
            "Stahl Capital"
        };
        if self.title_shown.as_deref() != Some(title) {
            tx.set_title(title);
            self.title_shown = Some(title.to_string());
        }
        changed
    }

    pub fn show_toast(&mut self, message: impl Into<String>) {
        self.intake_undo.clear();
        self.show_undo_toast(message);
    }

    /// A toast with an Undo beside it, which puts the positions back as they were.
    fn show_undo_toast(&mut self, message: impl Into<String>) {
        self.toast = Some((message.into(), Instant::now()));
        self.toast_armed = true;
    }

    /// How long the toast stays: an Undo is worth more than a word of confirmation.
    fn toast_for(&self) -> Duration {
        if !self.intake_undo.is_empty() {
            UNDO_FOR
        } else {
            TOAST_FOR
        }
    }

    /// A tap on the door in the phone's top bar turns it a quarter. A full turn seals the vault.
    pub fn turn_door(&mut self) {
        self.door_turns += 1;
        if self.door_turns.is_multiple_of(4) {
            self.show_toast("Vault sealed. One client, safe inside.");
        }
    }

    /// Shaking the phone hides the amounts, or shows them again, from anywhere.
    pub fn shaken(&mut self) {
        self.privacy = !self.privacy;
        self.show_toast(if self.privacy {
            "Amounts hidden"
        } else {
            "Amounts shown"
        });
    }

    /// A finger let go of a page: pulled far enough past its top, the prices refresh. Returns
    /// whether they do.
    pub fn pull_released(&mut self) -> bool {
        if !self.pull.past() || self.loading || !self.has_portfolio() {
            return false;
        }
        self.refresh_prices();
        self.pull_refreshing = self.loading;
        self.pull_refreshing
    }

    /// Settle the rows a finger slid: the one it moved last opens if it's more than half open,
    /// and every other row shuts, so one row's actions show at a time.
    pub fn settle_swipes(&mut self, tx: &mut Tx) {
        let Ok(rows) = self.swipes.lock() else {
            return;
        };
        let open = rows.last.filter(|id| {
            rows.offsets
                .get(id)
                .is_some_and(|x| *x > SWIPE_ACTIONS / 2.0)
        });
        for (id, offset) in &rows.offsets {
            let target = if Some(*id) == open {
                SWIPE_ACTIONS
            } else {
                0.0
            };
            if (offset - target).abs() > 0.5 {
                tx.scroll_to(swipe_key(*id), target, 0.0);
            }
        }
    }

    /// The system's back gesture, as a swipe in from the left edge of a phone: it closes what
    /// floats over the page, then a holding's details, then a page reached through More.
    /// Returns whether there was anywhere to go back to.
    pub fn go_back(&mut self) -> bool {
        if self.consent.is_some() {
            self.consent_cancel();
            return true;
        }
        if self.palette.take().is_some()
            || self.form.take().is_some()
            || self.confirm.take().is_some()
            || self.new_workspace.take().is_some()
        {
            return true;
        }
        if self.guide {
            self.guide = false;
            return true;
        }
        if self.record_plate.take().is_some() {
            return true;
        }
        if !self.compact {
            return false;
        }
        if self.page == Page::Holdings && self.selected.is_some() {
            self.selected = None;
            self.inspector.set_open(false);
            return true;
        }
        if !self.more && !Page::TABS.contains(&self.page) {
            self.more = true;
            return true;
        }
        false
    }

    /// Ask for Face ID on opening the app, or stop asking.
    pub fn toggle_lock(&mut self) {
        let Some(on) = self.lock.map(|on| !on) else {
            return;
        };
        self.lock = Some(on);
        self.show_toast(if on {
            format!("{} locks the vault", self.lock_name)
        } else {
            "The vault opens without asking".to_string()
        });
    }

    /// Whether the field with focus takes a number, so a phone can offer digits.
    pub fn number_focused(&self) -> bool {
        self.form
            .as_ref()
            .is_some_and(|form| form.amount.focused || form.quantity.focused || form.price.focused)
            || self.rebalance.amount.focused
    }

    /// 0 to 1 through a chart's draw-in.
    pub fn draw_progress(&self, reduced_motion: bool) -> f32 {
        if reduced_motion {
            return 1.0;
        }
        let t = ((self.now - self.draw_started) / DRAW_IN).clamp(0.0, 1.0) as f32;
        1.0 - (1.0 - t).powi(3)
    }

    // --- Formatting ---

    pub fn currency(&self) -> String {
        self.config
            .as_ref()
            .map_or_else(|| "EUR".to_string(), |config| config.currency.clone())
    }

    pub fn money(&self, value: f64) -> String {
        if self.privacy {
            format::HIDDEN.to_string()
        } else {
            format::currency(value, &self.currency())
        }
    }

    pub fn signed_money(&self, value: f64) -> String {
        if self.privacy {
            format::HIDDEN.to_string()
        } else {
            format::signed_currency(value, &self.currency())
        }
    }

    /// Money to the nearest thousand, for ranges where cents are noise.
    pub fn money_thousands(&self, value: f64) -> String {
        if self.privacy {
            format::HIDDEN.to_string()
        } else {
            format::currency_thousands(value, &self.currency())
        }
    }

    pub fn optional_money(&self, value: Option<f64>) -> String {
        value.map_or_else(|| "-".to_string(), |value| self.money(value))
    }

    /// What a holding is worth, or a dash while it has no price.
    pub fn value_money(&self, position: &PositionDto) -> String {
        self.optional_money(facts::value_of(position))
    }

    /// The holdings left out of the total because they have no price, as "Bitcoin has" or
    /// "Bitcoin and 2 more have".
    pub fn unpriced(&self) -> Option<String> {
        let mut missing = self
            .positions
            .iter()
            .filter(|position| facts::value_of(position).is_none());
        let first = missing.next()?;
        let name = first
            .name
            .as_deref()
            .or(first.ticker.as_deref())
            .unwrap_or("a holding");
        Some(match missing.count() {
            0 => format!("{name} has"),
            more => format!("{name} and {more} more have"),
        })
    }

    fn quote(&self, position: &PositionDto) -> Option<&Quote> {
        // The positions and quotes are read one after the other, so check they still line up:
        // better no currency than another holding's.
        self.quotes
            .get(position.id)
            .filter(|quote| quote.ticker == position.ticker)
    }

    /// A holding's price, average cost or purchase price, in its own currency. Without a known
    /// currency it's a bare number: never one with the wrong symbol.
    pub fn unit_money(&self, position: &PositionDto, value: f64) -> String {
        if self.privacy {
            return format::HIDDEN.to_string();
        }
        match self
            .quote(position)
            .and_then(|quote| quote.currency.as_ref())
        {
            Some(currency) => format::price(value, currency),
            None => format::amount(value),
        }
    }

    /// A holding's price in the base currency, when its quote is in another.
    pub fn base_price(&self, position: &PositionDto) -> Option<f64> {
        self.quote(position).and_then(|quote| quote.base_price)
    }

    // --- Opening ---

    pub fn is_workspace(&self) -> bool {
        self.open.workspace_dir.is_some()
    }

    pub fn has_portfolio(&self) -> bool {
        // A folder prompt is a decision about a folder that did not open. The portfolio
        // underneath is not what's on screen, and commands must not change it.
        self.folder_prompt.is_none() && self.open.is_open() && self.open.parse_error.is_none()
    }

    /// The shell is up: a portfolio is open, and a scene isn't still holding the welcome screen.
    fn shell_showing(&self) -> bool {
        self.has_portfolio() && self.hold_welcome_until.is_none_or(|at| self.now >= at)
    }

    /// The welcome screen, with its large door, is what the window shows.
    fn on_welcome(&self) -> bool {
        !self.starting
            && self.folder_prompt.is_none()
            && self.open.parse_error.is_none()
            && !self.shell_showing()
    }

    /// The door's opening when a portfolio's shell first shows. From the welcome screen it starts
    /// where the large door was; launched straight into a portfolio it starts in the window's
    /// middle. Once per opened portfolio: a refresh, a page change or a redraw never comes
    /// through here again. Returns whether anything changed.
    fn opening_arrives(&mut self, now: f64, from_welcome: bool, tx: &mut Tx) -> bool {
        // A recording asked to start on the page. This comes before the reset below: with no
        // portfolio open yet, that reset forgets a one-shot skip.
        if self.opening_waived {
            self.opening_seen = true;
            return self.opening.take().is_some();
        }
        if !self.shell_showing() {
            if !self.has_portfolio() {
                self.opening_seen = false;
                self.opening = None;
            }
            return false;
        }
        let mut changed = false;
        if !self.opening_seen {
            self.opening_seen = true;
            self.door_arrivals += 1;
            let size = if self.compact { 112.0 } else { 168.0 };
            let (center, radius) = match self.welcome_door.filter(|_| from_welcome) {
                Some([x, y, w, h]) => ([x + w / 2.0, y + h / 2.0], w * (0.5 - 1.0 / 512.0)),
                None => ([-1.0, -1.0], size * (0.5 - 1.0 / 512.0)),
            };
            self.opening = Some(Opening {
                started: now,
                center,
                radius,
            });
            tx.wake_at(now + OPENING_FOR);
            changed = true;
        } else if self
            .opening
            .is_some_and(|opening| now >= opening.started + OPENING_FOR)
        {
            self.opening = None;
            changed = true;
        }
        changed
    }

    /// Scenes only: the app has already opened this portfolio, so a scene can show it at rest.
    pub fn skip_opening(&mut self) {
        self.opening_seen = true;
        self.opening = None;
    }

    /// Don't play the opening door on this run. It holds through the moment before a portfolio
    /// has loaded, which is when [`Self::skip_opening`] would be forgotten. The demo's
    /// `--skip-opening` uses this so a recording can start on the page.
    pub fn waive_opening(&mut self) {
        self.opening_waived = true;
        self.opening_seen = true;
        self.opening = None;
    }

    pub fn theme_mode(&self) -> ThemeMode {
        self.config
            .as_ref()
            .map_or(ThemeMode::Dark, |config| config.theme)
    }

    pub fn is_dark(&self) -> bool {
        self.theme_mode() == ThemeMode::Dark
    }

    pub fn startup(&mut self) {
        if self.started {
            return;
        }
        if self.blocked_by_edits(PendingOpen::Startup) {
            return;
        }
        self.started = true;
        let initial_file = self.initial_file.take();
        self.run(
            move |backend| async move {
                let config = backend.config().await;
                let open = backend.startup(initial_file).await;
                let readable = open
                    .as_ref()
                    .is_ok_and(|open| open.is_open() && open.parse_error.is_none());
                let snapshot = if readable {
                    backend.record_today_or_warn().await;
                    Some(backend.snapshot().await)
                } else {
                    None
                };
                Ok((config, open, snapshot))
            },
            |state, result| {
                state.starting = false;
                match result {
                    Ok((config, open, snapshot)) => {
                        state.config = Some(config);
                        match open {
                            Ok(open) => state.open = open,
                            Err(error) => state.error = Some(error),
                        }
                        if let Some(snapshot) = snapshot {
                            state.apply_snapshot(snapshot);
                        }
                    }
                    Err(error) => state.error = Some(error),
                }
            },
        );
        if self.updates.updater.checks_on_startup() {
            self.check_for_updates(true);
        }
    }

    fn apply_snapshot(&mut self, snapshot: Snapshot) {
        // Today's figures land as today's, and the day being looked at is shown again over them.
        let past = self.leave_past_for_news();
        self.summary = Some(snapshot.summary);
        self.positions = snapshot.positions;
        self.quotes = snapshot.quotes;
        self.allocation = snapshot.allocation;
        self.performance = Some(snapshot.performance);
        self.findings = snapshot.findings;
        self.network = snapshot.network;
        self.has_policy = snapshot.has_policy;
        self.outlook.assumptions = self.backend.outlook_assumptions();
        self.refreshed = Some(Instant::now());
        self.updated_at = Some(Local::now().format("%H:%M").to_string());
        self.load_page();
        self.load_since();
        self.load_record_mark();
        self.travel(past);
        self.load_days();
    }

    /// Recompute the Performance page's fan from what the page holds now. Called when the
    /// portfolio or one of the outlook controls changes, never from a view: the simulation is
    /// far too much work for a pointer move over the chart.
    pub fn refresh_outlook(&mut self) {
        let shocked = self
            .allocation
            .iter()
            .max_by(|a, b| a.value.total_cmp(&b.value))
            .map(|item| item.asset_class.clone());
        let shock = shocked
            .filter(|_| self.outlook.shock > 0)
            .map(|asset_class| outlook::Shock {
                asset_class,
                fall_percent: f64::from(self.outlook.shock),
                year: OutlookPage::SHOCK_YEAR,
            });
        let inputs = outlook::Inputs {
            today: self
                .allocation
                .iter()
                .map(|item| (item.asset_class.clone(), item.value))
                .collect(),
            monthly: self.outlook.monthly,
            years: self.outlook.years,
            goal: self.outlook.goal_amount,
            shock,
            assumptions: self.outlook.assumptions.clone(),
        };
        self.outlook.simulated = outlook::simulate(&inputs);
    }

    /// Run a change, then re-read everything it can affect.
    fn change_and_reload<F>(
        &mut self,
        record: bool,
        after: impl FnOnce(&mut State) + Send + 'static,
        work: impl FnOnce(Backend) -> F + Send + 'static,
    ) where
        F: Future<Output = BackendResult<()>> + Send + 'static,
    {
        self.loading = true;
        self.error = None;
        self.run(
            move |backend| async move {
                work(backend.clone()).await?;
                let open = backend.open_document().await;
                if record && open.parse_error.is_none() {
                    backend.record_today_or_warn().await;
                }
                let snapshot = if open.parse_error.is_none() {
                    Some(backend.snapshot().await)
                } else {
                    None
                };
                Ok((open, snapshot, backend.config().await))
            },
            move |state, result| {
                state.loading = false;
                match result {
                    Ok((open, snapshot, config)) => {
                        state.open = open;
                        state.config = Some(config);
                        if let Some(snapshot) = snapshot {
                            state.apply_snapshot(snapshot);
                        }
                        after(state);
                        if !state.has_portfolio() {
                            state.form = None;
                        }
                    }
                    Err(error) => state.error = Some(error),
                }
            },
        );
    }

    /// True when unsaved edits have to be dealt with before `next`. The dialog is up.
    fn blocked_by_edits(&mut self, next: PendingOpen) -> bool {
        if !self.dirty {
            return false;
        }
        self.palette = None;
        self.confirm = Some(Confirm::Unsaved(next));
        true
    }

    /// Save or drop the edits the dialog is asking about, then do what was waiting.
    pub fn confirm_unsaved(&mut self, save: bool) {
        let Some(Confirm::Unsaved(next)) = self.confirm.take() else {
            return;
        };
        if save && !self.has_portfolio() {
            self.confirm = Some(Confirm::Unsaved(next));
            self.error =
                Some("These changes can't be saved, because no portfolio is open.".to_string());
            return;
        }
        self.resume = Some(next);
        if save {
            self.save();
        } else {
            self.revert_edits();
        }
    }

    /// Put the open file back to what's on disk, so dropping edits doesn't leave them on screen.
    fn revert_edits(&mut self) {
        self.change_and_reload(
            false,
            |state| state.dirty = false,
            |backend| async move { backend.reload().await },
        );
    }

    fn perform(&mut self, next: PendingOpen, tx: &mut Tx) {
        match next {
            PendingOpen::File => self.show_file_dialog(tx),
            PendingOpen::Workspace => self.show_workspace_dialog(tx),
            PendingOpen::Path(path) => self.open_path_now(&path),
            PendingOpen::Close => self.reset_now(),
            PendingOpen::CreateWorkspace => self.submit_new_workspace(),
            PendingOpen::StartIn(dir) => self.start_workspace_now(dir),
            PendingOpen::Reload => self.reload(),
            PendingOpen::Startup => self.startup(),
        }
    }

    pub fn load_file(&mut self, path: String) {
        if self.blocked_by_edits(PendingOpen::Path(path.clone())) {
            return;
        }
        self.load_file_now(path);
    }

    fn load_file_now(&mut self, path: String) {
        self.change_and_reload(true, State::opened_another, move |backend| async move {
            backend.load_simple_file(path).await
        });
    }

    pub fn load_workspace(&mut self, dir: String) {
        if self.blocked_by_edits(PendingOpen::Path(dir.clone())) {
            return;
        }
        self.open_folder_now(dir);
    }

    fn open_path_now(&mut self, path: &str) {
        if Path::new(path).is_dir() {
            self.open_folder_now(path.to_string());
        } else {
            self.load_file_now(path.to_string());
        }
    }

    fn open_folder_now(&mut self, dir: String) {
        self.loading = true;
        self.error = None;
        self.run(
            move |backend| async move {
                match backend.open_folder(dir).await? {
                    OpenedFolder::NeedsStart { dir, empty } => Ok(Err((dir, empty))),
                    OpenedFolder::Loaded => {
                        let open = backend.open_document().await;
                        let snapshot = if open.parse_error.is_none() {
                            backend.record_today_or_warn().await;
                            Some(backend.snapshot().await)
                        } else {
                            None
                        };
                        Ok(Ok((open, snapshot, backend.config().await)))
                    }
                }
            },
            |state, result| {
                state.loading = false;
                match result {
                    Ok(Ok((open, snapshot, config))) => {
                        state.folder_prompt = None;
                        state.open = open;
                        state.config = Some(config);
                        if let Some(snapshot) = snapshot {
                            state.apply_snapshot(snapshot);
                        }
                        state.opened_another();
                    }
                    Ok(Err((dir, empty))) => {
                        state.folder_prompt = Some(FolderPrompt {
                            dir,
                            empty,
                            error: None,
                        });
                        state.error = None;
                        state.palette = None;
                        state.form = None;
                        state.new_workspace = None;
                    }
                    Err(error) => state.error = Some(error),
                }
            },
        );
    }

    /// Start a workspace in a folder that was opened and wasn't one, then open it.
    pub fn start_prompted_workspace(&mut self) {
        let Some(dir) = self.folder_prompt.as_ref().map(|prompt| prompt.dir.clone()) else {
            return;
        };
        if self.blocked_by_edits(PendingOpen::StartIn(dir.clone())) {
            return;
        }
        self.start_workspace_now(dir);
    }

    fn start_workspace_now(&mut self, dir: String) {
        self.loading = true;
        self.error = None;
        if let Some(prompt) = &mut self.folder_prompt {
            prompt.error = None;
        }
        self.run(
            move |backend| async move {
                backend::start_workspace(Path::new(&dir))?;
                backend.load_workspace(dir).await?;
                backend.record_today_or_warn().await;
                let open = backend.open_document().await;
                let snapshot = if open.parse_error.is_none() {
                    Some(backend.snapshot().await)
                } else {
                    None
                };
                Ok((open, snapshot, backend.config().await))
            },
            |state, result| {
                state.loading = false;
                match result {
                    Ok((open, snapshot, config)) => {
                        state.folder_prompt = None;
                        state.open = open;
                        state.config = Some(config);
                        if let Some(snapshot) = snapshot {
                            state.apply_snapshot(snapshot);
                        }
                        state.page = Page::Overview;
                        state.opened_another();
                        state.show_toast("Workspace created");
                    }
                    Err(error) => {
                        if let Some(prompt) = &mut state.folder_prompt {
                            prompt.error = Some(error);
                        } else {
                            state.error = Some(error);
                        }
                    }
                }
            },
        );
    }

    /// A different portfolio is open now, so nothing fetched for the last one still applies.
    fn opened_another(&mut self) {
        self.travel(None);
        self.time = crate::time::Time::default();
        self.dirty = false;
        self.form = None;
        self.intake = None;
        self.intake_undo.clear();
        self.folder_prompt = None;
        self.selected = None;
        self.inspector.set_open(false);
        self.search.clear();
        self.history = None;
        self.review = Loadable::default();
        self.simulation = Loadable::default();
        self.briefing = Loadable::default();
        self.validation = Loadable::default();
        self.doctor = Loadable::default();
        self.policy.policy = None;
        self.policy.editor.clear();
        self.policy.message = None;
        self.policy.error = None;
        self.documents.generated = None;
        self.documents.message = None;
        self.documents.error = None;
        self.matters.clear();
        if self.page.needs_workspace() && !self.is_workspace() {
            self.page = Page::Overview;
        }
        self.load_page();
    }

    pub fn open_dropped(&mut self, path: &Path) {
        let string = path.to_string_lossy().into_owned();
        if self.blocked_by_edits(PendingOpen::Path(string.clone())) {
            return;
        }
        self.open_path_now(&string);
    }

    pub fn ask_for_file(&mut self, tx: &mut Tx) {
        if self.blocked_by_edits(PendingOpen::File) {
            return;
        }
        self.show_file_dialog(tx);
    }

    /// Ask for a broker's file to compare with the positions.
    pub fn ask_for_intake(&mut self, tx: &mut Tx) {
        if !self.has_portfolio() || self.open.parse_error.is_some() {
            return;
        }
        let directory = self
            .open
            .workspace_dir
            .as_deref()
            .or(self.open.file_path.as_deref())
            .and_then(|path| Path::new(path).parent())
            .filter(|parent| parent.is_dir())
            .map(Path::to_path_buf);
        let options = FileDialogOptions {
            title: "Import a Broker File".into(),
            directory,
            ..Default::default()
        }
        .filter("Broker export", &["csv", "tsv", "txt"]);
        if self.platform_picker {
            self.ask_platform(PickKind::File, options.title, |state, path| {
                state.open_intake(Path::new(&path));
            });
            return;
        }
        tx.open_file(options, |state: &mut State, result, _| match result {
            Ok(Some(path)) => state.open_intake(&path),
            Ok(None) => {}
            Err(error) => state.error = Some(error.to_string()),
        });
    }

    /// Read a broker's file and compare it with the positions, for the owner to approve.
    pub fn open_intake(&mut self, path: &Path) {
        if !self.has_portfolio() || self.open.parse_error.is_some() {
            return;
        }
        // A file is compared with the positions as they are today, not a day travelled to.
        self.return_to_today();
        let file = path.to_string_lossy().into_owned();
        let name = file_name(&file).to_string();
        let holdings = self.intake_holdings();
        self.run(
            move |_backend| async move {
                // At most one byte more than the largest file read, so a huge file is refused
                // without being loaded. The reading happens here, off the UI thread.
                let mut bytes = Vec::new();
                fs::File::open(&file)
                    .and_then(|handle| {
                        handle
                            .take(intake::text::MAX_BYTES as u64 + 1)
                            .read_to_end(&mut bytes)
                    })
                    .map_err(|error| format!("This file can't be read: {error}"))?;
                let outcome = intake::understand(&bytes);
                let ledger = match &outcome {
                    intake::Outcome::Read { reading, .. } => {
                        Some(reconcile::reconcile(reading, &holdings))
                    }
                    _ => None,
                };
                Ok((outcome, ledger))
            },
            move |state, result| match result {
                Ok((outcome, ledger)) => state.read_intake(name, outcome, ledger),
                Err(error) => state.intake = Some(IntakeReview::problem(name, error)),
            },
        );
    }

    /// What was made of a file, compared with the positions on record.
    fn read_intake(&mut self, file: String, outcome: intake::Outcome, ledger: Option<Ledger>) {
        self.intake_serial += 1;
        let serial = self.intake_serial;
        let review = match (outcome, ledger) {
            (intake::Outcome::Read { sheet, reading, .. }, Some(ledger)) => {
                // The sheet is over Holdings: what the file changes is in the table behind it.
                self.navigate(Page::Holdings);
                IntakeReview {
                    file,
                    decided: vec![Decision::Pending; ledger.proposals.len()],
                    aside: reading.aside,
                    sheet: Some(sheet),
                    ledger: Some(ledger),
                    problem: None,
                    serial,
                    busy: false,
                }
            }
            (intake::Outcome::Unmapped { missing, .. }, _) => IntakeReview::problem(
                file,
                format!(
                    "This table can be read, but nothing in it says {}. A different export from \
                     your broker may name its columns.",
                    intake::spoken(&missing)
                ),
            ),
            (intake::Outcome::Unreadable(why), _) => IntakeReview::problem(file, why),
            (intake::Outcome::Read { .. }, None) => {
                IntakeReview::problem(file, "This file can't be compared.".to_string())
            }
        };
        self.intake = Some(review);
    }

    /// The positions as reconciling a broker's file needs them.
    fn intake_holdings(&self) -> Vec<Holding> {
        self.positions
            .iter()
            .map(|position| Holding {
                id: position
                    .position_id
                    .clone()
                    .unwrap_or_else(|| position.id.to_string()),
                name: position.name.clone(),
                ticker: position.ticker.clone(),
                class: position.asset_class.clone(),
                quantity: position.amount,
                purchases: position
                    .purchases
                    .iter()
                    .map(|purchase| Bought {
                        date: purchase
                            .date
                            .as_deref()
                            .and_then(parse_purchase_date)
                            .map(|date| date.date_naive()),
                        quantity: purchase.quantity,
                        price: purchase.price,
                    })
                    .collect(),
                currency: self
                    .quote(position)
                    .and_then(|quote| quote.currency.clone()),
            })
            .collect()
    }

    /// Record one change the sheet proposed.
    pub fn accept_intake(&mut self, index: usize) {
        self.write_intake(vec![index], false);
    }

    /// Record every change that needs no second look, and put the sheet away.
    pub fn accept_all_intake(&mut self) {
        let indices = self.intake.as_ref().map_or_else(Vec::new, |review| {
            let Some(ledger) = &review.ledger else {
                return Vec::new();
            };
            ledger
                .proposals
                .iter()
                .enumerate()
                .filter(|(index, proposal)| {
                    proposal.in_all && review.decided.get(*index) == Some(&Decision::Pending)
                })
                .map(|(index, _)| index)
                .collect()
        });
        self.write_intake(indices, true);
    }

    /// Refuse one change, so the sheet stops asking about it.
    pub fn leave_intake(&mut self, index: usize) {
        if let Some(review) = &mut self.intake
            && let Some(decision) = review.decided.get_mut(index)
        {
            *decision = Decision::Left;
        }
    }

    /// Write the changes at `indices`, then re-read what they affect, keeping the positions from
    /// before them so the toast's Undo can put them back.
    fn write_intake(&mut self, indices: Vec<usize>, close: bool) {
        let Some(review) = self.intake.as_mut() else {
            return;
        };
        if review.busy {
            return;
        }
        let Some(ledger) = &review.ledger else {
            return;
        };
        let mut ops = Vec::new();
        let mut taken = Vec::new();
        for index in indices {
            let Some(proposal) = ledger.proposals.get(index) else {
                continue;
            };
            if review.decided.get(index) != Some(&Decision::Pending) || !proposal.ready {
                continue;
            }
            if let Some(op) = intake_apply::op(proposal, &Choice::of(proposal)) {
                ops.push(op);
                taken.push(index);
            }
        }
        if ops.is_empty() {
            return;
        }
        review.busy = true;
        let was_dirty = self.dirty;
        let count = taken.len();
        let serial = review.serial;
        self.run(
            move |backend| async move {
                let (before, left) = backend.apply_intake(ops).await?;
                let open = backend.open_document().await;
                let snapshot = if open.parse_error.is_none() {
                    Some(backend.snapshot().await)
                } else {
                    None
                };
                Ok((before, left, open, snapshot, backend.config().await))
            },
            move |state, result| {
                if let Some(review) = &mut state.intake {
                    review.busy = false;
                }
                match result {
                    Ok((before, left, open, snapshot, config)) => {
                        state.open = open;
                        state.config = Some(config);
                        if let Some(snapshot) = snapshot {
                            state.apply_snapshot(snapshot);
                        }
                        state.dirty = true;
                        if let Some(review) = &mut state.intake {
                            for &index in &taken {
                                if let Some(decision) = review.decided.get_mut(index) {
                                    *decision = Decision::Accepted;
                                }
                            }
                        }
                        // Accept all puts the sheet away only when nothing is left that the
                        // owner could still take: a doubted change stays in front of them.
                        let waiting = state.intake.as_ref().is_some_and(|review| {
                            review.ledger.as_ref().is_some_and(|ledger| {
                                ledger
                                    .proposals
                                    .iter()
                                    .enumerate()
                                    .any(|(index, proposal)| {
                                        proposal.ready
                                            && review.decided.get(index) == Some(&Decision::Pending)
                                    })
                            })
                        });
                        if close && !waiting {
                            state.intake = None;
                        }
                        state.intake_undo.push(IntakeUndo {
                            json: before,
                            left,
                            dirty: was_dirty,
                            serial,
                            taken,
                        });
                        state.show_undo_toast(if count == 1 {
                            "Imported. Save to keep it.".to_string()
                        } else {
                            format!("{count} changes imported. Save to keep them.")
                        });
                    }
                    Err(error) => state.error = Some(error),
                }
            },
        );
    }

    /// Put the positions back as they were before the last import. Each import is undone in
    /// turn, and only while the positions are still as it left them: anything edited since is
    /// kept, and the undo says so rather than reverting it.
    pub fn undo_intake(&mut self) {
        let Some(undo) = self.intake_undo.pop() else {
            return;
        };
        self.run(
            move |backend| async move {
                backend
                    .restore_positions(undo.json.clone(), &undo.left)
                    .await?;
                let open = backend.open_document().await;
                let snapshot = if open.parse_error.is_none() {
                    Some(backend.snapshot().await)
                } else {
                    None
                };
                Ok((undo, open, snapshot, backend.config().await))
            },
            |state, result| match result {
                Ok((undo, open, snapshot, config)) => {
                    state.open = open;
                    state.config = Some(config);
                    if let Some(snapshot) = snapshot {
                        state.apply_snapshot(snapshot);
                    }
                    state.dirty = undo.dirty;
                    // The import before this one keeps what it left: if anything was edited
                    // between the two, its undo must see that and refuse.
                    if let Some(review) = &mut state.intake
                        && review.serial == undo.serial
                    {
                        for index in undo.taken {
                            if let Some(decision) = review.decided.get_mut(index) {
                                *decision = Decision::Pending;
                            }
                        }
                    }
                    let more = !state.intake_undo.is_empty();
                    if more {
                        state.show_undo_toast("Import undone. Undo again for the one before.");
                    } else {
                        state.show_toast("Import undone");
                    }
                }
                Err(error) => {
                    state.intake_undo.clear();
                    state.show_toast(error);
                }
            },
        );
    }

    fn show_file_dialog(&mut self, tx: &mut Tx) {
        let directory = self.open.file_path.as_deref().and_then(|file| {
            let parent = Path::new(file).parent()?;
            parent.is_dir().then(|| parent.to_path_buf())
        });
        let options = FileDialogOptions {
            title: "Open Portfolio".into(),
            directory,
            ..Default::default()
        }
        .filter("Portfolio", &["json", "gpg"]);
        if self.platform_picker {
            self.ask_platform(PickKind::File, options.title, |state, path| {
                state.load_file(path)
            });
            return;
        }
        tx.open_file(options, |state: &mut State, result, _| match result {
            Ok(Some(path)) => state.load_file(path.to_string_lossy().into_owned()),
            Ok(None) => {}
            Err(error) => state.error = Some(error.to_string()),
        });
    }

    pub fn ask_for_workspace(&mut self, tx: &mut Tx) {
        if self.blocked_by_edits(PendingOpen::Workspace) {
            return;
        }
        self.show_workspace_dialog(tx);
    }

    fn show_workspace_dialog(&mut self, tx: &mut Tx) {
        let open = self
            .folder_prompt
            .as_ref()
            .map(|prompt| PathBuf::from(&prompt.dir))
            .or_else(|| self.open.workspace_dir.clone().map(PathBuf::from));
        self.ask_for_folder(
            tx,
            "Open Workspace",
            backend::folder_dialog_start(open.as_deref()),
            |state, dir| state.load_workspace(dir),
        );
    }

    /// The file a new workspace can take its positions from: one open on its own, with something
    /// in it, and not encrypted, because a copy would be plaintext.
    pub fn positions_to_keep(&self) -> Option<&str> {
        let file = self.open.file_path.as_deref()?;
        (!self.is_workspace()
            && self.has_portfolio()
            && !self.positions.is_empty()
            && !file.ends_with(".gpg"))
        .then_some(file)
    }

    pub fn open_new_workspace(&mut self) {
        self.palette = None;
        let mut name = TextEdit::new("");
        name.focused = true;
        self.new_workspace = Some(NewWorkspaceForm {
            name,
            location: TextEdit::new(backend::default_workspace_location()),
            keep_positions: true,
            problem: None,
            busy: false,
        });
    }

    pub fn choose_workspace_location(&mut self, tx: &mut Tx) {
        self.ask_for_folder(tx, "Choose a Location", None, |state, dir| {
            if let Some(form) = &mut state.new_workspace {
                form.location.replace_text(dir);
                form.problem = None;
            }
        });
    }

    /// Create the workspace the form describes and open it. Problems stay in the form.
    pub fn submit_new_workspace(&mut self) {
        let Some(form) = &self.new_workspace else {
            return;
        };
        if form.busy {
            return;
        }
        if self.blocked_by_edits(PendingOpen::CreateWorkspace) {
            return;
        }
        let keep = self.positions_to_keep().map(str::to_string);
        let Some(form) = &mut self.new_workspace else {
            return;
        };
        let name = form.name.text.clone();
        let location = form.location.text.clone();
        let keep = keep.filter(|_| form.keep_positions);
        form.problem = None;
        form.busy = true;
        self.loading = true;
        self.error = None;
        self.run(
            move |backend| async move {
                let dir = match backend::create_workspace(&name, &location, keep.as_deref()) {
                    Ok(dir) => dir,
                    Err(problem) => return Ok(Err(problem)),
                };
                if let Err(message) = backend.load_workspace(dir).await {
                    return Ok(Err(WorkspaceProblem {
                        field: WorkspaceField::Location,
                        message,
                    }));
                }
                backend.record_today_or_warn().await;
                let snapshot = backend.snapshot().await;
                Ok(Ok((
                    backend.open_document().await,
                    snapshot,
                    backend.config().await,
                )))
            },
            |state, result| {
                state.loading = false;
                match result {
                    Ok(Ok((open, snapshot, config))) => {
                        state.new_workspace = None;
                        state.open = open;
                        state.config = Some(config);
                        state.apply_snapshot(snapshot);
                        state.page = Page::Overview;
                        state.opened_another();
                        state.show_toast("Workspace created");
                    }
                    Ok(Err(problem)) => {
                        if let Some(form) = &mut state.new_workspace {
                            form.problem = Some(problem);
                            form.busy = false;
                        }
                    }
                    Err(error) => {
                        state.new_workspace = None;
                        state.error = Some(error);
                    }
                }
            },
        );
    }

    fn ask_for_folder(
        &mut self,
        tx: &mut Tx,
        title: &str,
        directory: Option<PathBuf>,
        then: impl FnOnce(&mut State, String) + 'static,
    ) {
        if self.platform_picker {
            self.ask_platform(PickKind::Folder, title.to_string(), then);
            return;
        }
        let options = FileDialogOptions {
            title: title.into(),
            directory,
            ..Default::default()
        };
        tx.open_folder(options, move |state: &mut State, result, _| match result {
            Ok(Some(path)) => then(state, path.to_string_lossy().into_owned()),
            Ok(None) => {}
            Err(error) => state.error = Some(error.to_string()),
        });
    }

    /// Ask the platform's picker, which runs `then` with what was picked. One question at a time,
    /// as with Rune's dialogs: a second while one is open is dropped.
    fn ask_platform(
        &mut self,
        kind: PickKind,
        title: String,
        then: impl FnOnce(&mut State, String) + 'static,
    ) {
        if self.pick.is_some() {
            return;
        }
        self.palette = None;
        self.pick = Some(Pick {
            kind,
            title,
            asked: false,
            then: Box::new(then),
        });
    }

    /// The question for the platform's picker to show, once: nothing while it shows.
    pub fn take_pick(&mut self) -> Option<(PickKind, String)> {
        let pick = self.pick.as_mut().filter(|pick| !pick.asked)?;
        pick.asked = true;
        Some((pick.kind, pick.title.clone()))
    }

    /// The platform's picker answered: `path`, or `None` when it was cancelled.
    pub fn picked(&mut self, path: Option<String>) {
        if let (Some(pick), Some(path)) = (self.pick.take(), path) {
            (pick.then)(self, path);
        }
    }

    /// Read the open file again, after fixing it elsewhere.
    pub fn reload(&mut self) {
        if self.blocked_by_edits(PendingOpen::Reload) {
            return;
        }
        self.change_and_reload(
            true,
            |state| state.dirty = false,
            |backend| async move { backend.reload().await },
        );
    }

    /// Forget the remembered portfolio and go back to the welcome screen.
    ///
    /// Unsaved edits ask first. The same question covers every other way of leaving this portfolio.
    pub fn reset(&mut self) {
        if self.open.is_open() && self.blocked_by_edits(PendingOpen::Close) {
            return;
        }
        self.reset_now();
    }

    fn reset_now(&mut self) {
        self.folder_prompt = None;
        self.form = None;
        self.run(
            |backend| async move { backend.clear_remembered_path().await },
            |state, result| match result {
                Ok(()) => {
                    state.open = OpenDocument::default();
                    state.summary = None;
                    state.positions.clear();
                    state.quotes.clear();
                    state.allocation.clear();
                    state.performance = None;
                    state.findings.clear();
                    state.has_policy = false;
                    state.refresh_outlook();
                    state.opened_another();
                    state.page = Page::Overview;
                }
                Err(error) => state.error = Some(error),
            },
        );
    }

    // --- Navigating ---

    pub fn navigate(&mut self, page: Page) {
        let page = if page == Page::Ask && !self.ai {
            Page::Overview
        } else {
            page
        };
        if page.needs_workspace() && !self.is_workspace() {
            return;
        }
        self.cancel_hold();
        if page != self.page {
            self.previous_page = self.page;
        }
        self.page = page;
        self.more = false;
        if page == Page::Ask {
            // The question is what the page is for: the input takes the keyboard.
            self.ask.input.focused = true;
            self.apply_ask_span();
        }
        self.chart_hover = None;
        self.chart_point = None;
        self.measure.clear();
        self.donut_hover = None;
        self.palette = None;
        self.record_plate = None;
        if page != Page::Holdings {
            self.inspector.set_open(false);
        } else if self.selected.is_some() {
            self.inspector.set_open(true);
        }
        self.load_page();
    }

    /// Fetch what the current page shows.
    pub fn load_page(&mut self) {
        match self.page {
            Page::Overview => {
                self.load_history();
                // The agenda reads the same review as the Review page, so they never disagree.
                self.load_review();
                // What was signed, declined or put off, and the policy the plans are measured by.
                self.load_matters();
            }
            Page::Holdings | Page::Performance => self.load_history(),
            Page::Allocation | Page::Review => self.load_review(),
            Page::Rebalance => {
                self.load_simulation();
                // Targets and tolerance bands live on the review, not the simulation.
                self.load_review();
            }
            Page::Briefing => self.load_briefing(),
            Page::Records => {
                self.load_records(true);
                self.load_history();
            }
            Page::Health => self.load_health(),
            Page::Policy => self.load_policy_page(),
            Page::Settings => self.load_settings(),
            Page::Documents => self.load_decisions(),
            Page::Ask => {
                // A chart block and an allocation block read what the Overview reads.
                self.load_history();
                self.load_review();
            }
        }
    }

    fn load_history(&mut self) {
        // Holdings sparklines use the same month Overview charts, so the two pages agree.
        let period = match self.page {
            Page::Performance => self.period,
            // A plate's moment is read against everything Stahl has, not the last month.
            Page::Records => Period::All,
            _ => Period::Month,
        };
        self.history_request += 1;
        let request = self.history_request;
        self.run(
            move |backend| async move { backend.history(period).await },
            move |state, result| state.finish_history(request, result),
        );
    }

    fn finish_history(&mut self, request: u64, result: BackendResult<History>) {
        if self.history_request != request {
            return;
        }
        match result {
            Ok(history) => {
                self.history = Some(history);
                self.history_error = None;
                self.restart_draw = true;
            }
            Err(error) => self.history_error = Some(error),
        }
    }

    pub fn set_period(&mut self, period: Period) {
        self.period = period;
        self.chart_hover = None;
        self.measure.clear();
        self.load_history();
    }

    pub fn load_review(&mut self) {
        if !self.has_policy {
            self.review = Loadable::default();
            return;
        }
        self.review.loading = true;
        self.restart_draw = true;
        self.run(
            |backend| async move { backend.review().await },
            |state, result| state.review.finish(result),
        );
    }

    /// Prices again, and the plan goes back to the portfolio as it is.
    pub fn refresh_rebalance(&mut self) {
        self.rebalance.plan = RebalancePlan::Blend;
        self.rebalance.fraction = 0.0;
        self.rebalance.amount.replace_text("");
        self.rebalance.amount_error = None;
        self.load_simulation();
        self.load_review();
    }

    pub fn load_simulation(&mut self) {
        if !self.has_policy {
            self.simulation = Loadable::default();
            return;
        }
        self.simulation.loading = true;
        self.run(
            |backend| async move { backend.simulation().await },
            |state, result| state.simulation.finish(result),
        );
    }

    pub fn load_briefing(&mut self) {
        self.briefing.loading = true;
        self.run(
            |backend| async move { backend.briefing().await },
            |state, result| state.briefing.finish(result),
        );
    }

    /// Read the wall. `mark_seen` says this is the owner opening the page: the plates they
    /// haven't seen are shown once, in a short ceremony, and then simply there.
    pub fn load_records(&mut self, mark_seen: bool) {
        if !self.has_portfolio() {
            self.records = Loadable::default();
            return;
        }
        self.records.loading = true;
        self.run(
            |backend| async move { backend.records().await },
            move |state, result| state.finish_records(mark_seen, result),
        );
    }

    fn finish_records(&mut self, mark_seen: bool, result: BackendResult<backend::RecordsView>) {
        self.records.loading = false;
        let view = match result {
            Ok(view) => view,
            Err(error) => {
                self.records.error = Some(error);
                return;
            }
        };
        let unseen: Vec<String> = view
            .plates
            .iter()
            .filter(|plate| !view.seen.contains(&plate.id))
            .map(|plate| plate.id.clone())
            .collect();
        self.records_unseen = unseen.len();
        self.records.data = Some(view.plates);
        self.records.error = None;
        if !mark_seen || unseen.is_empty() {
            return;
        }
        // The newest unseen plate is the one at the top of the wall: it is set into place there.
        self.record_arrival = unseen.first().cloned().map(|id| (id, self.now));
        self.records_unseen = 0;
        self.run(
            |backend| async move { backend.mark_records_seen(unseen).await },
            |_, _| {},
        );
    }

    /// The mark beside Records, for a portfolio that has just opened or refreshed.
    fn load_record_mark(&mut self) {
        if !self.has_portfolio() || self.positions.is_empty() {
            self.records_unseen = 0;
            return;
        }
        self.run(
            |backend| async move { backend.records().await },
            |state, result| {
                if let Ok(view) = result {
                    state.records_unseen = view
                        .plates
                        .iter()
                        .filter(|plate| !view.seen.contains(&plate.id))
                        .count();
                }
            },
        );
    }

    /// Open one plate on the Records page, or close the one that is open.
    pub fn open_record(&mut self, id: String) {
        self.record_plate = Some(id);
        self.load_history();
    }

    pub fn close_record(&mut self) {
        self.record_plate = None;
    }

    pub fn load_health(&mut self) {
        self.validation.loading = true;
        self.run(
            |backend| async move { backend.validate().await },
            |state, result| state.validation.finish(result),
        );
        if let Some(dir) = self.open.workspace_dir.clone() {
            self.doctor.loading = true;
            self.run(
                move |backend| async move { backend.doctor(dir).await },
                |state, result| state.doctor.finish(result),
            );
        }
    }

    // --- Since the last look ---

    /// Note this look at a newly opened portfolio, then measure what changed since the last one.
    /// After that, every snapshot measures again, because the prices just moved.
    fn load_since(&mut self) {
        let key = self
            .open
            .workspace_dir
            .clone()
            .or_else(|| self.open.file_path.clone());
        // An empty portfolio isn't a look at anything yet.
        if key.is_none() || self.positions.is_empty() {
            return;
        }
        if key != self.seen_for {
            self.seen_for = key;
            self.since = None;
            self.change = None;
            self.run(
                |backend| async move {
                    let previous = backend.visit().await?;
                    let since = Seen::since(previous, Local::now().date_naive());
                    let change = match since {
                        Since::Day(day) => backend.change_since(Some(day)).await?,
                        Since::First => backend.change_since(None).await?,
                        Since::EarlierToday => None,
                    };
                    Ok((since, change))
                },
                |state, result| {
                    if let Ok((since, change)) = result {
                        state.since = Some(since);
                        state.change = change;
                    }
                },
            );
            return;
        }
        let from = match self.since {
            Some(Since::Day(day)) => Some(day),
            Some(Since::First) => None,
            _ => return,
        };
        self.run(
            move |backend| async move { backend.change_since(from).await },
            |state, result| {
                if let Ok(change) = result {
                    state.change = change;
                }
            },
        );
    }

    /// What changed since the owner last looked, in words, or `None` with nothing worth saying.
    pub fn statement(&self) -> Option<Statement> {
        if let Some(statement) = self.past_statement() {
            return Some(statement);
        }
        let summary = self.summary.as_ref()?;
        let currency = self.currency();
        let encrypted = self
            .open
            .file_path
            .as_deref()
            .is_some_and(|path| path.ends_with(".gpg"));
        statement::compose(&Facts {
            today: Local::now().date_naive(),
            since: self.since?,
            currency: &currency,
            hidden: self.privacy,
            complete: summary.complete,
            encrypted,
            change: self.change.clone(),
            today_move: Some(statement::today_move(
                summary.day_change,
                summary.day_change_percent,
                &self.positions,
            )),
        })
    }

    // --- Portfolio ---

    pub fn refresh_prices(&mut self) {
        if self.loading || !self.has_portfolio() {
            return;
        }
        // History follows the file on disk, so unsaved edits don't record.
        let record = !self.dirty;
        let before: Vec<(usize, f64)> = self
            .positions
            .iter()
            .map(|position| (position.id, position.price))
            .collect();
        self.change_and_reload(
            record,
            move |state| {
                state.price_moves = price_moves(&before, &state.positions);
                state.price_updates += 1;
                state.pulse_started = Some(state.now);
                state.show_toast("Prices updated");
            },
            |backend| async move {
                backend.refresh_prices().await;
                Ok(())
            },
        );
    }

    /// On coming back to the app, catch up if the prices are old.
    pub fn refresh_if_stale(&mut self) {
        if self
            .refreshed
            .is_some_and(|refreshed| refreshed.elapsed() >= STALE_AFTER)
        {
            self.refresh_prices();
        }
    }

    pub fn save(&mut self) {
        if !self.has_portfolio() {
            return;
        }
        self.change_and_reload(
            true,
            |state| {
                state.dirty = false;
                state.show_toast("Saved");
            },
            |backend| async move { backend.save_portfolio().await },
        );
    }

    /// Opens the add (`None`) or edit form. One already open stays as it is: asking again (Cmd+N,
    /// or the File menu's Add Position) would empty it and take focus back to Name.
    pub fn open_form(&mut self, existing: Option<usize>) {
        if !self.has_portfolio() || self.form.is_some() {
            return;
        }
        // Positions are edited as they are today.
        self.return_to_today();
        let position = existing.and_then(|id| self.positions.iter().find(|p| p.id == id));
        self.form = Some(PositionForm::new(position));
    }

    pub fn submit_form(&mut self) {
        if !self.has_portfolio() {
            self.form = None;
            return;
        }
        let Some(form) = &mut self.form else {
            return;
        };
        let (amount, quantity, price) = match form.numbers() {
            Ok(numbers) => numbers,
            Err(error) => {
                form.error = Some(error);
                return;
            }
        };
        let name = text_or_none(&form.name.text);
        let ticker = text_or_none(&form.ticker.text);
        let asset_class = text_or_none(&form.asset_class.text);
        let amount_from_purchases = form.amount_from_purchases();
        match form.existing {
            Some(id) => {
                let request = UpdatePositionRequest {
                    name,
                    ticker,
                    asset_class,
                    amount: (!amount_from_purchases).then_some(amount),
                    purchases: None,
                };
                self.form = None;
                let current = self.positions.iter().find(|p| p.id == id);
                if current.is_some_and(|position| !changes(&request, position)) {
                    return;
                }
                self.change_and_reload(
                    false,
                    |state| state.dirty = true,
                    move |backend| async move { backend.update_position(id, request).await },
                );
            }
            None => {
                let purchases = quantity
                    .filter(|quantity| *quantity > 0.0)
                    .map(|quantity| CreatePurchaseRequest {
                        date: None,
                        quantity,
                        price,
                        fees: None,
                    })
                    .into_iter()
                    .collect();
                let request = CreatePositionRequest {
                    name,
                    ticker,
                    asset_class: asset_class.unwrap_or_else(|| "Stock".to_string()),
                    amount,
                    purchases,
                };
                self.form = None;
                self.change_and_reload(
                    false,
                    |state| state.dirty = true,
                    move |backend| async move { backend.add_position(request).await },
                );
            }
        }
    }

    pub fn delete_position(&mut self, id: usize) {
        self.return_to_today();
        self.selected = None;
        self.inspector.set_open(false);
        self.change_and_reload(
            false,
            |state| state.dirty = true,
            move |backend| async move { backend.delete_position(id).await },
        );
    }

    pub fn select_position(&mut self, id: usize) {
        if self.selected == Some(id) {
            self.selected = None;
            self.inspector.set_open(false);
        } else {
            self.selected = Some(id);
            self.inspector.set_open(true);
        }
    }

    pub fn reveal_position(&mut self, id: usize) {
        self.selected = Some(id);
        self.navigate(Page::Holdings);
        self.inspector.set_open(true);
    }

    pub fn set_sort(&mut self, sort: SortBy) {
        if self.sort == sort {
            self.ascending = !self.ascending;
        } else {
            self.sort = sort;
            // Text reads A to Z; numbers read biggest first.
            self.ascending = matches!(sort, SortBy::Name | SortBy::Class);
        }
    }

    // --- Quitting ---

    /// Quit, first asking about changes that aren't on disk.
    pub fn quit_or_ask(&mut self, tx: &mut Tx) {
        if self.update_is_installing() {
            self.show_toast("An update is installing. Quit when it has finished.");
        } else if self.dirty {
            self.confirm = Some(Confirm::Quit);
        } else {
            tx.quit();
        }
    }

    /// The window is closing. It can't be stopped, so with unsaved changes it comes back to ask.
    pub fn on_window_close(&mut self, tx: &mut Tx) {
        if self.close_quits() {
            tx.quit();
        }
    }

    /// True when closing the window should quit. Otherwise it has reopened, asking what to do.
    fn close_quits(&mut self) -> bool {
        if self.update_is_installing() {
            self.show_toast("An update is installing. Quit when it has finished.");
        } else if self.dirty {
            self.confirm = Some(Confirm::Quit);
        } else {
            return true;
        }
        if let Some(reopen) = &self.reopen {
            reopen();
        }
        false
    }

    fn update_is_installing(&self) -> bool {
        self.updates.phase == UpdatePhase::Installing
    }

    pub fn save_and_quit(&mut self) {
        self.confirm = None;
        self.loading = true;
        self.run(
            |backend| async move { backend.save_portfolio().await },
            |state, result| {
                state.loading = false;
                match result {
                    Ok(()) => {
                        state.dirty = false;
                        state.quit_requested = true;
                    }
                    // Stay open: quitting now would lose what they asked to keep.
                    Err(error) => state.error = Some(error),
                }
            },
        );
    }

    // --- Commands ---

    pub fn run_command(&mut self, command: Command, tx: &mut Tx) {
        self.palette = None;
        match command {
            Command::Go(page) => self.navigate(page),
            Command::Reveal(id) => self.reveal_position(id),
            Command::Refresh => self.refresh_prices(),
            Command::Save => self.save(),
            Command::OpenFile => self.ask_for_file(tx),
            Command::OpenWorkspace => self.ask_for_workspace(tx),
            Command::NewWorkspace => self.open_new_workspace(),
            Command::Guide => self.toggle_guide(),
            Command::Privacy => self.privacy = !self.privacy,
            Command::Theme => self.toggle_theme(),
            Command::Sidebar => self.sidebar.toggle(),
            Command::AddPosition => {
                if !self.has_portfolio() {
                    return;
                }
                self.navigate(Page::Holdings);
                self.open_form(None);
            }
            Command::Ask(question) => self.ask_about(question),
            Command::Import => self.ask_for_intake(tx),
            Command::CopyBriefing => self.copy_briefing(tx),
            Command::CheckForUpdates => self.check_for_updates(false),
            Command::Close => self.reset(),
        }
    }

    pub fn toggle_guide(&mut self) {
        self.palette = None;
        self.guide = !self.guide;
    }

    pub fn open_palette(&mut self) {
        self.cancel_hold();
        let mut query = TextEdit::new("");
        query.focused = true;
        self.palette = Some(Palette { query, selected: 0 });
    }

    pub fn copy(&mut self, text: String, tx: &mut Tx) {
        tx.copy_rich(ClipboardContent::new(text));
        self.show_toast("Copied");
    }

    fn copy_briefing(&mut self, tx: &mut Tx) {
        if let Some(briefing) = &self.briefing.data {
            let markdown = briefing.markdown.clone();
            self.copy(markdown, tx);
            return;
        }
        // Not loaded yet: open the page, which has the button once it is.
        self.navigate(Page::Briefing);
    }

    // --- Counsel ---

    /// An answer is on its way: true from sending until it finishes, fails or is stopped.
    pub fn thinking(&self) -> bool {
        self.ask.thinking
    }

    /// The owner pressed "Now" or "Then" on a what-if: hold it there.
    pub fn what_if_show(&mut self, turn: usize, block: usize, now: bool) {
        self.ask.what_if_show(turn, block, now);
    }

    /// The model that answers questions. The real app wires the provider here; the demo and the
    /// tests wire the scripted one.
    pub fn with_model(mut self, model: Arc<dyn crate::ask::Model>) -> State {
        self.model = model;
        self
    }

    /// Ask `question` as if it had been typed.
    pub fn ask_question(&mut self, question: impl Into<String>) {
        if !self.ai {
            return;
        }
        let question = question.into();
        self.ask.input.replace_text(&question);
        self.ask_send();
    }

    /// Ask `question` on the Counsel page, from anywhere: a palette row, a chip, a next step.
    pub fn ask_about(&mut self, question: impl Into<String>) {
        if !self.ai {
            return;
        }
        self.navigate(Page::Ask);
        self.ask_question(question);
    }

    /// Send what is in the input from the Overview's line, on the Counsel page.
    pub fn ask_here(&mut self) {
        if !self.ai || self.ask.input.text.trim().is_empty() {
            return;
        }
        self.navigate(Page::Ask);
        self.ask_send();
    }

    /// Send what is in the input. Nothing happens for an empty question, or while an answer is
    /// still arriving: one question at a time.
    pub fn ask_send(&mut self) {
        if !self.ai || self.ask.thinking || self.consent.is_some() {
            return;
        }
        let question = self.ask.input.text.trim().to_string();
        if question.is_empty() {
            return;
        }
        let table = crate::facts::of(self);
        let conversation = self.ask_conversation();
        let (cancel, receiver) = tokio::sync::oneshot::channel();
        let request = crate::ask::Request {
            question,
            conversation,
            system: crate::ask::prompt(self, &table),
            facts: table,
            cancel: Some(receiver),
        };
        let source = self.ask_source();
        self.ask.source = source.clone();
        // With no provider, the app answers what it can work out itself.
        if self.model_is_builtin() {
            let blocks = crate::ask::builtin(self, &request.question);
            let text = blocks
                .iter()
                .map(crate::ask::line)
                .collect::<Vec<_>>()
                .join("\n");
            let question = request.question.clone();
            self.ask.input.replace_text("");
            self.ask_ready_for(question, &text, cancel);
            return;
        }
        // A provider on this machine never leaves it. Any other host is asked about once.
        if let crate::ask::Source::Http { model, host } = source
            && !crate::ask::is_local_host(&host)
            // An address that can't be used is refused at send, with a sentence, not asked about.
            && !host.is_empty()
            && !self.backend.consented_hosts().contains(&host)
        {
            let body = self.consent_text(&request);
            self.consent = Some(Consent {
                question: request.question.clone(),
                request,
                model,
                host,
                body,
                show: false,
                cancel,
            });
            return;
        }
        self.ask.input.replace_text("");
        self.ask_dispatch(request, cancel);
    }

    /// Where an answer would come from now: the configured provider, or the app itself.
    pub fn ask_source(&self) -> crate::ask::Source {
        match self.backend.llm_now() {
            Some(llm) => crate::ask::Source::Http {
                model: if llm.model.trim().is_empty() {
                    "the model".to_string()
                } else {
                    llm.model
                },
                host: crate::ask::host_of(&llm.url),
            },
            None => crate::ask::Source::Builtin,
        }
    }

    /// Whether the app itself is answering, because no provider is set and the wired-in model
    /// is the built-in one.
    fn model_is_builtin(&self) -> bool {
        self.backend.llm_now().is_none() && self.model.is_builtin()
    }

    /// The model to ask: the provider from Settings if there is one, else the one wired in.
    fn ask_model(&self) -> Arc<dyn crate::ask::Model> {
        match self.backend.llm_now() {
            Some(llm) => Arc::new(crate::ask::Http::new(
                llm.url,
                llm.key,
                llm.model,
                self.backend.handle(),
            )),
            None => self.model.clone(),
        }
    }

    /// The question the consent prompt asks, and the exact text of the request.
    fn consent_text(&self, request: &crate::ask::Request) -> String {
        let body = match self.ask.source.clone() {
            crate::ask::Source::Http { model, .. } => {
                let model = if model == "the model" {
                    self.settings.model.text.clone()
                } else {
                    model
                };
                crate::ask::Http::body(request, &model)
            }
            _ => serde_json::json!({ "question": request.question }),
        };
        wrap_lines(&serde_json::to_string_pretty(&body).unwrap_or_default(), 84)
    }

    /// Start a turn with an answer already in hand.
    fn ask_ready_for(
        &mut self,
        question: String,
        text: &str,
        cancel: tokio::sync::oneshot::Sender<()>,
    ) {
        self.ask.turns.push(crate::ask::Turn::new(question));
        self.ask.generation += 1;
        self.ask.thinking = true;
        self.ask.streaming = true;
        self.ask.partial = None;
        self.ask.lines = crate::ask::Lines::new();
        self.ask.cancel = Some(cancel);
        self.ask_ready(text);
    }

    /// Ask the model `request`, and show the answer in a new turn.
    fn ask_dispatch(
        &mut self,
        request: crate::ask::Request,
        cancel: tokio::sync::oneshot::Sender<()>,
    ) {
        let question = request.question.clone();
        let model = self.ask_model();
        match model.ask(request) {
            crate::ask::Reply::Ready(text) => self.ask_ready_for(question, &text, cancel),
            crate::ask::Reply::Pieces(mut pieces) => {
                self.ask.turns.push(crate::ask::Turn::new(question));
                self.ask.generation += 1;
                self.ask.thinking = true;
                self.ask.streaming = true;
                self.ask.partial = None;
                self.ask.lines = crate::ask::Lines::new();
                self.ask.cancel = Some(cancel);
                let events = self.ask_events_tx.clone();
                let waker = self.waker.clone();
                self.backend.spawn(async move {
                    while let Some(event) = pieces.recv().await {
                        let finished = !matches!(event, crate::ask::Event::Text(_));
                        if events.send(event).is_err() {
                            break;
                        }
                        if let Some(waker) = &waker {
                            waker();
                        }
                        if finished {
                            break;
                        }
                    }
                });
            }
        }
    }

    /// The owner allowed questions to go to this host: remember it, and send.
    pub fn consent_send(&mut self) {
        let Some(consent) = self.consent.take() else {
            return;
        };
        if let Err(error) = self.backend.allow_host(&consent.host) {
            self.show_toast(error);
        }
        self.ask.input.replace_text("");
        self.ask_dispatch(consent.request, consent.cancel);
    }

    /// The owner changed their mind. The question goes back in the input.
    pub fn consent_cancel(&mut self) {
        let Some(consent) = self.consent.take() else {
            return;
        };
        self.ask.input.replace_text(&consent.question);
    }

    /// Show or hide the exact request in the consent prompt.
    pub fn consent_toggle(&mut self) {
        if let Some(consent) = &mut self.consent {
            consent.show = !consent.show;
        }
    }

    /// The earlier questions and the plain text of their answers, for the model's context.
    fn ask_conversation(&self) -> Vec<(String, String)> {
        let table = crate::facts::of(self);
        let currency = self.currency();
        self.ask
            .turns
            .iter()
            .filter(|turn| turn.finished())
            .map(|turn| {
                let answer = turn
                    .blocks
                    .iter()
                    .filter_map(|block| match block {
                        crate::ask::Block::Say { text } => {
                            Some(crate::ask::spoken(text, &table, self.privacy, &currency))
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                (turn.question.clone(), answer)
            })
            .collect()
    }

    /// A ready answer: its blocks are shown one at a time, on the app's clock.
    fn ask_ready(&mut self, text: &str) {
        let mut lines = crate::ask::Lines::new();
        let mut blocks = lines.push(text);
        blocks.extend(lines.finish());
        if blocks.is_empty() {
            self.ask_fail("There was nothing in that answer. Try asking another way.");
            return;
        }
        let start = self.now + crate::ask::FIRST_BLOCK;
        for (index, block) in blocks.into_iter().enumerate() {
            self.ask
                .queued
                .push_back((start + index as f64 * crate::ask::NEXT_BLOCK, block));
        }
    }

    /// Show every block that is due, and finish the turn when none are left. True when one landed.
    ///
    /// `now` is the clock the queue is read against. A block is stamped with the app's own clock
    /// ([`State::now`]), which is the same in a frame and never a jump a caller made.
    pub fn ask_advance(&mut self, now: f64) -> bool {
        if self.ask.queued.is_empty() {
            return false;
        }
        let table = crate::facts::of(self);
        let (hidden, currency) = (self.privacy, self.currency());
        let landed_at = self.now;
        let mut landed = false;
        while self.ask.queued.front().is_some_and(|(at, _)| *at <= now) {
            let (_, block) = self.ask.queued.pop_front().expect("just checked");
            let keep = !block.is_empty(&table);
            // A chart measures the room it has, so it draws in once it is on the page, and a
            // span it marks is measured the same way the Performance chart's is.
            if keep && let crate::ask::Block::Chart { span, .. } = &block {
                self.restart_draw = true;
                // A chart measures the room it has on the frame after it is laid out. Two more
                // frames, so it takes its width before anyone looks at it, whatever else is on
                // the page above it.
                self.ask_settle = self.ask_settle.max(2);
                if let Some(span) = span {
                    self.measure.span = Some((span[0], span[1]));
                }
            }
            // The answer's first sentence arrives word by word, and the rest waits for it.
            let mut sentence = None;
            if let Some(turn) = self.ask.current_mut() {
                if keep {
                    if turn.first_say(&block) {
                        sentence =
                            Some(crate::ask::spoken(block.text(), &table, hidden, &currency));
                    }
                    turn.land(block, landed_at);
                }
                turn.phase = crate::ask::Phase::Streaming;
            }
            if let Some(sentence) = sentence {
                self.begin_reveal(sentence, landed_at);
            }
            landed = true;
        }
        if landed {
            self.ask_finish_if_ready();
        }
        landed
    }

    /// The sentence that just landed is revealed word by word, and the blocks after it wait
    /// until its words are on the page.
    fn begin_reveal(&mut self, sentence: String, now: f64) {
        let total = sentence.split_whitespace().count();
        if total < 2 {
            return;
        }
        let Some(turn) = self.ask.turns.len().checked_sub(1) else {
            return;
        };
        let Some(block) = self.ask.turns[turn].blocks.len().checked_sub(1) else {
            return;
        };
        let reveal = crate::ask::Reveal {
            turn,
            block,
            // The block lands with its first word on the page, so nothing is ever an empty box.
            words: 1,
            total,
            started: now,
        };
        let ends = reveal.ends_at();
        self.ask.reveal = Some(reveal);
        // The rest of the answer follows the sentence closely, then keeps its own rhythm.
        for (index, (at, _)) in self.ask.queued.iter_mut().enumerate() {
            *at = ends + crate::ask::AFTER_SENTENCE + crate::ask::NEXT_BLOCK * index as f64;
        }
    }

    /// Put the sentence's next words on the page. True when the page changed.
    pub fn ask_reveal(&mut self, now: f64) -> bool {
        let Some(reveal) = self.ask.reveal.as_ref() else {
            return false;
        };
        if reveal.done() {
            self.ask.reveal = None;
            return true;
        }
        let due = (((now - reveal.started) / reveal.step()).floor() as usize + 1).min(reveal.total);
        if due <= reveal.words {
            return false;
        }
        let done = due >= reveal.total;
        if let Some(reveal) = &mut self.ask.reveal {
            reveal.words = due;
        }
        if done {
            self.ask.reveal = None;
            self.ask_finish_if_ready();
        }
        true
    }

    /// Finish the turn when nothing is left to arrive: no block queued and no words left.
    fn ask_finish_if_ready(&mut self) {
        if !self.ask.queued.is_empty() || self.ask.reveal.as_ref().is_some_and(|r| !r.done()) {
            return;
        }
        if self.ask.turns.last().is_some_and(|turn| !turn.finished()) {
            self.ask_done();
        }
    }

    /// Read what the model has sent. True when anything arrived.
    fn drain_ask(&mut self) -> bool {
        let mut changed = false;
        while let Ok(event) = self.ask_events.try_recv() {
            match event {
                crate::ask::Event::Text(text) => self.ask_text(&text),
                crate::ask::Event::Done => self.ask_done(),
                crate::ask::Event::Failed(why) => self.ask_fail(why),
            }
            changed = true;
        }
        changed
    }

    /// A piece of a provider's answer: whole lines become blocks as they complete.
    fn ask_text(&mut self, text: &str) {
        let blocks = self.ask.lines.push(text);
        let now = self.now;
        if !blocks.is_empty()
            && let Some(turn) = self.ask.current_mut()
        {
            for block in blocks {
                turn.land(block, now);
            }
            turn.phase = crate::ask::Phase::Streaming;
        }
        self.ask.partial = crate::ask::partial_say(self.ask.lines.partial());
    }

    /// The answer has finished.
    fn ask_done(&mut self) {
        let leftovers = self.ask.lines.finish();
        let now = self.now;
        if let Some(turn) = self.ask.current_mut() {
            for block in leftovers {
                turn.land(block, now);
            }
            turn.phase = crate::ask::Phase::Done;
        }
        self.ask.thinking = false;
        self.ask.streaming = false;
        self.ask.partial = None;
        self.ask.cancel = None;
        self.ask.reveal = None;
        // The page is its final height now: two more frames let anything that measures its room
        // take the right size, without drawing the chart in a second time.
        self.ask_settle = 2;
    }

    /// The answer failed. Say what happened in plain words.
    pub fn ask_fail(&mut self, why: impl Into<String>) {
        let why = why.into();
        self.ask.queued.clear();
        self.ask.thinking = false;
        self.ask.streaming = false;
        self.ask.partial = None;
        self.ask.cancel = None;
        self.ask.reveal = None;
        if let Some(turn) = self.ask.current_mut() {
            turn.phase = crate::ask::Phase::Failed;
            turn.error = Some(why);
        }
    }

    /// Turn AI features on or off. Saved at once. Turning them off leaves the Counsel page for the
    /// Overview, stops an answer that is arriving, and drops a question waiting for consent.
    pub fn set_ai(&mut self, on: bool) {
        if self.ai == on {
            return;
        }
        if let Err(error) = self.backend.set_ai_features(on) {
            self.settings.error = Some(error);
            return;
        }
        self.ai = on;
        if !on {
            self.ask_stop();
            self.consent = None;
            if self.page == Page::Ask {
                self.navigate(Page::Overview);
            }
        }
    }

    /// Stop the answer in flight. True when there was one to stop.
    pub fn ask_stop(&mut self) -> bool {
        if !self.ask.thinking {
            return false;
        }
        if let Some(cancel) = self.ask.cancel.take() {
            let _ = cancel.send(());
        }
        self.ask.thinking = false;
        self.ask.streaming = false;
        self.ask.queued.clear();
        self.ask.partial = None;
        self.ask.reveal = None;
        if let Some(turn) = self.ask.current_mut() {
            turn.phase = crate::ask::Phase::Stopped;
        }
        true
    }

    /// Ask the last question again, after a failure or a stop.
    pub fn ask_retry(&mut self) {
        let Some(last) = self.ask.turns.last() else {
            return;
        };
        if !last.finished() {
            return;
        }
        let question = last.question.clone();
        self.ask.turns.pop();
        self.ask.reveal = None;
        self.ask.input.replace_text(&question);
        self.ask_send();
    }

    /// A `chart` block may mark a span. The chart's readout is the page's own, so the span is
    /// kept on the shared measure and put back when the page is reopened.
    pub fn apply_ask_span(&mut self) {
        let span = self
            .ask
            .turns
            .iter()
            .rev()
            .flat_map(|turn| turn.blocks.iter().rev())
            .find_map(|block| match block {
                crate::ask::Block::Chart {
                    span: Some([a, b]), ..
                } => Some((*a, *b)),
                _ => None,
            });
        self.measure.span = span;
    }

    /// The history a `chart` block asks for: the page's own when the period matches, else the one
    /// loaded for the answer.
    pub fn ask_history(&self, period: Option<&str>) -> Option<&History> {
        let period = period.map_or(Period::Month, Period::from_name);
        if self.period == period {
            return self.history.as_ref();
        }
        self.ask
            .chart
            .as_ref()
            .filter(|(loaded, _)| *loaded == period)
            .map(|(_, history)| history)
    }

    /// The period a `chart` block draws, in words.
    pub fn ask_chart_name(&self, period: Option<&str>) -> String {
        let period = period.map_or(Period::Month, Period::from_name);
        format!("Your value, {}.", period.phrase())
    }

    // --- Updates ---

    /// Ask GitHub for a newer version. A `quiet` check is the one at startup: nobody asked for it,
    /// so it says nothing unless there is something to say, and failing is not news.
    pub fn check_for_updates(&mut self, quiet: bool) {
        if !self.updates.updater.is_enabled() {
            if !quiet {
                self.show_toast("Updates are turned off in this build");
            }
            return;
        }
        if self.updates.checking {
            // Asking during the startup check gets that check's answer.
            self.updates.check_is_quiet &= quiet;
            return;
        }
        self.updates.checking = true;
        self.updates.check_is_quiet = quiet;
        let updater = self.updates.updater.clone();
        self.run(
            move |_| updater.check(),
            |state, result| state.finish_update_check(result),
        );
    }

    fn finish_update_check(&mut self, result: BackendResult<Option<Release>>) {
        let updates = &mut self.updates;
        updates.checking = false;
        let quiet = updates.check_is_quiet;
        match result {
            Ok(Some(release)) => {
                // What's installed or installing stays the release in the dialog.
                if matches!(updates.phase, UpdatePhase::Idle | UpdatePhase::Failed(_)) {
                    updates.available = Some(release);
                    updates.phase = UpdatePhase::Idle;
                }
                if !quiet {
                    updates.dismissed = false;
                    updates.dialog = true;
                }
            }
            Ok(None) => {
                // A release that was offered and has since been pulled is no longer on offer.
                if matches!(updates.phase, UpdatePhase::Idle | UpdatePhase::Failed(_)) {
                    updates.available = None;
                    updates.dialog = false;
                    updates.phase = UpdatePhase::Idle;
                }
                if !quiet {
                    let current = updates.updater.current().clone();
                    self.show_toast(format!("You're up to date ({current})"));
                }
            }
            Err(_) if !quiet => {
                self.show_toast("Couldn't check for updates. Try again later.");
            }
            Err(_) => {}
        }
    }

    pub fn open_update_dialog(&mut self) {
        self.updates.dialog = true;
    }

    /// Close the dialog, unless something is happening in it. True if it was open.
    pub fn close_update_dialog(&mut self) -> bool {
        if !self.updates.dialog {
            return false;
        }
        if self.updates.phase != UpdatePhase::Installing {
            self.updates.dialog = false;
        }
        true
    }

    /// Don't mention it again until the next launch. An on-demand check can still find it.
    pub fn dismiss_update(&mut self) {
        if self.updates.phase != UpdatePhase::Installing {
            self.updates.dialog = false;
            self.updates.dismissed = true;
        }
    }

    /// The update button itself. Nothing else calls this.
    pub fn install_update(&mut self) {
        if matches!(
            self.updates.phase,
            UpdatePhase::Installing | UpdatePhase::Installed | UpdatePhase::Saved(_)
        ) {
            return;
        }
        let Some(release) = self.updates.available.clone() else {
            return;
        };
        self.updates.phase = UpdatePhase::Installing;
        self.updates.restart_error = None;
        let updater = self.updates.updater.clone();
        self.run(
            move |_| updater.install(release),
            |state, result| {
                state.updates.phase = match result {
                    Ok(Installed::Replaced) => UpdatePhase::Installed,
                    Ok(Installed::Saved(path)) => UpdatePhase::Saved(path),
                    Err(error) => UpdatePhase::Failed(format!("The update failed: {error}")),
                };
            },
        );
    }

    /// Start the new version and quit this one, saving first. A failed save keeps this one open,
    /// because quitting would lose what's unsaved.
    pub fn restart_after_update(&mut self) {
        // `loading`: the save this started is still running, and a second one would restart twice.
        if self.updates.phase != UpdatePhase::Installed || self.loading {
            return;
        }
        self.updates.restart_error = None;
        if !self.dirty {
            self.relaunch();
            return;
        }
        self.loading = true;
        self.run(
            |backend| async move { backend.save_portfolio().await },
            |state, result| {
                state.loading = false;
                match result {
                    Ok(()) => {
                        state.dirty = false;
                        state.relaunch();
                    }
                    Err(error) => {
                        state.updates.restart_error =
                            Some(format!("Couldn't save your changes: {error}"));
                    }
                }
            },
        );
    }

    fn relaunch(&mut self) {
        match self.updates.updater.relaunch() {
            Ok(()) => self.quit_requested = true,
            Err(error) => {
                self.updates.restart_error = Some(format!(
                    "The update is installed, but {error}. Quit and open Stahl Capital again."
                ));
            }
        }
    }

    /// The release's page, for reading more or installing by hand.
    pub fn open_release_page(&mut self, tx: &mut Tx) {
        let page = self
            .updates
            .available
            .as_ref()
            .map_or(update::RELEASES_PAGE, |release| release.page.as_str());
        if tx.open_url(page).is_err() {
            self.show_toast("Couldn't open the release page");
        }
    }

    /// A link in the release notes. Only ever a web page, and only when someone clicks it.
    pub fn open_notes_link(&mut self, url: &str, tx: &mut Tx) {
        if !url.starts_with("https://") || tx.open_url(url).is_err() {
            self.show_toast("Couldn't open that link");
        }
    }

    pub fn is_quitting(&self) -> bool {
        self.quit_requested
    }

    // --- Settings ---

    pub fn set_theme(&mut self, mode: ThemeMode) {
        if let Some(config) = &mut self.config {
            config.theme = mode;
        }
        self.run(
            move |backend| async move { backend.set_theme(mode).await },
            |state, result| {
                if let Err(error) = result {
                    state.error = Some(error);
                }
            },
        );
    }

    pub fn toggle_theme(&mut self) {
        self.set_theme(match self.theme_mode() {
            ThemeMode::Dark => ThemeMode::Light,
            ThemeMode::Light => ThemeMode::Dark,
        });
    }

    fn load_settings(&mut self) {
        self.run(
            |backend| async move { Ok(backend.config().await) },
            |state, result: BackendResult<AppConfigDto>| {
                let Ok(config) = result else {
                    return;
                };
                state.settings.currency.replace_text(&config.currency);
                state
                    .settings
                    .provider_url
                    .replace_text(config.llm_provider_url.as_deref().unwrap_or(""));
                state
                    .settings
                    .model
                    .replace_text(config.llm_model.as_deref().unwrap_or(""));
                state.has_api_key = config.has_llm_api_key;
            },
        );
    }

    pub fn save_settings(&mut self) {
        let form = &mut self.settings;
        let currency = form.currency.text.trim().to_uppercase();
        if currency.is_empty() {
            form.error = Some("Currency can't be empty.".to_string());
            form.message = None;
            return;
        }
        let provider_url = text_or_none(&form.provider_url.text);
        if let Some(problem) = provider_url
            .as_deref()
            .and_then(crate::ask::provider_problem)
        {
            form.error = Some(problem);
            form.message = None;
            return;
        }
        let api_key = text_or_none(&form.api_key.text);
        let model = text_or_none(&form.model.text);
        self.change_and_reload(
            false,
            |state| {
                state.settings.api_key.clear();
                state.settings.error = None;
                state.show_toast("Settings saved");
            },
            move |backend| async move {
                backend.set_currency(currency).await?;
                backend.set_llm_config(provider_url, api_key, model).await
            },
        );
    }

    pub fn export_skill(&mut self, tx: &mut Tx) {
        self.ask_for_folder(tx, "Export Agent Skill", None, |state, dir| {
            match state.backend.export_skill(&dir) {
                Ok(()) => state.show_toast("Skill exported"),
                Err(error) => state.settings.error = Some(error),
            }
        });
    }

    // --- Policy ---

    fn show_policy(&mut self, policy: Policy) {
        match Backend::policy_to_toml(&policy) {
            Ok(toml) => self.policy.editor.replace_text(&toml),
            Err(error) => self.policy.error = Some(error),
        }
        self.policy.policy = Some(policy);
    }

    fn load_policy_page(&mut self) {
        self.run(
            |backend| async move { Ok(backend.policy().await) },
            |state, result: BackendResult<Option<Policy>>| {
                if let Ok(Some(policy)) = result {
                    state.show_policy(policy);
                }
            },
        );
    }

    pub fn use_strategy(&mut self, strategy: &str) {
        match Backend::policy_from_strategy(strategy) {
            Ok(policy) => {
                self.show_policy(policy);
                self.policy.message =
                    Some("Template loaded. Press Save to Workspace to keep it.".to_string());
                self.policy.error = None;
            }
            Err(error) => self.policy.error = Some(error),
        }
    }

    pub fn reload_policy(&mut self) {
        self.policy.loading = true;
        self.policy.message = None;
        self.policy.error = None;
        self.run(
            |backend| async move { backend.load_policy().await },
            |state, result| {
                state.policy.loading = false;
                match result {
                    Ok(policy) => {
                        state.has_policy = true;
                        state.show_policy(policy);
                        state.policy.message = Some("Policy loaded".to_string());
                        state.outlook.assumptions = state.backend.outlook_assumptions();
                        state.refresh_outlook();
                    }
                    Err(error) => state.policy.error = Some(error),
                }
            },
        );
    }

    fn finish_policy(&mut self, result: BackendResult<Policy>, success: &str) {
        self.policy.loading = false;
        match result {
            Ok(policy) => {
                self.has_policy = true;
                self.policy.policy = Some(policy);
                self.policy.message = Some(success.to_string());
                self.outlook.assumptions = self.backend.outlook_assumptions();
                self.refresh_outlook();
            }
            Err(error) => self.policy.error = Some(error),
        }
    }

    pub fn validate_policy(&mut self) {
        let toml = self.policy.editor.text.clone();
        self.policy.loading = true;
        self.policy.message = None;
        self.policy.error = None;
        self.run(
            |backend| async move { backend.set_policy_from_toml(&toml).await },
            |state, result| state.finish_policy(result, "Policy is valid"),
        );
    }

    pub fn save_policy(&mut self) {
        let toml = self.policy.editor.text.clone();
        self.policy.loading = true;
        self.policy.message = None;
        self.policy.error = None;
        self.run(
            |backend| async move { backend.save_policy(toml).await },
            |state, result| state.finish_policy(result, "Policy saved"),
        );
    }

    // --- Documents ---

    fn finish_document(&mut self, result: BackendResult<GeneratedDocument>) {
        self.documents.loading = false;
        match result {
            Ok(document) => {
                self.documents.message = Some(if document.dry_run {
                    "Preview only. Nothing was written.".to_string()
                } else {
                    format!("Saved to {}", document.file_path)
                });
                self.documents.error = None;
                self.documents.generated = Some(document);
            }
            Err(error) => {
                self.documents.message = None;
                self.documents.error = Some(error);
            }
        }
    }

    pub fn generate_report(&mut self, dry_run: bool) {
        let Some(dir) = self.open.workspace_dir.clone() else {
            return;
        };
        self.documents.loading = true;
        self.run(
            move |backend| async move { backend.generate_report(dir, dry_run).await },
            |state, result| state.finish_document(result),
        );
    }

    pub fn draft_decision(&mut self, dry_run: bool) {
        let Some(dir) = self.open.workspace_dir.clone() else {
            return;
        };
        let title = text_or_none(&self.documents.title.text);
        self.documents.loading = true;
        self.run(
            move |backend| async move { backend.draft_decision(title, dir, dry_run).await },
            |state, result| state.finish_document(result),
        );
    }
}

/// What opens on launch: a path on the command line, unless it's a Rune tooling flag's value.
pub fn initial_file(args: &[String]) -> (Option<String>, Vec<String>) {
    match args.first() {
        Some(first) if !first.starts_with('-') => (Some(first.clone()), args[1..].to_vec()),
        _ => (None, args.to_vec()),
    }
}

/// The file name in a path, from either path style.
pub fn file_name(path: &str) -> &str {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(path)
}

/// Which positions a refresh moved, and by what fraction of their old price. A position that
/// wasn't there before, or had no price, didn't move: nothing is compared with nothing.
pub fn price_moves(before: &[(usize, f64)], after: &[PositionDto]) -> Vec<(usize, f64)> {
    after
        .iter()
        .filter_map(|position| {
            let (_, old) = before.iter().find(|(id, _)| *id == position.id)?;
            let change = (position.price - old) / old;
            (old.abs() > f64::EPSILON && change.is_finite() && change.abs() > 1e-9)
                .then_some((position.id, change))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_refresh_moves_only_the_prices_that_changed() {
        let position = |id: usize, price: f64| {
            serde_json::from_value::<PositionDto>(serde_json::json!({
                "id": id, "assetClass": "Stocks", "amount": 1.0, "price": price, "value": price,
                "purchases": []
            }))
            .unwrap()
        };
        let before = [(0, 100.0), (1, 50.0), (2, 0.0)];
        let after = [
            position(0, 101.0),
            position(1, 50.0),
            position(2, 3.0),
            position(3, 9.0),
        ];
        let moves = price_moves(&before, &after);
        assert_eq!(
            moves.len(),
            1,
            "unchanged, unpriced and new positions didn't move"
        );
        assert_eq!(moves[0].0, 0);
        assert!((moves[0].1 - 0.01).abs() < 1e-12);
    }

    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use tokio::runtime::Runtime;

    use super::*;
    use crate::demo;

    fn test_state(dir: &Path, runtime: &Runtime) -> State {
        State::new(demo::backend(dir, None, runtime.handle().clone()), None)
    }

    #[test]
    fn startup_asks_before_replacing_unsaved_edits() {
        let runtime = Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut state = test_state(dir.path(), &runtime);
        state.dirty = true;
        state.startup();
        assert_eq!(state.confirm, Some(Confirm::Unsaved(PendingOpen::Startup)));
        state.settle();
        assert!(state.starting, "launch waits for the answer");

        state.confirm = None;
        state.dirty = false;
        state.startup();
        state.settle();
        assert!(!state.starting);
    }

    #[test]
    fn add_position_is_refused_with_nothing_open() {
        let runtime = Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut state = test_state(dir.path(), &runtime);
        state.open_form(None);
        assert!(state.form.is_none());
        state.submit_form();
        assert!(!state.dirty);
    }

    #[test]
    fn closing_quits_unless_there_are_unsaved_changes_to_ask_about() {
        let runtime = Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut state = test_state(dir.path(), &runtime);
        let reopened = Arc::new(AtomicBool::new(false));
        let flag = reopened.clone();
        state.reopen = Some(Box::new(move || flag.store(true, Ordering::SeqCst)));

        assert!(state.close_quits(), "nothing to lose");
        assert!(!reopened.load(Ordering::SeqCst));
        assert_eq!(state.confirm, None);

        state.dirty = true;
        assert!(!state.close_quits(), "unsaved changes keep the app alive");
        assert!(reopened.load(Ordering::SeqCst), "the window comes back");
        assert_eq!(state.confirm, Some(Confirm::Quit));
    }

    #[test]
    fn a_late_history_answer_cannot_replace_a_newer_request() {
        let runtime = Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut state = test_state(dir.path(), &runtime);
        state.history_request = 2;

        state.finish_history(1, Err("older".to_string()));
        assert_eq!(state.history_error, None);
        state.finish_history(2, Err("newest".to_string()));
        assert_eq!(state.history_error.as_deref(), Some("newest"));
    }

    #[test]
    fn numbers_are_validated_not_coerced() {
        assert_eq!(parse_number(" 1.5 "), Ok(Some(1.5)));
        assert_eq!(parse_number(""), Ok(None));
        assert_eq!(parse_number("   "), Ok(None));
        for text in [
            "NaN",
            "inf",
            "abc",
            "-",
            ".",
            ",",
            "1e3",
            "\u{20ac}150",
            "150 \u{20ac}",
            "$150",
            "1.5x",
            "\u{661}\u{662}",
        ] {
            assert_eq!(parse_number(text), Err(BadNumber::NotANumber), "{text:?}");
        }
    }

    #[test]
    fn numbers_read_the_one_way_they_can() {
        for (text, wanted) in [
            ("10", 10.0),
            ("-3", -3.0),
            ("+4", 4.0),
            ("010", 10.0),
            // A lone mark that can't be separating thousands.
            ("1,5", 1.5),
            ("150,00", 150.0),
            ("1.5", 1.5),
            ("0.125", 0.125),
            ("0,125", 0.125),
            ("00.125", 0.125),
            (".125", 0.125),
            (",5", 0.5),
            ("5.", 5.0),
            ("1,0000", 1.0),
            ("1234.567", 1234.567),
            ("1234,567", 1234.567),
            ("-1,5", -1.5),
            // Two marks: the last is the decimal.
            ("1,000.50", 1000.5),
            ("1.000,50", 1000.5),
            ("1,000.500", 1000.5),
            ("1 000,50", 1000.5),
            ("1'000.50", 1000.5),
            ("1,234,567.89", 1234567.89),
            ("1.234.567,89", 1234567.89),
            // A repeated or a space-like mark: thousands.
            ("1,000,000", 1_000_000.0),
            ("1.000.000", 1_000_000.0),
            ("01.000.000", 1_000_000.0),
            ("0100.000.000", 100_000_000.0),
            ("1 000", 1000.0),
            ("1\u{a0}000", 1000.0),
            ("1\u{202f}000", 1000.0),
            ("1'000", 1000.0),
        ] {
            assert_eq!(parse_number(text), Ok(Some(wanted)), "{text:?}");
        }
    }

    #[test]
    fn a_number_that_could_be_off_by_a_thousand_is_refused() {
        for (text, thousands, decimal) in [
            ("1.000", "1000", "1.000"),
            ("1,000", "1000", "1.000"),
            ("12.345", "12345", "12.345"),
            ("123,456", "123456", "123.456"),
            ("-1.000", "-1000", "-1.000"),
            // What typing after the form's default 0 produces.
            ("01.000", "1000", "1.000"),
            ("0100,000", "100000", "100.000"),
        ] {
            let ambiguous = BadNumber::Ambiguous {
                thousands: thousands.to_string(),
                decimal: decimal.to_string(),
            };
            assert_eq!(parse_number(text), Err(ambiguous), "{text:?}");
        }
    }

    #[test]
    fn malformed_grouping_is_refused() {
        for text in [
            "1,00.50",
            "1.2.3",
            "1,000.000,5",
            "1,000,",
            ",000,000",
            "1,0000,000",
            "1000,000,000",
            "1,5 000",
            "1 000'000",
            "1 00",
            " - 5",
        ] {
            assert_eq!(parse_number(text), Err(BadNumber::NotANumber), "{text:?}");
        }
    }

    #[test]
    fn the_form_reads_back_every_number_it_shows() {
        for number in [
            0.0,
            1.0,
            0.45,
            12.345,
            1.5,
            100.0,
            123.456,
            -12.345,
            999.999,
            1000.125,
            30000.0,
            0.000001,
            1e21,
            1234567.891,
        ] {
            let shown = editable_number(number);
            assert_eq!(parse_number(&shown), Ok(Some(number)), "{shown:?}");
        }
        assert_eq!(editable_number(12.345), "12.3450");
        assert_eq!(editable_number(0.125), "0.125");
    }

    #[test]
    fn only_a_leading_path_is_the_initial_file() {
        let args = |list: &[&str]| list.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(
            initial_file(&args(&["p.json"])),
            (Some("p.json".to_string()), vec![])
        );
        assert_eq!(
            initial_file(&args(&["--snap", "out.png"])),
            (None, args(&["--snap", "out.png"]))
        );
    }

    #[test]
    fn file_names_come_from_either_path_style() {
        assert_eq!(file_name("/home/me/positions.json"), "positions.json");
        assert_eq!(file_name("/home/me/portfolio/"), "portfolio");
        assert_eq!(file_name("C:\\Users\\me\\positions.json"), "positions.json");
    }

    #[test]
    fn shortcuts_reach_every_page_that_has_one() {
        for page in Page::PORTFOLIO
            .into_iter()
            .chain(Page::PLAN)
            .chain(Page::INSIGHTS)
        {
            match page.shortcut() {
                Some(key) => assert_eq!(Page::from_shortcut(key), Some(page)),
                // Every digit is spoken for. Records is reached from the sidebar and the
                // command palette, which lists every page.
                None => assert_eq!(page, Page::Records),
            }
        }
    }

    #[test]
    fn figures_that_settle_have_room_on_the_rebalance_page() {
        let runtime = Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("positions.json");
        fs::write(&file, demo::POSITIONS).unwrap();
        let backend = demo::backend(dir.path(), None, runtime.handle().clone());
        let mut state = State::new(backend, Some(file.to_string_lossy().into_owned()));
        state.startup();
        state.settle();
        assert!(!state.allocation.is_empty());
        // The view is built from these before the next frame when a key comes first.
        assert!(state.rebalance.thumbs.len() >= state.allocation.len());
    }
}
